//! Workspace-side browser relay. Only protobufs and artifact bytes cross hosts.
use super::{client::RpcClient, codec, pb};
use crate::{
    agent::CancelToken,
    domain::*,
    service::{Backend, Emit},
    store::Store,
};
use futures_util::StreamExt;
use serde_json::json;
use std::{sync::Arc, time::Duration};
pub struct Relay {
    pub client: RpcClient,
    pub runtime: tokio::runtime::Handle,
    pub store: Store,
    pub peer: String,
}
impl Relay {
    fn artifact_to_remote(&self, account: &str, id: &str) -> Result<String> {
        let (artifact, file) = self.store.open_artifact(account, id)?;
        let value = self
            .runtime
            .block_on(self.client.put_artifact_verified_file(
                account,
                &artifact.name,
                &artifact.mime,
                &artifact.hash,
                artifact.size,
                file,
            ))?;
        Ok(value.id)
    }
    fn artifact_to_local(&self, account: &str, id: &str) -> Result<String> {
        self.runtime.block_on(async {
            let mut backoff = WATCH_RECONNECT_INITIAL;
            for attempt in 0..ARTIFACT_DOWNLOAD_MAX_ATTEMPTS {
                match download_artifact(&self.client, &self.store, account, id).await {
                    Ok(local_id) => return Ok(local_id),
                    Err(err)
                        if is_transient_transport(&err)
                            && attempt + 1 < ARTIFACT_DOWNLOAD_MAX_ATTEMPTS =>
                    {
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(WATCH_RECONNECT_MAX);
                    }
                    Err(err) => return Err(err),
                }
            }
            unreachable!("loop always returns on final attempt")
        })
    }
    fn verify_remote_session(
        &self,
        account: &Account,
        session: &mut Session,
        remote_id: &str,
    ) -> Result<()> {
        let recorded: RemoteTurnRef = self.store.get(&session.id, "remote", "turn")?;
        if recorded.server_id != self.peer {
            return Err(ServiceError::invalid(
                "saved web conversation belongs to a different browser daemon; reconnect to its original host",
            ));
        }
        let remote =
            match self
                .runtime
                .block_on(self.client.get_provider_session(pb::ProviderSessionRef {
                    id: remote_id.to_owned(),
                })) {
                Ok(remote) => remote,
                Err(err)
                    if err.code == ErrorCode::NotFound
                        && session.mode == SessionMode::Temporary =>
                {
                    session.state = SessionState::Invalidated;
                    return Err(ServiceError::session_unavailable(
                        "resume",
                        "session no longer available",
                    ));
                }
                Err(err) => return Err(err),
            };
        if remote.account_id != account.id {
            return Err(ServiceError::invalid(
                "remote session belongs to a different account",
            ));
        }
        let remote_mode = codec::session_mode_from(remote.mode)?;
        if remote_mode != session.mode {
            return Err(ServiceError::invalid("remote session mode mismatch"));
        }
        match codec::session_state_from(remote.state)? {
            SessionState::Deleted => {
                session.state = SessionState::Deleted;
                Err(ServiceError::invalid(
                    "this web conversation was deleted on the browser daemon; resume the saved conversation or start a new one to send its full context",
                ))
            }
            SessionState::OutcomeUnknown
                if session.mode == SessionMode::Temporary || session.remote_turns == 0 =>
            {
                session.state = SessionState::OutcomeUnknown;
                Err(ServiceError::new(
                    ErrorCode::SubmissionOutcomeUnknown,
                    "resume",
                    "remote session outcome is unknown; reconcile before retrying",
                ))
            }
            state
                if session.mode == SessionMode::Temporary
                    && state.is_unavailable_for_temporary_resume() =>
            {
                session.state = if state == SessionState::Closed {
                    SessionState::Closed
                } else {
                    SessionState::Invalidated
                };
                Err(ServiceError::session_unavailable(
                    "resume",
                    "session no longer available",
                ))
            }
            _ => Ok(()),
        }
    }
}

pub(super) async fn download_artifact(
    client: &RpcClient,
    store: &Store,
    account: &str,
    id: &str,
) -> Result<String> {
    Ok(client
        .download_artifact_to_store(store, account, id, "remote")
        .await?
        .id)
}

pub(super) const PROVIDER_CACHE_KIND: &str = "provider_cache";

impl Backend for Relay {
    fn provider_transport(&self, provider_id: &str) -> ProviderTransport {
        self.store
            .get::<crate::provider::ProviderInfo>("local", PROVIDER_CACHE_KIND, provider_id)
            .map(|info| info.transport)
            .unwrap_or(ProviderTransport::Web)
    }

