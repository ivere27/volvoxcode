use crate::{
    domain::now_ms,
    rpc::pb,
    store::cache::{Options, BLOB_LIMIT},
};

fn size(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
}

pub(super) fn report(report: &pb::CacheReport, options: Options) -> String {
    let action = if options.dry_run {
        "preview"
    } else if options.prune {
        "cleanup"
    } else {
        "storage"
    };
    let mut lines = vec![format!(
        "Cache {action} · {} day retention · temporary files: 24 hours",
        options.days
    )];
    for store in &report.stores {
        if !store.error.is_empty() {
            lines.push(format!(
                "{}: unavailable / incomplete — {}",
                store.role, store.error
            ));
            continue;
        }
        let Some(stats) = &store.stats else {
            lines.push(format!("{}: no storage report", store.role));
            continue;
        };
        lines.push(format!(
            "{}: blobs {} / {}, temporary {}",
            store.role,
            size(stats.blob_bytes),
            size(BLOB_LIMIT),
            size(stats.temporary_bytes)
        ));
        lines.push(if stats.pruned {
            format!("  Reclaimed {} · {} artifacts, {} temporary directories, {} orphan files, {} expired cache entries",
                size(stats.reclaimed_bytes), stats.eligible_artifacts, stats.temporary_entries, stats.orphan_blobs, stats.expired_cache)
        } else {
            format!("  Reclaimable {} · {} artifacts, {} temporary directories, {} orphan files, {} expired cache entries",
                size(stats.reclaimable_bytes), stats.eligible_artifacts, stats.temporary_entries, stats.orphan_blobs, stats.expired_cache)
        });
        if stats.pruned_events > 0
            || stats.compacted_turns > 0
            || stats.pruned_provider_runs > 0
            || stats.compacted_provider_runs > 0
            || stats.pruned_provider_sessions > 0
            || stats.compacted_provider_sessions > 0
        {
            let verb = if stats.pruned { "Pruned" } else { "Eligible" };
            let mut parts = Vec::new();
            if stats.pruned_events > 0 || stats.compacted_turns > 0 {
                parts.push(format!("{} old events", stats.pruned_events));
                parts.push(format!("{} aged turn tool payloads", stats.compacted_turns));
            }
            if stats.pruned_provider_runs > 0 {
                parts.push(format!("{} old provider runs", stats.pruned_provider_runs));
            }
            if stats.compacted_provider_runs > 0 {
                parts.push(format!(
                    "{} provider run payloads",
                    stats.compacted_provider_runs
                ));
            }
            if stats.pruned_provider_sessions > 0 {
                parts.push(format!(
                    "{} old provider sessions",
                    stats.pruned_provider_sessions
                ));
            }
            if stats.compacted_provider_sessions > 0 {
                parts.push(format!(
                    "{} provider session histories",
                    stats.compacted_provider_sessions
                ));
            }
            lines.push(format!("  {verb} SQLite retention: {}", parts.join(", ")));
        }
        lines.push(format!(
            "  Last cleanup: {}",
            if stats.last_cleanup == 0 {
                "never".into()
            } else {
                format!(
                    "{} minutes ago",
                    now_ms().saturating_sub(stats.last_cleanup).max(0) / 60_000
                )
            }
        ));
        if stats.busy {
            lines.push(
                "  Active work: attachment deletion deferred; temporary files in use are retained."
                    .into(),
            );
        }
        if stats.blob_bytes >= BLOB_LIMIT * 8 / 10 {
            lines.push("  Storage is near its limit. Referenced files are retained; review saved attachments or free disk space.".into());
        }
    }
    lines.push("Automatic checks: startup and every 6 hours, with 7-day retention. Saved conversations and referenced attachments are retained.".into());
    if options.dry_run {
        lines.push("Preview only; no files deleted by this request.".into());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_includes_provider_retention_metrics() {
        let pb_report = pb::CacheReport {
            stores: vec![pb::CacheStoreReport {
                role: "provider".into(),
                stats: Some(pb::CacheStats {
                    pruned: true,
                    pruned_provider_runs: 2,
                    compacted_provider_runs: 3,
                    pruned_provider_sessions: 4,
                    compacted_provider_sessions: 5,
                    ..Default::default()
                }),
                ..Default::default()
            }],
        };
        let text = report(
            &pb_report,
            Options {
                prune: true,
                dry_run: false,
                ..Default::default()
            },
        );
        assert!(text.contains(
            "Pruned SQLite retention: 2 old provider runs, 3 provider run payloads, 4 old provider sessions, 5 provider session histories"
        ));
    }
}
