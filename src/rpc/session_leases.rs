//! Workspace-side declarative session lease aggregation and remote provider synchronization.
//!
//! Each connected TUI maintains a `HoldSessions` client-stream to the Workspace Host declaring
//! its active Volvox session IDs. `WorkspaceLeaseAggregator` resolves each Volvox session ID
//! through the 3-hop mapping:
//!   1. Core DB `sessions.id` (`volvox_session_id`)
//!   2. Core DB `sessions.provider_session_id` (local `Session.id`)
//!   3. Local `Session.remote_session_id` (remote Provider Host `Session.id`)
//!
//! Whenever the aggregated union of remote provider session IDs changes, `ProviderLeaseSync`
//! pushes the full snapshot over a long-lived `HoldProviderSessions` client-stream to the
//! Provider Host (reconnecting with `250ms -> 5s` exponential backoff on disconnect).

use super::{host::Host, pb};
use crate::{domain::Session, store::Store};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

pub type ClientLeaseId = u64;

const RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const HEALTHY_STREAM_RESET: Duration = Duration::from_secs(5);

struct AggregatorState {
    next_id: ClientLeaseId,
    clients: HashMap<ClientLeaseId, HashSet<String>>,
}

pub struct WorkspaceLeaseAggregator {
    state: Mutex<AggregatorState>,
    tx: watch::Sender<Vec<String>>,
}

impl Default for WorkspaceLeaseAggregator {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceLeaseAggregator {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(Vec::new());
        Self {
            state: Mutex::new(AggregatorState {
                next_id: 1,
                clients: HashMap::new(),
            }),
            tx,
        }
    }

    pub fn register(&self) -> ClientLeaseId {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = st.next_id;
        st.next_id = st.next_id.wrapping_add(1).max(1);
        st.clients.insert(id, HashSet::new());
        id
    }

    pub fn update(
        &self,
        store: &Store,
        client_id: ClientLeaseId,
        volvox_session_ids: impl IntoIterator<Item = String>,
    ) {
        let new_set: HashSet<String> = volvox_session_ids
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.clients.insert(client_id, new_set);
        }
        self.recompute(store);
    }

    pub fn unregister(&self, store: &Store, client_id: ClientLeaseId) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.clients.remove(&client_id);
        }
        self.recompute(store);
    }

    /// Re-resolve all currently leased Volvox session IDs to their remote provider session IDs
    /// and notify `ProviderLeaseSync` if the union changed.
    pub fn recompute(&self, store: &Store) {
        let all_volvox: HashSet<String> = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = HashSet::new();
            for set in st.clients.values() {
                out.extend(set.iter().cloned());
            }
            out
        };

        let mut remote_set = HashSet::new();
        for volvox_sid in all_volvox {
            if let Some(remote_sid) = resolve_remote_provider_session_id(store, &volvox_sid) {
                remote_set.insert(remote_sid);
            }
        }
        let mut sorted: Vec<String> = remote_set.into_iter().collect();
        sorted.sort();

        self.tx.send_if_modified(|current| {
            if *current != sorted {
                *current = sorted;
                true
            } else {
                false
            }
        });
    }

    pub fn subscribe(&self) -> watch::Receiver<Vec<String>> {
        self.tx.subscribe()
    }

    #[cfg(test)]
    pub fn current_remote_ids(&self) -> Vec<String> {
        self.tx.borrow().clone()
    }
}

/// 3-hop ID resolution:
/// 1. Core DB `sessions.id` (`volvox_session_id`)
/// 2. Core DB `sessions.provider_session_id` (local `Session.id`)
/// 3. Local `Session.remote_session_id` (actual Provider Host `Session.id`)
pub(crate) fn resolve_remote_provider_session_id(
    store: &Store,
    volvox_session_id: &str,
) -> Option<String> {
    let local_provider_sid = store
        .get_session_provider_session_id(volvox_session_id)
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())?;
    let local_session = store
        .get::<Session>("local", "session", &local_provider_sid)
        .ok()?;
    let remote_sid = local_session
        .remote_session_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(local_session.id);
    Some(remote_sid)
}