    fn provider_allows_anonymous(&self, provider_id: &str) -> bool {
        self.store
            .get::<crate::provider::ProviderInfo>("local", PROVIDER_CACHE_KIND, provider_id)
            .map(|info| info.allow_anonymous)
            .unwrap_or(false)
    }

    fn first_byte_timeout_secs(&self, provider_id: &str) -> Option<u64> {
        let info = self
            .store
            .get::<crate::provider::ProviderInfo>("local", PROVIDER_CACHE_KIND, provider_id)
            .ok()?;
        if info.transport != ProviderTransport::Api {
            return None;
        }
        let secs = info
            .preset
            .as_deref()
            .and_then(crate::provider::api::openai_compat::presets::preset_defaults)
            .map_or(120, |p| p.first_byte_timeout_secs);
        Some(secs)
    }

    fn delete_conversation(
        &self,
        _account: &Account,
        session: &Session,
        cancel: CancelToken,
    ) -> Result<()> {
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        let recorded: RemoteTurnRef = self.store.get(&session.id, "remote", "turn")?;
        if recorded.server_id != self.peer {
            return Err(ServiceError::invalid(
                "web cleanup belongs to a different browser daemon; reconnect to its original host",
            ));
        }
        let id = session.remote_session_id.as_ref().ok_or_else(|| {
            ServiceError::invalid("remote web conversation identity is unavailable")
        })?;
        self.runtime.block_on(async {
            tokio::select! {
                result = self.client.delete_provider_conversation(pb::ProviderSessionRef { id: id.clone() }) => result,
                _ = cancel.cancelled() => Err(ServiceError::backend("cancelled".into(), false)),
            }
        })?;
        Ok(())
    }
    fn generate(
        &self,
        account: &Account,
        session: &mut Session,
        request: &TurnRequest,
        cancel: CancelToken,
        emit: Emit<'_>,
    ) -> Result<TurnResult> {
        if let Some(remote_id) = session.remote_session_id.clone() {
            self.verify_remote_session(account, session, &remote_id)?;
        }
        let mut remote = request.clone();
        remote.session_id = session.remote_session_id.clone(); // The remote identity is separate from Chrome URLs and workspace paths.
        remote.retention = SessionRetention::Retain;
        remote.reuse_scope = None;
        // A backend invocation is one logical local turn. Persist its unique key
        // below for reconciliation; a later turn must not reuse a failed turn's key.
        remote.idempotency_key = Some(format!(
            "relay-{}-{}-{}",
            self.peer,
            session.id,
            uuid::Uuid::new_v4().simple()
        ));
        remote.artifacts = request
            .artifacts
            .iter()
            .map(|id| self.artifact_to_remote(&account.id, id))
            .collect::<Result<_>>()?;
        remote.ephemeral_artifacts = request
            .ephemeral_artifacts
            .iter()
            .map(|id| self.artifact_to_remote(&account.id, id))
            .collect::<Result<_>>()?;
        for message in &mut remote.messages {
            for block in &mut message.blocks {
                if let Block::Artifact { artifact_id } = block {
                    *artifact_id = self.artifact_to_remote(&account.id, artifact_id)?;
                }
            }
        }
        let key = remote.idempotency_key.clone().unwrap();
        let mut turn_ref = RemoteTurnRef {
            server_id: self.peer.clone(),
            idempotency_key: key,
            run_id: None,
        };
        // Save reconciliation information before crossing the submission boundary.
        self.store.put(&session.id, "remote", "turn", &turn_ref)?;
        let run = self
            .runtime
            .block_on(self.client.create_turn(codec::request_to(remote)))
            .map_err(uncertain)?;
        turn_ref.run_id = Some(run.id.clone());
        self.store.put(&session.id, "remote", "turn", &turn_ref)?;
        let result = self.runtime.block_on(async {
            async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            }
            let idle_unlimited = request.timeout_secs == 0;
            let first_byte_unlimited = request.first_byte_timeout_secs == Some(0);
            let idle_timeout =
                (!idle_unlimited).then(|| Duration::from_secs(request.timeout_secs + 15));
            let first_byte_secs = if first_byte_unlimited {
                None
            } else {
                request
                    .first_byte_timeout_secs
                    .or_else(|| self.first_byte_timeout_secs(&account.provider))
                    .or_else(|| (!idle_unlimited).then_some(request.timeout_secs))
            };
            let effective_base = request.timeout_secs.max(first_byte_secs.unwrap_or(0));
            let hard_cap = (!idle_unlimited && !first_byte_unlimited).then(|| {
                tokio::time::Instant::now()
                    + Duration::from_secs(
                        crate::domain::max_turn_timeout_secs(effective_base) + 15,
                    )
            });
            let mut deadline = first_byte_secs.map(|fb| {
                let d = tokio::time::Instant::now()
                    + Duration::from_secs(fb.max(request.timeout_secs) + 15);
                hard_cap.map_or(d, |cap| d.min(cap))
            });
            let mut cancel_deadline: Option<tokio::time::Instant> = None;
            let mut received_first_stream_signal = false;
            let mut last_seq: i64 = 0;
            let mut stream: Option<super::client::TurnEventStream> = None;
            let mut reconnect_backoff = WATCH_RECONNECT_INITIAL;
            let mut next_reconnect_at = tokio::time::Instant::now();
            loop {
                if stream.is_none() {
                    let now = tokio::time::Instant::now();
                    if let Some(end) = cancel_deadline {
                        if now >= end {
                            return Err(ServiceError::new(
                                ErrorCode::SubmissionOutcomeUnknown,
                                "relay",
                                "remote cancellation outcome is unknown",
                            ));
                        }
                    } else if cancel.is_cancelled() || deadline.is_some_and(|d| now >= d) {
                        request_remote_cancel(&self.client, run.clone()).await?;
                        cancel_deadline =
                            Some(tokio::time::Instant::now() + REMOTE_CANCEL_TIMEOUT);
                        next_reconnect_at = tokio::time::Instant::now();
                        reconnect_backoff = WATCH_RECONNECT_INITIAL;
                        continue;
                    }
                    let active_deadline = cancel_deadline.or(deadline);
                    if now < next_reconnect_at {
                        let wake = active_deadline
                            .map_or(next_reconnect_at, |d| next_reconnect_at.min(d));
                        tokio::select! {
                            _ = tokio::time::sleep_until(wake) => continue,
                            _ = cancel.cancelled(), if cancel_deadline.is_none() => continue,
                        }
                    }
                    let cursor = pb::TurnEventCursor {
                        turn_id: run.id.clone(),
                        after: last_seq,
                    };
                    let opened = tokio::select! {
                        res = self.client.watch_turn_events(cursor) => Some(res),
                        _ = sleep_until_opt(active_deadline) => None,
                        _ = cancel.cancelled(), if cancel_deadline.is_none() => None,
                    };
                    match opened {
                        Some(Ok(new_stream)) => {
                            stream = Some(new_stream);
                            reconnect_backoff = WATCH_RECONNECT_INITIAL;
                        }
                        Some(Err(err))
                            if is_transient_transport(&err)
                                && (cancel_deadline.is_some() || !cancel.is_cancelled())
                                && active_deadline.is_none_or(|d| tokio::time::Instant::now() < d) =>
                        {
                            next_reconnect_at = tokio::time::Instant::now() + reconnect_backoff;
                            reconnect_backoff =
                                (reconnect_backoff * 2).min(WATCH_RECONNECT_MAX);
                        }
                        Some(Err(err)) => return Err(uncertain(err)),
                        None => continue,
                    }
                    continue;
                }
                let active_deadline = cancel_deadline.or(deadline);
                let active_stream = stream.as_mut().expect("checked above");
                tokio::select! {
                    biased;
                    _ = cancel.cancelled(), if cancel_deadline.is_none() => {
                        request_remote_cancel(&self.client, run.clone()).await?;
                        cancel_deadline =
                            Some(tokio::time::Instant::now() + REMOTE_CANCEL_TIMEOUT);
                    }
                    _ = sleep_until_opt(active_deadline) => {
                        if cancel_deadline.is_some() {
                            return Err(ServiceError::new(
                                ErrorCode::SubmissionOutcomeUnknown,
                                "relay",
                                "remote cancellation outcome is unknown",
                            ));
                        }
                        request_remote_cancel(&self.client, run.clone()).await?;
                        cancel_deadline =
                            Some(tokio::time::Instant::now() + REMOTE_CANCEL_TIMEOUT);
                    }
                    item = active_stream.next() => match item {
                        Some(Ok(raw_event)) => {
                            let event = codec::event_from(raw_event)?;
                            if event.sequence > 0 && event.sequence <= last_seq {
                                continue;
                            }
                            if event.sequence > last_seq {
                                last_seq = event.sequence;
                            }
                            if event.kind == "session" {
                                session.remote_session_id = event.data["session_id"].as_str().map(str::to_owned);
                                self.store.put("local", "session", &session.id, session)?;
                                emit("remote_session", json!({"session_id": session.id}))?;
                            } else if [
                                "text_delta",
                                "thought_delta",
                                "thought_redacted",
                                "stream_alive",
                                "model_info",
                                "submitted",
                                "uploading",
                                "prompt_size",
                                "cache_hit",
                                "browser_stage",
                                "provider_stage",
                            ]
                            .contains(&event.kind.as_str())
                            {
                                let mut data = event.data;
                                if data.get("session_id").is_some() { data["session_id"] = json!(session.id); }
                                let is_stream_signal = matches!(
                                    event.kind.as_str(),
                                    "text_delta"
                                        | "thought_delta"
                                        | "thought_redacted"
                                        | "stream_alive"
                                ) || (event.kind == "browser_stage"
                                    && matches!(
                                        data.get("stage").and_then(serde_json::Value::as_str),
                                        Some("thinking" | "generating")
                                    ));
                                emit(&event.kind, data)?;
                                if is_stream_signal {
                                    let first_transition = !received_first_stream_signal;
                                    received_first_stream_signal = true;
                                    match idle_timeout {
                                        Some(idle) => {
                                            let extended = tokio::time::Instant::now() + idle;
                                            let extended = hard_cap
                                                .map_or(extended, |cap| extended.min(cap));
                                            if first_transition
                                                || deadline.is_none_or(|d| extended > d)
                                            {
                                                deadline = Some(extended);
                                            }
                                        }
                                        None => {
                                            deadline = None;
                                        }
                                    }
                                }
                            }
                        }
                        Some(Err(err)) => {
                            if is_transient_transport(&err)
                                && (cancel_deadline.is_some() || !cancel.is_cancelled())
                                && active_deadline.is_none_or(|d| tokio::time::Instant::now() < d)
                            {
                                stream = None;
                                next_reconnect_at =
                                    tokio::time::Instant::now() + reconnect_backoff;
                                reconnect_backoff =
                                    (reconnect_backoff * 2).min(WATCH_RECONNECT_MAX);
                            } else {
                                return Err(uncertain(err));
                            }
                        }
                        None => break,
                    },
                }
            }
            let get_deadline = cancel_deadline.or(deadline);
            let mut get_backoff = WATCH_RECONNECT_INITIAL;
            let raw_turn = loop {
                let now = tokio::time::Instant::now();
                if get_deadline.is_some_and(|d| now >= d)
                    || (cancel_deadline.is_none() && cancel.is_cancelled())
                {
                    return Err(ServiceError::new(
                        ErrorCode::SubmissionOutcomeUnknown,
                        "relay",
                        "remote outcome is unknown; reconcile the recorded run and idempotency key before retrying",
                    ));
                }
                let fetched = tokio::select! {
                    biased;
                    _ = cancel.cancelled(), if cancel_deadline.is_none() => None,
                    _ = sleep_until_opt(get_deadline) => None,
                    res = self.client.get_turn(run.clone()) => Some(res),
                };
                match fetched {
                    Some(Ok(turn)) => break turn,
                    Some(Err(err))
                        if is_transient_transport(&err)
                            && (cancel_deadline.is_some() || !cancel.is_cancelled())
                            && get_deadline.is_none_or(|d| tokio::time::Instant::now() < d) =>
                    {
                        let next = tokio::time::Instant::now() + get_backoff;
                        let wake = get_deadline.map_or(next, |d| next.min(d));
                        get_backoff = (get_backoff * 2).min(WATCH_RECONNECT_MAX);
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled(), if cancel_deadline.is_none() => {
                                return Err(uncertain(err));
                            }
                            _ = tokio::time::sleep_until(wake) => {}
                        }
                    }
                    Some(Err(err)) => return Err(uncertain(err)),
                    None => {
                        return Err(ServiceError::new(
                            ErrorCode::SubmissionOutcomeUnknown,
                            "relay",
                            "remote outcome is unknown; reconcile the recorded run and idempotency key before retrying",
                        ));
                    }
                }
            };
            let turn = codec::turn_from(raw_turn)?;
            if let Some(error) = turn.error { return Err(error); }
            turn.result.ok_or_else(|| ServiceError::new(ErrorCode::SubmissionOutcomeUnknown, "relay", "event stream ended before a terminal outcome was recorded"))
        })?;
        session.remote_session_id = Some(result.session_id.clone());
        session.remote_turns += 1;
        Ok(TurnResult {
            session_id: session.id.clone(),
            artifacts: result
                .artifacts
                .iter()
                .map(|id| self.artifact_to_local(&account.id, id))
                .collect::<Result<_>>()?,
            ..result
        })
    }
    fn close(&self, _account: &Account, session: &Session) -> Result<()> {
        if let Some(id) = &session.remote_session_id {
            self.runtime.block_on(
                self.client
                    .close_provider_session(pb::ProviderSessionRef { id: id.clone() }),
            )?;
        }
        Ok(())
    }
    fn media(&self, account: &Account, session: &Session) -> Result<Vec<String>> {
        let id = session
            .remote_session_id
            .as_ref()
            .ok_or_else(|| ServiceError::invalid("session has no remote conversation"))?;
        let value = self.runtime.block_on(
            self.client
                .recover_media(pb::ProviderSessionRef { id: id.clone() }),
        )?;
        value
            .artifacts
            .into_iter()
            .map(|a| self.artifact_to_local(&account.id, &a.id))
            .collect()
    }
}

