//! Durable, account-serialized cleanup of web conversations after local deletion.
use super::Service;
use crate::domain::*;
#[cfg(test)]
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Job {
    pub id: String,
    pub account_id: String,
    pub sessions: Vec<String>,
    pub runs: Vec<String>,
    #[serde(default)]
    pub completed_sessions: Vec<String>,
    pub state: String,
    pub attempts: u32,
    pub next_attempt: i64,
    pub updated_at: i64,
    pub error: String,
}

#[cfg(test)]
pub(crate) fn status(store: &Store) -> Result<ChatCleanupSummary> {
    summarize_jobs(store.list::<Job>("local", "chat_cleanup")?)
}

pub(crate) fn summarize_payloads(payloads: &[String]) -> Result<ChatCleanupSummary> {
    let jobs = payloads
        .iter()
        .map(|raw| serde_json::from_str::<Job>(raw).map_err(ServiceError::storage))
        .collect::<Result<Vec<_>>>()?;
    summarize_jobs(jobs)
}

fn summarize_jobs(jobs: Vec<Job>) -> Result<ChatCleanupSummary> {
    let mut summary = ChatCleanupSummary::default();
    let mut latest = 0;
    for job in jobs {
        match job.state.as_str() {
            "pending" => summary.pending += 1,
            "running" => summary.running += 1,
            "failed" => summary.failed += 1,
            "completed" => summary.completed += 1,
            "unmapped" => summary.unmapped += 1,
            _ => {}
        }
        if !job.error.is_empty() && job.updated_at >= latest {
            latest = job.updated_at;
            summary.last_error = job.error;
        }
    }
    Ok(summary)
}

