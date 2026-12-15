use super::{host::Host, pb};
use crate::{
    domain::*,
    store::cache::{Options, DEFAULT_DAYS, INTERVAL},
};
use std::sync::Arc;

impl Host {
    pub(super) fn start_cache_maintenance(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(self);
        let cancel = self.cache_cancel.clone();
        runtime.spawn(async move {
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(host) = weak.upgrade() else {
                    break;
                };
                let store = host.service.store.clone();
                drop(host);
                if let Err(error) = store.blocking(|store| store.auto_clean_cache()).await {
                    eprintln!("cache maintenance: {error}");
                }
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(INTERVAL) => {},
                }
            }
        });
    }

    pub(super) async fn manage_cache(&self, request: pb::CacheRequest) -> Result<pb::CacheReport> {
        let options = Options {
            days: if request.days == 0 {
                DEFAULT_DAYS
            } else {
                request.days
            },
            prune: request.prune,
            dry_run: request.dry_run,
        };
        options.validate()?;
        let mut local = pb::CacheStoreReport {
            role: self.role_name().into(),
            server_id: self.server_id.clone(),
            ..Default::default()
        };
        match self
            .service
            .store
            .blocking(move |store| store.cache_report(options))
            .await
        {
            Ok(stats) => local.stats = Some(stats_to(stats)),
            Err(error) => local.error = error.to_string(),
        }
        let mut stores = vec![local];
        if let Some(remote) = self.remote() {
            let result = async {
                let info = remote.get_info(pb::Empty {}).await?;
                if info.role != "provider"
                    || self
                        .expected_provider_server_id()
                        .is_some_and(|expected| expected != info.server_id)
                {
                    return Err(ServiceError::invalid(
                        "provider daemon identity changed; reconnect before cache maintenance",
                    ));
                }
                remote.manage_cache(request).await
            }
            .await;
            match result {
                Ok(report) => stores.extend(report.stores),
                Err(error) => stores.push(pb::CacheStoreReport {
                    role: "provider".into(),
                    error: error.to_string(),
                    ..Default::default()
                }),
            }
        }
        Ok(pb::CacheReport { stores })
    }
}

fn stats_to(stats: CacheStats) -> pb::CacheStats {
    pb::CacheStats {
        retention_days: stats.retention_days,
        blob_bytes: stats.blob_bytes,
        temporary_bytes: stats.temporary_bytes,
        reclaimable_bytes: stats.reclaimable_bytes,
        reclaimed_bytes: stats.reclaimed_bytes,
        eligible_artifacts: stats.eligible_artifacts,
        temporary_entries: stats.temporary_entries,
        orphan_blobs: stats.orphan_blobs,
        expired_cache: stats.expired_cache,
        last_cleanup: stats.last_cleanup,
        pruned: stats.pruned,
        busy: stats.busy,
        pruned_events: stats.pruned_events,
        compacted_turns: stats.compacted_turns,
        pruned_thoughts: stats.pruned_thoughts,
        thoughts_retention_days: stats.thoughts_retention_days,
        pruned_worktrees: stats.pruned_worktrees,
        pruned_provider_runs: stats.pruned_provider_runs,
        compacted_provider_runs: stats.compacted_provider_runs,
        pruned_provider_sessions: stats.pruned_provider_sessions,
        compacted_provider_sessions: stats.compacted_provider_sessions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_to_forwards_provider_retention_counters() {
        let stats = CacheStats {
            retention_days: 7,
            pruned_events: 5,
            compacted_turns: 3,
            pruned_provider_runs: 11,
            compacted_provider_runs: 13,
            pruned_provider_sessions: 17,
            compacted_provider_sessions: 19,
            ..Default::default()
        };
        let pb = stats_to(stats);
        assert_eq!(pb.pruned_events, 5);
        assert_eq!(pb.compacted_turns, 3);
        assert_eq!(pb.pruned_provider_runs, 11);
        assert_eq!(pb.compacted_provider_runs, 13);
        assert_eq!(pb.pruned_provider_sessions, 17);
        assert_eq!(pb.compacted_provider_sessions, 19);
    }
}