pub async fn workspace(
    root: &std::path::Path,
    connection: super::client::Connection,
) -> Result<Arc<super::host::Host>> {
    workspace_with_provider(root, connection, None).await
}

pub(crate) async fn workspace_with_provider(
    root: &std::path::Path,
    connection: super::client::Connection,
    provider: Option<Arc<super::host::Host>>,
) -> Result<Arc<super::host::Host>> {
    let store = Store::open(root)?;
    let lease = super::host::Host::lease(root)?;
    let client = match &connection {
        super::client::Connection::Local => RpcClient::embedded(
            match provider {
                Some(host) => host,
                None => super::host::Host::provider(&super::server_cmd::state_dir())?,
            },
            tokio::runtime::Handle::current(),
        )?,
        _ => RpcClient::connect(&connection).await?,
    };
    let info = client.get_info(pb::Empty {}).await.map_err(|mut error| {
        error.message = format!(
            "provider daemon handshake failed ({}): {}",
            connection.description(),
            error.message
        );
        if error.code == ErrorCode::AuthRequired {
            error.message.push_str(
                "; check the explicitly selected connection and its token against the running provider daemon configuration",
            );
        }
        error
    })?;
    if info.role != "provider" {
        return Err(ServiceError::new(
            ErrorCode::InvalidRequest,
            "connect",
            format!(
                "endpoint is not a provider server ({}); use the address of `vxc server`",
                connection.description()
            ),
        ));
    }
    let (transport, endpoint) = match &connection {
        super::client::Connection::Grpc { endpoint, .. } => {
            ("grpc", super::client::endpoint_description(endpoint))
        }
        super::client::Connection::Local => ("local", String::new()),
    };
    let provider_connection = pb::ProviderConnection {
        transport: transport.into(),
        endpoint,
        server_id: info.server_id.clone(),
        connected: true,
        error: String::new(),
        connected_clients: None,
    };
    let previous = store.get::<String>("local", "host", "provider_peer").ok();
    if previous.as_deref() != Some(&info.server_id) {
        for account in store.list::<Account>("local", "account")? {
            store.put(
                &account.id,
                "catalog",
                "models",
                &ModelCatalogRecord::default(),
            )?;
        }
        for mut session in store.list::<Session>("local", "session")? {
            session.state = SessionState::Closed;
            store.put("local", "session", &session.id, &session)?;
        }
        store.put("local", "host", "provider_peer", &info.server_id)?;
    }
    for account in client.list_accounts(pb::Empty {}).await?.accounts {
        let value = codec::account_from(account)?;
        store.put("local", "account", &value.id, &value)?;
    }
    if let Ok(status) = client.get_status(pb::Empty {}).await {
        for p in &status.providers {
            let info = codec::provider_info_from(p.clone());
            let _ = store.put("local", PROVIDER_CACHE_KIND, &info.id, &info);
        }
        if let Some(active) = status.active_account_id {
            let _ = store.set_active_account_id(&active);
        }
    }
    let backend = Arc::new(Relay {
        client: client.clone(),
        runtime: tokio::runtime::Handle::current(),
        store: store.clone(),
        peer: info.server_id,
    });
    let service = crate::service::Service::new(store, backend)?;
    super::host::Host::with_connection(
        service,
        Some(client),
        "workspace",
        Some(lease),
        Some(provider_connection),
        crate::provider::ProviderRegistry::with_builtins(),
    )
}