/// Spawns the `ProviderLeaseSync` background task for a Workspace Host.
///
/// Uses `Weak<Host>` + `CancelToken` (`host.cache_cancel`) so it never prevents `Host` from
/// being reclaimed when local workspaces shut down.
pub(super) fn spawn_provider_lease_sync(host: &Arc<Host>) {
    if host.remote.is_none() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(host);
    let cancel = host.cache_cancel.clone();
    runtime.spawn(async move {
        let mut backoff = RECONNECT_INITIAL;
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let Some(host) = weak.upgrade() else {
                break;
            };
            let Some(remote) = host.remote.clone() else {
                break;
            };
            let mut rx = host.session_leases.subscribe();
            // Drop the strong Arc<Host> before awaiting the long-lived RPC stream.
            drop(host);

            let started = Instant::now();
            let (tx, mpsc_rx) = mpsc::channel::<pb::ProviderSessionLease>(16);
            let initial = rx.borrow_and_update().clone();
            if tx
                .send(pb::ProviderSessionLease {
                    provider_session_ids: initial,
                })
                .await
                .is_err()
            {
                break;
            }

            let cancel_fwd = cancel.clone();
            let forwarder = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel_fwd.cancelled() => break,
                        changed = rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            let snapshot = rx.borrow_and_update().clone();
                            if tx
                                .send(pb::ProviderSessionLease {
                                    provider_session_ids: snapshot,
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            });

            let rpc_fut = remote.hold_provider_sessions(ReceiverStream::new(mpsc_rx));
            tokio::select! {
                _ = cancel.cancelled() => {
                    forwarder.abort();
                    break;
                }
                _res = rpc_fut => {
                    forwarder.abort();
                }
            }

            if cancel.is_cancelled() || weak.strong_count() == 0 {
                break;
            }
            if started.elapsed() >= HEALTHY_STREAM_RESET {
                backoff = RECONNECT_INITIAL;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::auth::CallerIdentity,
        domain::{default_provider, ErrorCode, ProviderTransport, SessionMode, SessionState},
        rpc::{client::RpcClient, pb},
        service::{Backend, Emit, Service},
    };
    use futures_util::stream;

    struct NoopBackend;
    impl Backend for NoopBackend {
        fn generate(
            &self,
            _account: &crate::domain::Account,
            _session: &mut Session,
            _request: &crate::domain::TurnRequest,
            _cancel: crate::agent::CancelToken,
            _emit: Emit<'_>,
        ) -> crate::domain::Result<crate::domain::TurnResult> {
            unreachable!()
        }
        fn close(
            &self,
            _account: &crate::domain::Account,
            _session: &Session,
        ) -> crate::domain::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn two_hop_lease_propagation_and_three_stage_id_resolution() {
        let prov_dir = tempfile::tempdir().unwrap();
        let prov_store = Store::open(prov_dir.path()).unwrap();
        let prov_svc = Service::new(prov_store, Arc::new(NoopBackend)).unwrap();
        let provider_host = Host::with_service(prov_svc, None, "provider", None).unwrap();

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_store = Store::open(ws_dir.path()).unwrap();
        let ws_svc = Service::new(ws_store.clone(), Arc::new(NoopBackend)).unwrap();
        let remote = RpcClient::embedded(
            Arc::clone(&provider_host),
            tokio::runtime::Handle::current(),
        )
        .unwrap();
        let ws_host = Host::with_service(ws_svc, Some(remote), "workspace", None).unwrap();

        // Create Workspace + Volvox Session (stage 1) -> local provider_session_id (stage 2)
        // -> local Session.remote_session_id (stage 3).
        let ws = ws_host
            .core
            .create_workspace(
                &CallerIdentity::LocalOwner,
                pb::CreateWorkspaceRequest {
                    name: "test-ws".into(),
                    root_path: Some(ws_dir.path().to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let volvox_sess = ws_host
            .core
            .create_session(
                &CallerIdentity::LocalOwner,
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("chat-1".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let local_ps = Session {
            id: "local-ps-1".into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Chat,
            target_id: None,
            remote_url: None,
            remote_session_id: Some("remote-ps-999".into()),
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: 1,
            reuse_scope: None,
        };
        ws_store
            .put("local", "session", &local_ps.id, &local_ps)
            .unwrap();
        ws_store
            .set_session_provider_session_id(&volvox_sess.id, Some(&local_ps.id))
            .unwrap();

        // Open a HoldSessions client stream to Workspace Host.
        let (tx, rx) = mpsc::channel::<crate::domain::Result<pb::SessionLeaseUpdate>>(8);
        let ws_clone = Arc::clone(&ws_host);
        let hold_task = tokio::spawn(async move {
            ws_clone
                .hold_sessions(ReceiverStream::new(rx))
                .await
                .unwrap()
        });

        tx.send(Ok(pb::SessionLeaseUpdate {
            session_ids: vec![volvox_sess.id.clone()],
        }))
        .await
        .unwrap();

        // Wait for 2-hop propagation to remote Provider Host TabPool.
        let mut propagated = false;
        for _ in 0..40 {
            if provider_host
                .service
                .tab_pool
                .is_session_leased("remote-ps-999")
            {
                propagated = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            propagated,
            "remote provider session ID should be leased in Provider Host TabPool"
        );
        assert_eq!(
            ws_host.session_leases.current_remote_ids(),
            vec!["remote-ps-999".to_string()]
        );

        // Drop TUI stream -> WorkspaceLeaseAggregator removes lease -> Provider Host releases lease.
        drop(tx);
        hold_task.await.unwrap();
        let mut released = false;
        for _ in 0..40 {
            if !provider_host
                .service
                .tab_pool
                .is_session_leased("remote-ps-999")
            {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            released,
            "remote provider session ID should be unleased after TUI stream drops"
        );
        ws_host.shutdown();
        provider_host.shutdown();
    }

    #[tokio::test]
    async fn authorization_rejects_non_admin_provider_leases_and_cross_workspace_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let svc = Service::new(store, Arc::new(NoopBackend)).unwrap();
        let host = Host::with_service(svc, None, "workspace", None).unwrap();

        let ws_a = host
            .core
            .create_workspace(
                &CallerIdentity::LocalOwner,
                pb::CreateWorkspaceRequest {
                    name: "ws-a".into(),
                    root_path: Some(dir.path().to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let sess_a = host
            .core
            .create_session(
                &CallerIdentity::LocalOwner,
                pb::CreateSessionRequest {
                    workspace_id: ws_a.id.clone(),
                    title: Some("a".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let non_admin = CallerIdentity::Principal(pb::Principal {
            id: "user-b".into(),
            label: "user-b".into(),
            scopes: Some(pb::PrincipalScopes {
                workspace_ids: vec!["ws-other".into()],
                allow_admin: false,
                ..Default::default()
            }),
            ..Default::default()
        });

        // 1. Non-admin rejected on HoldProviderSessions.
        let err = host
            .hold_provider_sessions_as(
                &non_admin,
                stream::iter(vec![Ok(pb::ProviderSessionLease {
                    provider_session_ids: vec!["ps-1".into()],
                })]),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::PermissionDenied);

        // 2. Non-admin without access to ws-a rejected on HoldSessions.
        let err = host
            .hold_sessions_as(
                &non_admin,
                stream::iter(vec![Ok(pb::SessionLeaseUpdate {
                    session_ids: vec![sess_a.id.clone()],
                })]),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::PermissionDenied);

        host.shutdown();
    }

    #[tokio::test]
    async fn provider_lease_sync_reconnects_and_resends_snapshot_after_network_cut() {
        let prov_dir = tempfile::tempdir().unwrap();
        let prov_store = Store::open(prov_dir.path()).unwrap();
        let prov_svc = Service::new(prov_store, Arc::new(NoopBackend)).unwrap();
        let provider_host = Host::with_service(prov_svc, None, "provider", None).unwrap();

        let token = "test-lease-reconnect-token-32chars!!";
        let options = crate::rpc::server_cmd::Options {
            root: prov_dir.path().into(),
            listen: "127.0.0.1:0".into(),
            self_signed: true,
            ..Default::default()
        };
        let identity = options.identity().unwrap();
        let pin = crate::rpc::server_cmd::certificate_fingerprint(
            &std::fs::read(prov_dir.path().join("tls/ca-certificate.pem")).unwrap(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let real_addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        let srv_host = Arc::clone(&provider_host);
        let srv_token = token.to_owned();
        let server_task = tokio::spawn(async move {
            let _ = crate::rpc::server::serve(srv_host, Some(srv_token), incoming, identity).await;
        });

        // TCP proxy that cuts the first connection on demand, then forwards subsequent ones.
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let cut_first = Arc::new(tokio::sync::Notify::new());
        let cut_srv = Arc::clone(&cut_first);
        let conn_num = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conn_srv = Arc::clone(&conn_num);
        let proxy_task = tokio::spawn(async move {
            loop {
                let Ok((mut client_stream, _)) = proxy_listener.accept().await else {
                    break;
                };
                let n = conn_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let cut = Arc::clone(&cut_srv);
                tokio::spawn(async move {
                    let Ok(mut server_stream) = tokio::net::TcpStream::connect(real_addr).await
                    else {
                        return;
                    };
                    if n == 0 {
                        tokio::select! {
                            _ = tokio::io::copy_bidirectional(&mut client_stream, &mut server_stream) => {}
                            _ = cut.notified() => {
                                drop(client_stream);
                                drop(server_stream);
                            }
                        }
                    } else {
                        let _ =
                            tokio::io::copy_bidirectional(&mut client_stream, &mut server_stream)
                                .await;
                    }
                });
            }
        });

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_store = Store::open(ws_dir.path()).unwrap();
        let ws_svc = Service::new(ws_store.clone(), Arc::new(NoopBackend)).unwrap();
        let remote = RpcClient::connect(&crate::rpc::client::Connection::Grpc {
            endpoint: format!("https://127.0.0.1:{}", proxy_addr.port()),
            token: token.into(),
            ca_file: None,
            server_name: None,
            tls_pin: Some(pin),
        })
        .await
        .unwrap();
        let ws_host = Host::with_service(ws_svc, Some(remote), "workspace", None).unwrap();

        let ws = ws_host
            .core
            .create_workspace(
                &CallerIdentity::LocalOwner,
                pb::CreateWorkspaceRequest {
                    name: "reconnect-ws".into(),
                    root_path: Some(ws_dir.path().to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        let volvox_sess = ws_host
            .core
            .create_session(
                &CallerIdentity::LocalOwner,
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("chat-reconnect".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let local_ps = Session {
            id: "local-ps-rc".into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Chat,
            target_id: None,
            remote_url: None,
            remote_session_id: Some("remote-ps-rc".into()),
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: 1,
            reuse_scope: None,
        };
        ws_store
            .put("local", "session", &local_ps.id, &local_ps)
            .unwrap();
        ws_store
            .set_session_provider_session_id(&volvox_sess.id, Some(&local_ps.id))
            .unwrap();

        let (tx, rx) = mpsc::channel::<crate::domain::Result<pb::SessionLeaseUpdate>>(8);
        let ws_clone = Arc::clone(&ws_host);
        let hold_task = tokio::spawn(async move {
            let _ = ws_clone.hold_sessions(ReceiverStream::new(rx)).await;
        });
        tx.send(Ok(pb::SessionLeaseUpdate {
            session_ids: vec![volvox_sess.id.clone()],
        }))
        .await
        .unwrap();

        // Wait for initial lease propagation.
        let mut leased = false;
        for _ in 0..80 {
            if provider_host
                .service
                .tab_pool
                .is_session_leased("remote-ps-rc")
            {
                leased = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(leased, "initial lease should propagate to provider host");

        // Sever TCP connection #0 -> ProviderLeaseSync must reconnect on connection #1 and resend snapshot.
        cut_first.notify_one();
        let mut reconnected = false;
        for _ in 0..160 {
            if conn_num.load(std::sync::atomic::Ordering::SeqCst) >= 2
                && provider_host
                    .service
                    .tab_pool
                    .is_session_leased("remote-ps-rc")
            {
                reconnected = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            reconnected,
            "ProviderLeaseSync must reconnect and re-establish lease after network disconnect"
        );

        drop(tx);
        let _ = hold_task.await;
        ws_host.shutdown();
        provider_host.shutdown();
        proxy_task.abort();
        let _ = server_task.await;
    }
}