impl Service {
    pub(crate) fn start_chat_cleanup(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Only notify when the loop is already running. The first spawn does not
        // need a permit; it starts with a fresh DB query immediately.
        if self.cleanup_running.swap(true, Ordering::SeqCst) {
            self.cleanup_notify.notify_one();
            return;
        }
        enum NextCleanup {
            RunNow,
            WaitUntil(i64),
            Idle,
        }
        let weak = Arc::downgrade(self);
        runtime.spawn(async move {
            let mut recovered = false;
            loop {
                let Some(service) = weak.upgrade() else {
                    break;
                };
                if service.stopping.load(Ordering::SeqCst) || service.cleanup_cancel.is_cancelled()
                {
                    break;
                }
                let notify = service.cleanup_notify.clone();
                let cancel = service.cleanup_cancel.clone();
                // Register interest in the notification BEFORE the DB query so
                // we never miss a notify_one() that fires while we read the store.
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let result = async {
                    if !recovered {
                        for mut job in service.store.list::<Job>("local", "chat_cleanup")? {
                            if matches!(job.state.as_str(), "running" | "failed") {
                                job.state = "pending".into();
                                job.attempts = 0;
                                job.next_attempt = 0;
                                service.store.put("local", "chat_cleanup", &job.id, &job)?;
                            }
                        }
                        recovered = true;
                    }
                    let now = now_ms();
                    let jobs = service.store.list::<Job>("local", "chat_cleanup")?;
                    if let Some(job) = jobs
                        .iter()
                        .find(|j| j.state == "pending" && j.next_attempt <= now)
                        .cloned()
                    {
                        service.run_chat_cleanup(job).await?;
                        return Ok::<_, ServiceError>(NextCleanup::RunNow);
                    }
                    if let Some(next_attempt) = jobs
                        .iter()
                        .filter(|j| j.state == "pending")
                        .map(|j| j.next_attempt)
                        .min()
                    {
                        return Ok(NextCleanup::WaitUntil(next_attempt));
                    }
                    Ok(NextCleanup::Idle)
                }
                .await;
                drop(service);
                match result {
                    Ok(NextCleanup::RunNow) => {
                        tokio::task::yield_now().await;
                    }
                    Ok(NextCleanup::WaitUntil(next_attempt)) => {
                        let delay_ms = (next_attempt - now_ms()).max(1) as u64;
                        tokio::select! {
                            _ = &mut notified => {}
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                        }
                    }
                    Ok(NextCleanup::Idle) => {
                        tokio::select! {
                            _ = &mut notified => {}
                            _ = cancel.cancelled() => break,
                        }
                    }
                    Err(error) => {
                        eprintln!("web chat cleanup: {error}");
                        tokio::select! {
                            _ = &mut notified => {}
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                    }
                }
            }
        });
    }

    fn shared_session(&self, session: &str, runs: &[String]) -> Result<bool> {
        self.store.has_shared_browser_session(session, runs)
    }

    async fn run_chat_cleanup(self: &Arc<Self>, mut job: Job) -> Result<()> {
        job.state = "running".into();
        job.attempts += 1;
        job.updated_at = now_ms();
        self.store.put("local", "chat_cleanup", &job.id, &job)?;
        let result = async {
            for id in &job.runs {
                let run: Run = self.store.get("local", "run", id)?;
                if run.request.account_id != job.account_id {
                    return Err(ServiceError::invalid(
                        "web cleanup account ownership mismatch",
                    ));
                }
                if matches!(run.state.as_str(), "queued" | "running" | "preparing" | "submitted") {
                    return Err(ServiceError::invalid(
                        "provider turn is still running; cleanup will retry",
                    ));
                }
                if let Some(result) = run.result {
                    if !job.sessions.contains(&result.session_id) {
                        job.sessions.push(result.session_id);
                    }
                }
                if let Some(session) = run.request.session_id {
                    if !job.sessions.contains(&session) {
                        job.sessions.push(session);
                    }
                }
                let mut after = 0;
                loop {
                    let events = self.store.events(id, after)?;
                    if events.is_empty() {
                        break;
                    }
                    for event in events {
                        after = event.sequence;
                        if event.kind == "session" {
                            if let Some(session) = event.data["session_id"].as_str() {
                                if !job.sessions.iter().any(|s| s == session) {
                                    job.sessions.push(session.into());
                                }
                            }
                        }
                    }
                }
            }
            if job.sessions.is_empty() {
                return Err(ServiceError::new(ErrorCode::NotFound, "chat_cleanup_identity",
                    "Provider turn has no recorded web conversation identity; its web chat was not deleted."));
            }
            self.store.put("local", "chat_cleanup", &job.id, &job)?;
            for id in job.sessions.clone() {
                if job.completed_sessions.contains(&id) {
                    continue;
                }
                let session: Session = self.store.get("local", "session", &id)?;
                if session.account_id != job.account_id {
                    return Err(ServiceError::invalid(
                        "web cleanup session account mismatch",
                    ));
                }
                if session.state != SessionState::Deleted && self.shared_session(&id, &job.runs)? {
                    return Err(ServiceError::invalid(
                        "web chat is referenced by another saved entry; cleanup retained it",
                    ));
                }
                self.delete_conversation(&id).await?;
                job.completed_sessions.push(id);
                self.store.put("local", "chat_cleanup", &job.id, &job)?;
            }
            Ok::<_, ServiceError>(())
        }
        .await;
        job.updated_at = now_ms();
        match result {
            Ok(()) => {
                job.state = "completed".into();
                job.error.clear();
            }
            Err(error) => {
                job.error = error
                    .to_string()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(1000)
                    .collect();
                if error.stage == "chat_cleanup_identity" {
                    job.state = "unmapped".into();
                } else if self.stopping.load(Ordering::SeqCst) || job.attempts < 3 {
                    job.state = "pending".into();
                    job.next_attempt = now_ms() + if job.attempts < 2 { 3_000 } else { 15_000 };
                } else {
                    job.state = "failed".into();
                }
            }
        }
        self.store.put("local", "chat_cleanup", &job.id, &job)
    }

    pub async fn delete_conversation(self: &Arc<Self>, id: &str) -> Result<()> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(ServiceError::invalid("host is stopping"));
        }
        let session: Session = self.store.get("local", "session", id)?;
        let account: Account = self.store.get("local", "account", &session.account_id)?;
        let browser_gate = self.browser_manager().gate(&account.id);
        let browser_permit = tokio::select! {
            guard = browser_gate.read_owned() => guard,
            _ = self.shutdown.notified() => return Err(ServiceError::invalid("host is stopping")),
        };
        let gate = self.account_gate(&session.account_id);
        let permit = tokio::select! {
            result = gate.acquire_owned() => result.map_err(ServiceError::storage)?,
            _ = self.shutdown.notified() => return Err(ServiceError::invalid("host is stopping")),
        };
        let service = self.clone();
        let session_id = session.id.clone();
        tokio::task::spawn_blocking(move || {
            let _browser_permit = browser_permit;
            let _permit = permit;
            let mut session: Session = service.store.get("local", "session", &session_id)?;
            if session.state == SessionState::Deleted {
                return Ok(());
            }
            // Recheck after acquiring the account gate: another saved turn
            // may have acquired this session while cleanup was waiting.
            if service.shared_session(&session.id, &[])? {
                return Err(ServiceError::invalid(
                    "web chat is referenced by another saved entry; cleanup retained it",
                ));
            }
            if session.state == SessionState::Running {
                return Err(ServiceError::invalid("web conversation is still running"));
            }
            let account: Account = service.store.get("local", "account", &session.account_id)?;
            if session.mode != SessionMode::Temporary {
                if account.state != "ready" {
                    return Err(ServiceError::invalid(
                        "sign in and resolve the account before deleting web chats",
                    ));
                }
                service.backend.delete_conversation(
                    &account,
                    &session,
                    service.cleanup_cancel.clone(),
                )?;
            } else if !session.is_inactive() {
                if let Err(err) = service.backend.close(&account, &session) {
                    if err.code != ErrorCode::NotFound {
                        return Err(err);
                    }
                }
                session.target_id = None;
            }
            session.state = SessionState::Deleted;
            crate::service::clear_unneeded_session_history(&mut session);
            service.store.put("local", "session", &session.id, &session)
        })
        .await
        .map_err(ServiceError::storage)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cleanup_status_reports_zero_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let s = status(&store).unwrap();
        assert_eq!(s.pending, 0);
        assert_eq!(s.running, 0);
        assert_eq!(s.completed, 0);
        assert_eq!(s.failed, 0);
    }
}