const WATCH_RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const WATCH_RECONNECT_MAX: Duration = Duration::from_secs(5);
const REMOTE_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const ARTIFACT_DOWNLOAD_MAX_ATTEMPTS: usize = 3;

async fn request_remote_cancel(client: &RpcClient, run: pb::TurnRef) -> Result<()> {
    match tokio::time::timeout(REMOTE_CANCEL_TIMEOUT, client.cancel_turn(run)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => Err(uncertain(err)),
        Err(_) => Err(ServiceError::new(
            ErrorCode::SubmissionOutcomeUnknown,
            "relay",
            "remote cancellation outcome is unknown",
        )),
    }
}

fn is_transient_transport(error: &ServiceError) -> bool {
    error.code == ErrorCode::TransportDisconnected
        || (error.code == ErrorCode::DeadlineExceeded && error.stage == "rpc")
}

fn uncertain(error: ServiceError) -> ServiceError {
    if matches!(
        error.code,
        ErrorCode::TransportDisconnected | ErrorCode::DeadlineExceeded
    ) {
        ServiceError::new(ErrorCode::SubmissionOutcomeUnknown, "relay", "remote outcome is unknown; reconcile the recorded run and idempotency key before retrying")
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct SlowStreamingBackend;
    impl Backend for SlowStreamingBackend {
        fn generate(
            &self,
            _account: &Account,
            session: &mut Session,
            _request: &TurnRequest,
            _cancel: CancelToken,
            emit: Emit<'_>,
        ) -> Result<TurnResult> {
            emit("text_delta", json!({ "text": "part-1" }))?;
            std::thread::sleep(Duration::from_millis(500));
            emit("text_delta", json!({ "text": "part-2" }))?;
            Ok(TurnResult {
                session_id: session.id.clone(),
                text: "part-1part-2".into(),
                tool_calls: Vec::new(),
                artifacts: Vec::new(),
                model: Some("test-model".into()),
                elapsed_ms: 500,
                usage: None,
                finish_reason: Some("stop".into()),
                thoughts: Vec::new(),
                timing: StepTiming::default(),
            })
        }
        fn close(&self, _account: &Account, _session: &Session) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn relay_resumes_watch_turn_events_after_mid_turn_blackhole() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let mut ca_params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::DigitalSignature,
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "volvoxcode Root CA");
        let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();

        let mut leaf_params = rcgen::CertificateParams::new(vec!["daemon.example".into()]).unwrap();
        leaf_params.is_ca = rcgen::IsCa::ExplicitNoCa;
        leaf_params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.use_authority_key_identifier_extension = true;
        let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key).unwrap();

        let pin = super::super::tls::certificate_fingerprint(ca_cert.der().as_ref());
        let cert_pem = format!("{}{}", leaf_cert.pem(), ca_cert.pem()).into_bytes();
        let key_pem = leaf_key.serialize_pem().into_bytes();
        let identity = super::super::server::TlsIdentity::from_pem(cert_pem, key_pem);

        let server_dir = tempfile::tempdir().unwrap();
        let server_store = Store::open(server_dir.path()).unwrap();
        let account = Account {
            id: "acc-test".into(),
            provider: "gemini-web".into(),
            state: "ready".into(),
            identity: None,
            label: Some("Test".into()),
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: true,
        };
        server_store
            .put("local", "account", &account.id, &account)
            .unwrap();
        let server_service =
            crate::service::Service::new(server_store, Arc::new(SlowStreamingBackend)).unwrap();
        let server_host = super::super::host::Host::with_connection(
            server_service,
            None,
            "provider",
            None,
            None,
            crate::provider::ProviderRegistry::with_builtins(),
        )
        .unwrap();

        let blackhole = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));
        let held_sockets = Arc::new(tokio::sync::Mutex::new(Vec::new()));

        let (proxy_addr, server_task, proxy_task) = rt.block_on(async {
            let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend_addr = backend_listener.local_addr().unwrap();
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(backend_listener);
            let sh = server_host.clone();
            let server_task = tokio::spawn(async move {
                let _ = super::super::server::serve(
                    sh,
                    Some("test-relay-token".into()),
                    incoming,
                    Some(identity),
                )
                .await;
            });

            let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            let proxy_bh = blackhole.clone();
            let proxy_acc = accepted.clone();
            let proxy_held = held_sockets.clone();
            let proxy_task = tokio::spawn(async move {
                loop {
                    let Ok((mut client_stream, _)) = proxy_listener.accept().await else {
                        break;
                    };
                    let conn_idx = proxy_acc.fetch_add(1, Ordering::SeqCst);
                    let Ok(mut server_stream) = tokio::net::TcpStream::connect(backend_addr).await
                    else {
                        break;
                    };
                    let bh = proxy_bh.clone();
                    let held = proxy_held.clone();
                    tokio::spawn(async move {
                        if conn_idx == 0 {
                            let (mut cr, mut cw) = client_stream.into_split();
                            let (mut sr, mut sw) = server_stream.into_split();
                            let bh1 = bh.clone();
                            let c2s = tokio::spawn(async move {
                                let mut buf = [0u8; 4096];
                                loop {
                                    if bh1.load(Ordering::SeqCst) {
                                        break;
                                    }
                                    match tokio::time::timeout(
                                        Duration::from_millis(20),
                                        cr.read(&mut buf),
                                    )
                                    .await
                                    {
                                        Ok(Ok(0)) | Ok(Err(_)) => break,
                                        Ok(Ok(n)) => {
                                            if bh1.load(Ordering::SeqCst)
                                                || sw.write_all(&buf[..n]).await.is_err()
                                            {
                                                break;
                                            }
                                        }
                                        Err(_) => continue,
                                    }
                                }
                                (cr, sw)
                            });
                            let bh2 = bh.clone();
                            let s2c = tokio::spawn(async move {
                                let mut buf = [0u8; 4096];
                                loop {
                                    if bh2.load(Ordering::SeqCst) {
                                        break;
                                    }
                                    match tokio::time::timeout(
                                        Duration::from_millis(20),
                                        sr.read(&mut buf),
                                    )
                                    .await
                                    {
                                        Ok(Ok(0)) | Ok(Err(_)) => break,
                                        Ok(Ok(n)) => {
                                            if bh2.load(Ordering::SeqCst)
                                                || cw.write_all(&buf[..n]).await.is_err()
                                            {
                                                break;
                                            }
                                        }
                                        Err(_) => continue,
                                    }
                                }
                                (sr, cw)
                            });
                            let h1 = c2s.await.unwrap();
                            let h2 = s2c.await.unwrap();
                            held.lock().await.push((h1, h2));
                        } else {
                            let _ = tokio::io::copy_bidirectional(
                                &mut client_stream,
                                &mut server_stream,
                            )
                            .await;
                        }
                    });
                }
            });
            (proxy_addr, server_task, proxy_task)
        });

        let endpoint = crate::url_lite::Url::parse(&format!("https://{proxy_addr}")).unwrap();
        let channel = rt
            .block_on(super::super::tls::connect_with_keepalive(
                &endpoint,
                &pin,
                None,
                Some("daemon.example"),
                Duration::from_millis(100),
                Duration::from_millis(150),
            ))
            .unwrap();
        let client = RpcClient::from_grpc_channel(channel, "test-relay-token".into());

        let local_dir = tempfile::tempdir().unwrap();
        let local_store = Store::open(local_dir.path()).unwrap();
        let relay = Relay {
            client,
            runtime: rt.handle().clone(),
            store: local_store,
            peer: server_host.info().server_id,
        };

        let mut session = Session {
            id: "sess-1".into(),
            provider: account.provider.clone(),
            account_id: account.id.clone(),
            mode: SessionMode::Temporary,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: Vec::new(),
            state: SessionState::default(),
            model: Some("test-model".into()),
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 0,
            last_used: 0,
            reuse_scope: None,
            transport: ProviderTransport::Web,
        };
        let mut request = TurnRequest::text("hello");
        request.account_id = account.id.clone();
        request.mode = SessionMode::Temporary;
        request.retention = SessionRetention::Retain;
        request.model = Some("test-model".into());
        request.timeout_secs = 15;

        let deltas = Arc::new(Mutex::new(Vec::<String>::new()));
        let deltas_cb = deltas.clone();
        let bh_cb = blackhole.clone();
        let mut emit = |kind: &str, data: serde_json::Value| -> Result<()> {
            if kind == "text_delta" {
                if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                    deltas_cb.lock().unwrap().push(text.to_owned());
                    if text == "part-1" {
                        // Simulate router reboot right after the first chunk arrives.
                        bh_cb.store(true, Ordering::SeqCst);
                    }
                }
            }
            Ok(())
        };

        let result = relay
            .generate(
                &account,
                &mut session,
                &request,
                CancelToken::new(),
                &mut emit,
            )
            .expect("relay should recover from mid-turn blackhole and finish");

        assert_eq!(result.text, "part-1part-2");
        assert_eq!(*deltas.lock().unwrap(), vec!["part-1", "part-2"]);
        assert!(
            accepted.load(Ordering::SeqCst) >= 2,
            "expected automatic reconnect after blackhole"
        );

        server_host.shutdown();
        proxy_task.abort();
        drop(held_sockets);
        rt.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        });
    }

    #[test]
    fn transient_transport_excludes_server_domain_deadlines() {
        assert!(is_transient_transport(&ServiceError::new(
            ErrorCode::TransportDisconnected,
            "rpc",
            "broken pipe",
        )));
        assert!(is_transient_transport(&ServiceError::new(
            ErrorCode::DeadlineExceeded,
            "rpc",
            "event stream did not start within 45 seconds",
        )));
        assert!(!is_transient_transport(&ServiceError::new(
            ErrorCode::DeadlineExceeded,
            "backend",
            "provider timed out",
        )));
        assert!(!is_transient_transport(&ServiceError::new(
            ErrorCode::AuthRequired,
            "rpc",
            "invalid token",
        )));
    }

    struct FastStreamingBackend;
    impl Backend for FastStreamingBackend {
        fn generate(
            &self,
            _account: &Account,
            session: &mut Session,
            _request: &TurnRequest,
            cancel: CancelToken,
            emit: Emit<'_>,
        ) -> Result<TurnResult> {
            for i in 0..500 {
                if cancel.is_cancelled() {
                    return Err(ServiceError::new(
                        ErrorCode::Cancelled,
                        "backend",
                        "cancelled",
                    ));
                }
                emit("text_delta", json!({ "text": format!("c{i}") }))?;
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(TurnResult {
                session_id: session.id.clone(),
                text: "done".into(),
                tool_calls: Vec::new(),
                artifacts: Vec::new(),
                model: Some("test-model".into()),
                elapsed_ms: 5000,
                usage: None,
                finish_reason: Some("stop".into()),
                thoughts: Vec::new(),
                timing: StepTiming::default(),
            })
        }
        fn close(&self, _account: &Account, _session: &Session) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn relay_cancels_promptly_during_fast_token_streaming() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let server_dir = tempfile::tempdir().unwrap();
        let server_store = Store::open(server_dir.path()).unwrap();
        let account = Account {
            id: "acc-fast".into(),
            provider: "gemini-web".into(),
            state: "ready".into(),
            identity: None,
            label: Some("Fast".into()),
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: true,
        };
        server_store
            .put("local", "account", &account.id, &account)
            .unwrap();
        let server_service =
            crate::service::Service::new(server_store, Arc::new(FastStreamingBackend)).unwrap();
        let server_host = super::super::host::Host::with_connection(
            server_service,
            None,
            "provider",
            None,
            None,
            crate::provider::ProviderRegistry::with_builtins(),
        )
        .unwrap();

        let client = RpcClient::embedded(server_host.clone(), rt.handle().clone()).unwrap();
        let local_dir = tempfile::tempdir().unwrap();
        let local_store = Store::open(local_dir.path()).unwrap();
        let relay = Relay {
            client,
            runtime: rt.handle().clone(),
            store: local_store,
            peer: server_host.info().server_id,
        };

        let mut session = Session {
            id: "sess-fast".into(),
            provider: account.provider.clone(),
            account_id: account.id.clone(),
            mode: SessionMode::Temporary,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: Vec::new(),
            state: SessionState::default(),
            model: Some("test-model".into()),
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 0,
            last_used: 0,
            reuse_scope: None,
            transport: ProviderTransport::Web,
        };
        let mut request = TurnRequest::text("fast");
        request.account_id = account.id.clone();
        request.mode = SessionMode::Temporary;
        request.retention = SessionRetention::Retain;
        request.timeout_secs = 15;

        let cancel = CancelToken::new();
        let cancel_trigger = cancel.clone();
        let seen = Arc::new(AtomicUsize::new(0));
        let seen_cb = seen.clone();
        let mut emit = |kind: &str, _data: serde_json::Value| -> Result<()> {
            if kind == "text_delta" && seen_cb.fetch_add(1, Ordering::SeqCst) == 2 {
                cancel_trigger.cancel();
            }
            Ok(())
        };

        let started = std::time::Instant::now();
        let err = relay
            .generate(&account, &mut session, &request, cancel, &mut emit)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation during fast streaming took too long: {:?}",
            started.elapsed()
        );
        server_host.shutdown();
    }
}
