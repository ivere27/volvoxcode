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
    fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
        let key = if provider_id.is_empty() {
            crate::provider::DEFAULT_PROVIDER_ID
        } else {
            provider_id
        };
        self.store
            .get::<crate::provider::ProviderInfo>("local", PROVIDER_CACHE_KIND, key)
            .ok()
    }

    fn list_providers(&self) -> Vec<crate::provider::ProviderInfo> {
        self.store
            .list::<crate::provider::ProviderInfo>("local", PROVIDER_CACHE_KIND)
            .unwrap_or_default()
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
        let mut resolved_model: Option<String> = None;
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
                                if event.kind == "model_info" {
                                    if let Some(model) = data
                                        .get("model")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty() && !is_gateway_default_model(s))
                                    {
                                        resolved_model = Some(model.to_owned());
                                    }
                                }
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
        if let Some(model) = resolved_model {
            session.model = Some(model);
        }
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
    let (client, embedded_provider) = match &connection {
        super::client::Connection::Local => {
            let embedded = match provider {
                Some(host) => host,
                None => super::host::Host::provider(&super::server_cmd::state_dir())?,
            };
            let client =
                RpcClient::embedded(Arc::clone(&embedded), tokio::runtime::Handle::current())?;
            (client, Some(embedded))
        }
        _ => (RpcClient::connect(&connection).await?, None),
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
    let status = client.get_status(pb::Empty {}).await?;
    super::host_sync::sync_provider_host_cache(&store, &status)?;
    let backend = Arc::new(Relay {
        client: client.clone(),
        runtime: tokio::runtime::Handle::current(),
        store: store.clone(),
        peer: info.server_id,
    });
    let service = crate::service::Service::new(store, backend)?;
    super::host::Host::workspace_with_shared_browser_control(
        service,
        Some(client),
        Some(lease),
        Some(provider_connection),
        embedded_provider
            .as_ref()
            .map(|host| host.shared_browser_control()),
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
        let server_host = super::super::host::Host::provider_with_service(
            server_service,
            crate::provider::ProviderRegistry::with_builtins(),
            None,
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
        let server_host = super::super::host::Host::provider_with_service(
            server_service,
            crate::provider::ProviderRegistry::with_builtins(),
            None,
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workspace_relay_propagates_api_provider_ssot_native_tools_and_prunes_stale_cache() {
        use crate::core::{
            orchestrator::{ProviderSessionLifecycle, RunBackendSpec, RuntimeToolBridges},
            service_backend::service_backend_factory,
        };

        let prov_dir = tempfile::tempdir().unwrap();
        let prov_empty_dir = prov_dir.path().join("providers");
        let provider_host = super::super::host::Host::provider_with_providers_dir(
            prov_dir.path(),
            Some(&prov_empty_dir),
        )
        .unwrap();
        let prov_client = RpcClient::embedded(
            Arc::clone(&provider_host),
            tokio::runtime::Handle::current(),
        )
        .unwrap();

        // Register OpenAI-compatible DeepSeek API provider with native_tools=true,
        // context_window=128_000, and custom first_byte_timeout_secs=45 + active account.
        prov_client
            .upsert_provider(pb::UpsertProviderRequest {
                provider: Some(pb::ProviderSpec {
                    id: "deepseek".into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    default_model: Some("deepseek-chat".into()),
                    capabilities: Some(pb::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    }),
                    config: Some(pb::provider_spec::Config::OpenaiCompat(
                        pb::OpenAiCompatConfig {
                            base_url: "https://api.deepseek.com/v1".into(),
                            preset: Some("deepseek".into()),
                            auth_mode: pb::AuthMode::ApiKey as i32,
                            context_window: Some(128_000),
                            first_byte_timeout_secs: Some(45),
                            ..Default::default()
                        },
                    )),
                }),
                ensure_default_account: true,
                initial_credentials: Some(pb::AccountCredentials {
                    api_key: Some("sk-test-deepseek".into()),
                    ..Default::default()
                }),
                set_active: true,
            })
            .await
            .unwrap();
        // Also ensure a web account for contrast (`is_api_account("gemini") == false`).
        prov_client
            .ensure_provider_account(pb::ProviderRef {
                id: "gemini-web".into(),
            })
            .await
            .unwrap();

        // Pre-seed stale provider_cache and stale account in the workspace store before startup.
        let ws_dir = tempfile::tempdir().unwrap();
        {
            let pre_store = Store::open(ws_dir.path()).unwrap();
            let stale_provider = crate::provider::ProviderInfo {
                id: "stale-provider".into(),
                name: "Stale".into(),
                version: "v1".into(),
                transport: ProviderTransport::Api,
                kind: "openai_compat".into(),
                source: "runtime".into(),
                endpoint: None,
                default_model: "stale".into(),
                capabilities: crate::provider::ProviderCapabilities::default(),
                auth_mode: AuthMode::ApiKey,
                preset: None,
                context_window: None,
                warnings: vec![],
                inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
                allow_anonymous: false,
                first_byte_timeout_secs: Some(15),
            };
            pre_store
                .put(
                    "local",
                    PROVIDER_CACHE_KIND,
                    "stale-provider",
                    &stale_provider,
                )
                .unwrap();
            pre_store
                .put(
                    "local",
                    "account",
                    "stale-account",
                    &Account {
                        id: "stale-account".into(),
                        provider: "stale-provider".into(),
                        state: "ready".into(),
                        identity: None,
                        label: None,
                        browser: None,
                        api_key_env: None,
                        user_field: None,
                        header_names: vec![],
                        credentials_configured: false,
                    },
                )
                .unwrap();
        }

        // Connect Workspace host via relay::workspace_with_provider.
        let ws_host = workspace_with_provider(
            ws_dir.path(),
            super::super::client::Connection::Local,
            Some(Arc::clone(&provider_host)),
        )
        .await
        .unwrap();

        // Typed HostRole enforcement.
        assert!(ws_host.is_workspace());
        assert!(!ws_host.is_provider());
        assert!(ws_host.provider_state().is_err());

        // Local daemon shares one BrowserControlRegistry across workspace and provider hosts.
        assert!(Arc::ptr_eq(
            &ws_host.shared_browser_control(),
            &provider_host.shared_browser_control()
        ));

        // Stale cache entries must be pruned on startup.
        assert!(ws_host.service.provider_info("stale-provider").is_none());
        assert!(ws_host
            .service
            .store
            .get::<Account>("local", "account", "stale-account")
            .is_err());

        // SSOT metadata propagated through Relay without preset guessing.
        let ds_info = ws_host
            .service
            .provider_info("deepseek")
            .expect("deepseek synced into workspace provider_cache");
        assert_eq!(ds_info.transport, ProviderTransport::Api);
        assert!(ds_info.capabilities.native_tools);
        assert_eq!(ds_info.context_window, Some(128_000));
        assert_eq!(ds_info.first_byte_timeout_secs, Some(45));
        assert_eq!(
            ws_host.service.provider_info("").map(|p| p.id),
            Some(crate::provider::DEFAULT_PROVIDER_ID.to_owned())
        );

        // ServiceAgentBackend sees native_tools=true and context_window=128_000 for both lifecycles.
        let factory = service_backend_factory(Arc::clone(&ws_host.service));
        for lifecycle in [
            ProviderSessionLifecycle::RetainForSession,
            ProviderSessionLifecycle::OneShotSubagent,
        ] {
            let mut backend = factory(&RunBackendSpec {
                workspace: pb::Workspace::default(),
                session: pb::Session {
                    id: "ses-check".into(),
                    ..Default::default()
                },
                profile: pb::AgentProfile {
                    id: "coding".into(),
                    ..Default::default()
                },
                model_selection: Some(pb::ModelSelection {
                    account_id: "deepseek".into(),
                    model: None,
                    thinking: None,
                }),
                temporary: lifecycle == ProviderSessionLifecycle::OneShotSubagent,
                lifecycle,
            })
            .unwrap();
            assert!(
                backend.supports_native_tools(),
                "expected native tools for {lifecycle:?}"
            );
            assert_eq!(backend.context_window(), Some(128_000));
        }

        // RuntimeToolBridges classifies API vs Web accounts using Service SSOT.
        let bridges = RuntimeToolBridges {
            service: Arc::clone(&ws_host.service),
            browser_control: Arc::new(crate::browser_control::BrowserControlRegistry::default()),
            secrets: crate::secrets::SecretStore::for_home(ws_dir.path()),
        };
        assert!(bridges.is_api_account("deepseek"));
        assert!(!bridges.is_api_account("gemini"));

        // Runtime UpsertProvider through Workspace host immediately updates newly built backends.
        let ws_client =
            RpcClient::embedded(Arc::clone(&ws_host), tokio::runtime::Handle::current()).unwrap();
        ws_client
            .upsert_provider(pb::UpsertProviderRequest {
                provider: Some(pb::ProviderSpec {
                    id: "deepseek".into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    default_model: Some("deepseek-chat".into()),
                    capabilities: Some(pb::ProviderCapabilities {
                        native_tools: false,
                        streaming: true,
                        ..Default::default()
                    }),
                    config: Some(pb::provider_spec::Config::OpenaiCompat(
                        pb::OpenAiCompatConfig {
                            base_url: "https://api.deepseek.com/v1".into(),
                            preset: Some("deepseek".into()),
                            auth_mode: pb::AuthMode::ApiKey as i32,
                            context_window: Some(64_000),
                            first_byte_timeout_secs: Some(90),
                            ..Default::default()
                        },
                    )),
                }),
                ensure_default_account: false,
                initial_credentials: None,
                set_active: false,
            })
            .await
            .unwrap();
        let updated = ws_host.service.provider_info("deepseek").unwrap();
        assert!(!updated.capabilities.native_tools);
        assert_eq!(updated.context_window, Some(64_000));
        assert_eq!(updated.first_byte_timeout_secs, Some(90));
        let mut updated_backend = factory(&RunBackendSpec {
            workspace: pb::Workspace::default(),
            session: pb::Session {
                id: "ses-check-2".into(),
                ..Default::default()
            },
            profile: pb::AgentProfile {
                id: "coding".into(),
                ..Default::default()
            },
            model_selection: Some(pb::ModelSelection {
                account_id: "deepseek".into(),
                model: None,
                thinking: None,
            }),
            temporary: false,
            lifecycle: ProviderSessionLifecycle::RetainForSession,
        })
        .unwrap();
        assert!(!updated_backend.supports_native_tools());
        assert_eq!(updated_backend.context_window(), Some(64_000));

        // UpsertAccount with set_active=true refreshes provider_cache too (even if locally evicted).
        ws_host
            .service
            .store
            .delete("local", PROVIDER_CACHE_KIND, "deepseek")
            .unwrap();
        assert!(ws_host.service.provider_info("deepseek").is_none());
        ws_client
            .upsert_account(pb::UpsertAccountRequest {
                provider: "deepseek".into(),
                id: Some("deepseek-alt".into()),
                label: Some("Alt".into()),
                identity: None,
                credentials: Some(pb::AccountCredentials {
                    api_key: Some("sk-alt".into()),
                    ..Default::default()
                }),
                set_active: true,
            })
            .await
            .unwrap();
        assert!(ws_host.service.provider_info("deepseek").is_some());

        // EnsureProviderAccount also refreshes provider_cache.
        ws_host
            .service
            .store
            .delete("local", PROVIDER_CACHE_KIND, "deepseek")
            .unwrap();
        ws_client
            .ensure_provider_account(pb::ProviderRef {
                id: "deepseek".into(),
            })
            .await
            .unwrap();
        assert!(ws_host.service.provider_info("deepseek").is_some());

        // Runtime DeleteProvider immediately removes metadata from workspace cache.
        ws_client
            .delete_provider(pb::DeleteProviderRequest {
                id: "deepseek".into(),
                cascade_accounts: true,
            })
            .await
            .unwrap();
        assert!(ws_host.service.provider_info("deepseek").is_none());

        ws_client.close().await.unwrap();
        prov_client.close().await.unwrap();
        ws_host.shutdown();
        provider_host.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_api_spawn_agent_over_relay_uses_native_tools_no_leases_and_no_close_stall() {
        use crate::core::auth::CallerIdentity;
        use axum::{
            body::Body, extract::State, http::StatusCode, response::Response, routing::post, Router,
        };

        // Mock OpenAI-compatible SSE server recording every request payload.
        let captured = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let active_subagent_calls = Arc::new(AtomicUsize::new(0));
        let max_concurrent_subagent_calls = Arc::new(AtomicUsize::new(0));

        #[derive(Clone)]
        struct MockState {
            captured: Arc<Mutex<Vec<serde_json::Value>>>,
            active: Arc<AtomicUsize>,
            peak: Arc<AtomicUsize>,
        }

        fn make_sse(chunks: Vec<serde_json::Value>) -> Response {
            let mut body = String::new();
            for chunk in chunks {
                body.push_str("data: ");
                body.push_str(&chunk.to_string());
                body.push_str("\n\n");
            }
            body.push_str("data: [DONE]\n\n");
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }

        async fn chat_completions(
            State(state): State<MockState>,
            body: axum::body::Bytes,
        ) -> Response {
            let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
            state.captured.lock().unwrap().push(req.clone());

            let has_spawn_tool = req
                .get("tools")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| {
                    arr.iter().any(|t| {
                        t.pointer("/function/name").and_then(|n| n.as_str()) == Some("spawn_agent")
                    })
                });
            let msgs = req
                .get("messages")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let has_tool_result = msgs
                .iter()
                .any(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"));

            if has_spawn_tool {
                if !has_tool_result {
                    // Parent step 1: fan out 3 parallel read-only explore subagents.
                    return make_sse(vec![
                        json!({
                            "model": "deepseek-chat",
                            "choices": [{"index": 0, "delta": {"tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_parent_w1",
                                    "type": "function",
                                    "function": {
                                        "name": "spawn_agent",
                                        "arguments": json!({
                                            "mode": "explore",
                                            "label": "FastWorker",
                                            "task": "worker-fast inspect target.txt"
                                        }).to_string()
                                    }
                                },
                                {
                                    "index": 1,
                                    "id": "call_parent_w2",
                                    "type": "function",
                                    "function": {
                                        "name": "spawn_agent",
                                        "arguments": json!({
                                            "mode": "explore",
                                            "label": "SlowWorkerA",
                                            "task": "worker-slow-a inspect target.txt"
                                        }).to_string()
                                    }
                                },
                                {
                                    "index": 2,
                                    "id": "call_parent_w3",
                                    "type": "function",
                                    "function": {
                                        "name": "spawn_agent",
                                        "arguments": json!({
                                            "mode": "explore",
                                            "label": "SlowWorkerB",
                                            "task": "worker-slow-b inspect target.txt"
                                        }).to_string()
                                    }
                                }
                            ]}}]
                        }),
                        json!({
                            "model": "deepseek-chat",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                        }),
                    ]);
                }
                return make_sse(vec![json!({
                    "model": "deepseek-chat",
                    "choices": [{"index": 0, "delta": {"content": "Parent synthesized all 3 explore workers."}, "finish_reason": "stop"}]
                })]);
            }

            // Subagent call: track real concurrency & let fast worker finish/close while slow ones run.
            let prev = state.active.fetch_add(1, Ordering::SeqCst);
            let now_active = prev + 1;
            let mut cur_peak = state.peak.load(Ordering::SeqCst);
            while now_active > cur_peak {
                match state.peak.compare_exchange(
                    cur_peak,
                    now_active,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break,
                    Err(p) => cur_peak = p,
                }
            }
            let prompt_text = msgs
                .iter()
                .map(|m| m.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            if prompt_text.contains("worker-slow") {
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            state.active.fetch_sub(1, Ordering::SeqCst);

            if !has_tool_result {
                let call_id = if prompt_text.contains("worker-fast") {
                    "call_sub_fast"
                } else if prompt_text.contains("worker-slow-a") {
                    "call_sub_slow_a"
                } else {
                    "call_sub_slow_b"
                };
                make_sse(vec![
                    json!({
                        "model": "deepseek-chat",
                        "choices": [{"index": 0, "delta": {"tool_calls": [{
                            "index": 0,
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"path\":\"target.txt\"}"
                            }
                        }]}}]
                    }),
                    json!({
                        "model": "deepseek-chat",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                    }),
                ])
            } else {
                make_sse(vec![json!({
                    "model": "deepseek-chat",
                    "choices": [{"index": 0, "delta": {"content": "Subagent verified NATIVE_RELAY_OK."}, "finish_reason": "stop"}]
                })])
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_completions))
            .with_state(MockState {
                captured: Arc::clone(&captured),
                active: Arc::clone(&active_subagent_calls),
                peak: Arc::clone(&max_concurrent_subagent_calls),
            });
        let mock_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let prov_dir = tempfile::tempdir().unwrap();
        let prov_empty_dir = prov_dir.path().join("providers");
        let provider_host = super::super::host::Host::provider_with_providers_dir(
            prov_dir.path(),
            Some(&prov_empty_dir),
        )
        .unwrap();
        let prov_client = RpcClient::embedded(
            Arc::clone(&provider_host),
            tokio::runtime::Handle::current(),
        )
        .unwrap();
        prov_client
            .upsert_provider(pb::UpsertProviderRequest {
                provider: Some(pb::ProviderSpec {
                    id: "deepseek".into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    default_model: Some("deepseek-chat".into()),
                    capabilities: Some(pb::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    }),
                    config: Some(pb::provider_spec::Config::OpenaiCompat(
                        pb::OpenAiCompatConfig {
                            base_url,
                            preset: Some("deepseek".into()),
                            auth_mode: pb::AuthMode::ApiKey as i32,
                            context_window: Some(128_000),
                            first_byte_timeout_secs: Some(45),
                            ..Default::default()
                        },
                    )),
                }),
                ensure_default_account: true,
                initial_credentials: Some(pb::AccountCredentials {
                    api_key: Some("sk-e2e-test".into()),
                    ..Default::default()
                }),
                set_active: true,
            })
            .await
            .unwrap();

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_host = workspace_with_provider(
            ws_dir.path(),
            super::super::client::Connection::Local,
            Some(Arc::clone(&provider_host)),
        )
        .await
        .unwrap();

        let project_dir = tempfile::tempdir().unwrap();
        std::fs::write(project_dir.path().join("target.txt"), "NATIVE_RELAY_OK\n").unwrap();

        let ws = ws_host
            .core
            .create_workspace(
                &CallerIdentity::LocalOwner,
                pb::CreateWorkspaceRequest {
                    name: "relay-e2e".into(),
                    root_path: Some(project_dir.path().to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let session = ws_host
            .core
            .create_session(
                &CallerIdentity::LocalOwner,
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("Parallel Native Subagents".into()),
                    profile_id: Some("coding".into()),
                    model: Some(pb::ModelSelection {
                        account_id: "deepseek".into(),
                        model: Some("deepseek-chat".into()),
                        thinking: None,
                    }),
                    isolation: pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                },
            )
            .unwrap();

        let resp = ws_host
            .core
            .orchestrator
            .send_input(
                pb::SendInputRequest {
                    session_id: session.id.clone(),
                    idempotency_key: "e2e-parallel-native".into(),
                    origin: None,
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text(
                            "Run 3 explore workers in parallel on target.txt".into(),
                        )),
                    }],
                    busy_policy: pb::BusyPolicy::Reject as i32,
                    model_override: None,
                },
                "user_input",
            )
            .unwrap();

        let mut sub = ws_host
            .core
            .session_bus
            .subscribe(pb::SubscribeSessionRequest {
                session_id: session.id.clone(),
                start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
                include_ephemeral: false,
                run_id: resp.run_id.clone(),
            })
            .unwrap();

        let completed = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(Ok(ev)) = sub.recv().await {
                if let Some(pb::session_event::Payload::RunChanged(r)) = ev.payload {
                    if r.state == pb::RunState::Completed as i32 {
                        return true;
                    }
                    if r.state == pb::RunState::Failed as i32 {
                        panic!("run failed unexpectedly: {:?}", r.error);
                    }
                }
            }
            false
        })
        .await
        .expect("parallel API spawn_agent run timed out");
        assert!(completed);

        // Verify ALL HTTP requests (parent + 3 subagents, step 1 & step 2 = 8 total).
        let reqs = captured.lock().unwrap().clone();
        assert_eq!(
            reqs.len(),
            8,
            "expected 2 parent + 6 subagent HTTP requests"
        );
        let mut tool_result_requests = 0usize;
        for (idx, req) in reqs.iter().enumerate() {
            let tools = req
                .get("tools")
                .and_then(|v| v.as_array())
                .expect("every API request must carry tools array");
            assert!(!tools.is_empty(), "request #{idx} had empty tools");
            assert_eq!(
                req.get("tool_choice").and_then(|v| v.as_str()),
                Some("auto"),
                "request #{idx} must set tool_choice=auto"
            );
            let msgs = req
                .get("messages")
                .and_then(|v| v.as_array())
                .expect("messages array");
            assert_eq!(
                msgs[0].get("role").and_then(|v| v.as_str()),
                Some("system"),
                "request #{idx} must start with role=system"
            );
            if msgs
                .iter()
                .any(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"))
            {
                tool_result_requests += 1;
            }
        }
        // 1 parent step-2 + 3 subagent step-2 requests must contain structured role=tool results.
        assert_eq!(tool_result_requests, 4);
        assert!(
            max_concurrent_subagent_calls.load(Ordering::SeqCst) >= 2,
            "expected explore subagents to run in parallel over Relay"
        );

        // Verify API subagents NEVER emitted HoldProviderSessions TabPool leases.
        assert!(
            ws_host
                .workspace_state()
                .unwrap()
                .session_leases
                .current_remote_ids()
                .is_empty(),
            "API sessions must never register workspace session leases"
        );
        for ps in provider_host
            .service
            .store
            .list::<Session>("local", "session")
            .unwrap()
        {
            assert!(
                !provider_host.service.tab_pool.is_session_leased(&ps.id),
                "API session {} must not be leased in Provider Host TabPool",
                ps.id
            );
        }

        ws_host.shutdown();
        prov_client.close().await.unwrap();
        provider_host.shutdown();
        mock_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relay_api_multiturn_session_does_not_duplicate_history_or_system_prompt() {
        use crate::core::auth::CallerIdentity;
        use axum::{
            extract::State, http::header, response::IntoResponse, routing::post, Json, Router,
        };
        use std::sync::Mutex;

        let captured: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));

        fn make_sse(chunks: Vec<serde_json::Value>) -> impl IntoResponse {
            let mut body = String::new();
            for chunk in chunks {
                body.push_str(&format!("data: {chunk}\n\n"));
            }
            body.push_str("data: [DONE]\n\n");
            ([(header::CONTENT_TYPE, "text/event-stream")], body)
        }

        async fn chat_completions(
            State(captured): State<Arc<Mutex<Vec<serde_json::Value>>>>,
            Json(body): Json<serde_json::Value>,
        ) -> impl IntoResponse {
            captured.lock().unwrap().push(body.clone());
            let msgs = body
                .get("messages")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let has_tool_result = msgs
                .iter()
                .any(|m| m.get("role").and_then(|v| v.as_str()) == Some("tool"));
            let last_user_text = msgs
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(|v| v.as_str()) == Some("user"))
                .and_then(|m| m.get("content"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            if last_user_text.contains("turn 2") {
                make_sse(vec![json!({
                    "model": "deepseek-chat",
                    "choices": [{"index": 0, "delta": {"content": "Turn 2 confirms ALPHA_MULTITURN."}, "finish_reason": "stop"}]
                })])
            } else if !has_tool_result {
                make_sse(vec![
                    json!({
                        "model": "deepseek-chat",
                        "choices": [{"index": 0, "delta": {"tool_calls": [{
                            "index": 0,
                            "id": "call_t1_read",
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"path\":\"target.txt\"}"
                            }
                        }]}}]
                    }),
                    json!({
                        "model": "deepseek-chat",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                    }),
                ])
            } else {
                make_sse(vec![json!({
                    "model": "deepseek-chat",
                    "choices": [{"index": 0, "delta": {"content": "Turn 1 found ALPHA_MULTITURN."}, "finish_reason": "stop"}]
                })])
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_completions))
            .with_state(Arc::clone(&captured));
        let mock_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let prov_dir = tempfile::tempdir().unwrap();
        let prov_empty_dir = prov_dir.path().join("providers");
        let provider_host = super::super::host::Host::provider_with_providers_dir(
            prov_dir.path(),
            Some(&prov_empty_dir),
        )
        .unwrap();
        let prov_client = RpcClient::embedded(
            Arc::clone(&provider_host),
            tokio::runtime::Handle::current(),
        )
        .unwrap();
        prov_client
            .upsert_provider(pb::UpsertProviderRequest {
                provider: Some(pb::ProviderSpec {
                    id: "deepseek".into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    default_model: Some("deepseek-chat".into()),
                    capabilities: Some(pb::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    }),
                    config: Some(pb::provider_spec::Config::OpenaiCompat(
                        pb::OpenAiCompatConfig {
                            base_url,
                            preset: Some("deepseek".into()),
                            auth_mode: pb::AuthMode::ApiKey as i32,
                            context_window: Some(128_000),
                            ..Default::default()
                        },
                    )),
                }),
                ensure_default_account: true,
                initial_credentials: Some(pb::AccountCredentials {
                    api_key: Some("sk-multiturn-test".into()),
                    ..Default::default()
                }),
                set_active: true,
            })
            .await
            .unwrap();

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_host = workspace_with_provider(
            ws_dir.path(),
            super::super::client::Connection::Local,
            Some(Arc::clone(&provider_host)),
        )
        .await
        .unwrap();

        let project_dir = tempfile::tempdir().unwrap();
        std::fs::write(project_dir.path().join("target.txt"), "ALPHA_MULTITURN\n").unwrap();

        let ws = ws_host
            .core
            .create_workspace(
                &CallerIdentity::LocalOwner,
                pb::CreateWorkspaceRequest {
                    name: "multiturn-e2e".into(),
                    root_path: Some(project_dir.path().to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let session = ws_host
            .core
            .create_session(
                &CallerIdentity::LocalOwner,
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("API Multi-Turn".into()),
                    profile_id: Some("coding".into()),
                    model: Some(pb::ModelSelection {
                        account_id: "deepseek".into(),
                        model: Some("deepseek-chat".into()),
                        thinking: None,
                    }),
                    isolation: pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                },
            )
            .unwrap();

        async fn run_user_turn(
            ws_host: &Arc<super::super::host::Host>,
            session_id: &str,
            key: &str,
            text: &str,
        ) {
            let resp = ws_host
                .core
                .orchestrator
                .send_input(
                    pb::SendInputRequest {
                        session_id: session_id.to_owned(),
                        idempotency_key: key.to_owned(),
                        origin: None,
                        parts: vec![pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Text(text.to_owned())),
                        }],
                        busy_policy: pb::BusyPolicy::Reject as i32,
                        model_override: None,
                    },
                    "user_input",
                )
                .unwrap();
            let mut sub = ws_host
                .core
                .session_bus
                .subscribe(pb::SubscribeSessionRequest {
                    session_id: session_id.to_owned(),
                    start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
                    include_ephemeral: false,
                    run_id: resp.run_id.clone(),
                })
                .unwrap();
            let ok = tokio::time::timeout(Duration::from_secs(15), async {
                while let Some(Ok(ev)) = sub.recv().await {
                    if let Some(pb::session_event::Payload::RunChanged(r)) = ev.payload {
                        if r.state == pb::RunState::Completed as i32 {
                            return true;
                        }
                        if r.state == pb::RunState::Failed as i32 {
                            panic!("turn '{key}' failed unexpectedly: {:?}", r.error);
                        }
                    }
                }
                false
            })
            .await
            .expect("multi-turn run timed out");
            assert!(ok, "turn '{key}' did not complete");
        }

        // Turn 1: triggers native read_file tool call + final reply.
        run_user_turn(
            &ws_host,
            &session.id,
            "multiturn-1",
            "Inspect target.txt for turn 1",
        )
        .await;

        // API sessions must NOT bind a cross-turn provider_session_id in Core DB.
        assert_eq!(
            ws_host
                .service
                .store
                .get_session_provider_session_id(&session.id)
                .unwrap(),
            None,
            "API sessions must not persist cross-turn provider_session_id"
        );

        // Turn 2: follow-up turn on the same Volvox session.
        run_user_turn(
            &ws_host,
            &session.id,
            "multiturn-2",
            "What token did you find in turn 2?",
        )
        .await;

        let reqs = captured.lock().unwrap().clone();
        assert_eq!(reqs.len(), 3, "expected 2 Turn-1 steps + 1 Turn-2 step");

        let roles_of = |req: &serde_json::Value| -> Vec<String> {
            req["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["role"].as_str().unwrap().to_owned())
                .collect()
        };

        // Turn 1 Step 1: [system, user]
        assert_eq!(roles_of(&reqs[0]), vec!["system", "user"]);
        // Turn 1 Step 2 (intra-run session reuse): [system, user, assistant(tool_calls), tool]
        assert_eq!(
            roles_of(&reqs[1]),
            vec!["system", "user", "assistant", "tool"]
        );
        // Turn 2 Step 1: exactly ONE system prompt + Turn 1 [user, assistant] + Turn 2 [user].
        assert_eq!(
            roles_of(&reqs[2]),
            vec!["system", "user", "assistant", "user"],
            "Turn 2 must not duplicate system prompt or prior turns: {}",
            reqs[2]["messages"]
        );
        let turn2_msgs = reqs[2]["messages"].as_array().unwrap();
        assert!(turn2_msgs[1]["content"]
            .as_str()
            .unwrap()
            .contains("Inspect target.txt for turn 1"));
        assert!(turn2_msgs[2]["content"]
            .as_str()
            .unwrap()
            .contains("Turn 1 found ALPHA_MULTITURN."));
        assert!(turn2_msgs[3]["content"]
            .as_str()
            .unwrap()
            .contains("What token did you find in turn 2?"));

        ws_host.shutdown();
        prov_client.close().await.unwrap();
        provider_host.shutdown();
        mock_task.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn relay_api_session_preserves_resolved_model_when_upstream_echoes_alias() {
        use axum::{
            extract::State, http::header, response::IntoResponse, routing::post, Json, Router,
        };
        use std::sync::Mutex;

        let captured_models: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        async fn chat_completions(
            State(captured_models): State<Arc<Mutex<Vec<String>>>>,
            Json(body): Json<serde_json::Value>,
        ) -> impl IntoResponse {
            let model = body
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            captured_models.lock().unwrap().push(model);
            let chunk = json!({
                "model": "deepseek-flash",
                "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]
            });
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            ([(header::CONTENT_TYPE, "text/event-stream")], sse)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/v1");
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_completions))
            .with_state(Arc::clone(&captured_models));
        let mock_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let prov_dir = tempfile::tempdir().unwrap();
        let prov_empty_dir = prov_dir.path().join("providers");
        let provider_host = super::super::host::Host::provider_with_providers_dir(
            prov_dir.path(),
            Some(&prov_empty_dir),
        )
        .unwrap();
        let prov_client = RpcClient::embedded(
            Arc::clone(&provider_host),
            tokio::runtime::Handle::current(),
        )
        .unwrap();
        prov_client
            .upsert_provider(pb::UpsertProviderRequest {
                provider: Some(pb::ProviderSpec {
                    id: "deepseek".into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    default_model: Some("deepseek-chat".into()),
                    capabilities: Some(pb::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    }),
                    config: Some(pb::provider_spec::Config::OpenaiCompat(
                        pb::OpenAiCompatConfig {
                            base_url,
                            preset: Some("deepseek".into()),
                            auth_mode: pb::AuthMode::ApiKey as i32,
                            context_window: Some(128_000),
                            ..Default::default()
                        },
                    )),
                }),
                ensure_default_account: true,
                initial_credentials: Some(pb::AccountCredentials {
                    api_key: Some("sk-relay-alias-test".into()),
                    ..Default::default()
                }),
                set_active: true,
            })
            .await
            .unwrap();

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_host = workspace_with_provider(
            ws_dir.path(),
            super::super::client::Connection::Local,
            Some(Arc::clone(&provider_host)),
        )
        .await
        .unwrap();

        // Step 1: `request.model = None` over 2-hop Relay resolves to `deepseek-chat`;
        // local workspace session must record `deepseek-chat`, not echoed `deepseek-flash`.
        let mut req1 = TurnRequest::text("step 1");
        req1.account_id = "deepseek".into();
        req1.mode = SessionMode::Temporary;
        req1.retention = SessionRetention::Retain;
        let run1_id = ws_host.service.submit_async(req1).await.unwrap();
        let res1 = ws_host
            .service
            .wait(&run1_id)
            .await
            .unwrap()
            .result
            .unwrap();
        assert_eq!(res1.model.as_deref(), Some("deepseek-flash"));
        let local_sess1: Session = ws_host
            .service
            .store
            .get("local", "session", &res1.session_id)
            .unwrap();
        assert_eq!(local_sess1.model.as_deref(), Some("deepseek-chat"));

        // Step 2: `request.model = Some("volvox-default")` must keep `deepseek-chat`
        // both upstream and on the local session.
        let mut req2 = TurnRequest::text("step 2");
        req2.account_id = "deepseek".into();
        req2.session_id = Some(res1.session_id.clone());
        req2.model = Some(GATEWAY_DEFAULT_MODEL.into());
        req2.mode = SessionMode::Temporary;
        req2.retention = SessionRetention::Retain;
        let run2_id = ws_host.service.submit_async(req2).await.unwrap();
        assert_eq!(
            ws_host.service.wait(&run2_id).await.unwrap().state,
            "completed"
        );
        let local_sess2: Session = ws_host
            .service
            .store
            .get("local", "session", &res1.session_id)
            .unwrap();
        assert_eq!(local_sess2.model.as_deref(), Some("deepseek-chat"));

        // Step 3: explicit override updates both upstream request and local session model.
        let mut req3 = TurnRequest::text("step 3");
        req3.account_id = "deepseek".into();
        req3.session_id = Some(res1.session_id.clone());
        req3.model = Some("deepseek-reasoner".into());
        req3.mode = SessionMode::Temporary;
        req3.retention = SessionRetention::Retain;
        let run3_id = ws_host.service.submit_async(req3).await.unwrap();
        assert_eq!(
            ws_host.service.wait(&run3_id).await.unwrap().state,
            "completed"
        );
        let local_sess3: Session = ws_host
            .service
            .store
            .get("local", "session", &res1.session_id)
            .unwrap();
        assert_eq!(local_sess3.model.as_deref(), Some("deepseek-reasoner"));

        assert_eq!(
            *captured_models.lock().unwrap(),
            vec![
                "deepseek-chat".to_string(),
                "deepseek-chat".to_string(),
                "deepseek-reasoner".to_string(),
            ]
        );

        ws_host.shutdown();
        prov_client.close().await.unwrap();
        provider_host.shutdown();
        mock_task.abort();
    }
}
