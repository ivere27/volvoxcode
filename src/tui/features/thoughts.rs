//! Chain-of-thought thoughts explorer (`/thoughts`, alias `/cot`), stats, and pruning.
use super::CommandSpec;
use crate::{
    domain::{
        ListThoughtsFilter, PruneThoughtsResultRecord, ThoughtStatsRecord, ThoughtSummaryRecord,
        ThoughtsDisplayMode,
    },
    rpc::{client::RpcRequest, pb},
    tui::{
        reducer::{EffectSink, State},
        thoughts_view::{self, ThoughtsViewMode, ThoughtsViewState},
        ui::overlay::Overlay,
        worker::{Command, RpcTag},
    },
};

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/thoughts",
    aliases: &["/cot"],
    summary: "Browse, search, analyze, and configure CoT thoughts (all|search|stats|retention|display|prune)",
    subcommands: &[
        "all",
        "search",
        "stats",
        "display",
        "retention",
        "preview",
        "prune",
        "config",
    ],
    run: run_thoughts,
};

fn run_thoughts(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    state.handle_thoughts_command(arg, sink);
    false
}

impl State {
    pub(in crate::tui) fn handle_thoughts_command(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        let trimmed = arg.trim();
        let mut parts = trimmed.split_whitespace();
        let sub = parts.next().unwrap_or("");
        let rest = trimmed.strip_prefix(sub).map(str::trim).unwrap_or("");

        match sub {
            "" => {
                let mut filter = ListThoughtsFilter {
                    limit: 50,
                    ..Default::default()
                };
                let scope_label = if let Some(conv) = self.session.conversation_id.clone() {
                    filter.conversation_id = Some(conv);
                    "current conversation".to_owned()
                } else if let Some(ws_id) = self.session.active_workspace_id.clone() {
                    filter.workspace = Some(ws_id);
                    "workspace".to_owned()
                } else {
                    filter.workspace = Some(
                        self.session
                            .options
                            .workspace
                            .to_string_lossy()
                            .into_owned(),
                    );
                    "workspace".to_owned()
                };
                self.overlay = Some(Overlay::Thoughts(Box::new(ThoughtsViewState::new_browser(
                    scope_label,
                    filter.clone(),
                    self.thoughts_config.retention_days,
                ))));
                self.clear_selection();
                self.send(sink, Command::ListThoughts(filter));
            }
            "all" => {
                let filter = ListThoughtsFilter {
                    limit: 50,
                    ..Default::default()
                };
                self.overlay = Some(Overlay::Thoughts(Box::new(ThoughtsViewState::new_browser(
                    "all workspaces".to_owned(),
                    filter.clone(),
                    self.thoughts_config.retention_days,
                ))));
                self.clear_selection();
                self.send(sink, Command::ListThoughts(filter));
            }
            "search" => {
                if rest.is_empty() {
                    self.log_error("Usage: /thoughts search <query>");
                    return;
                }
                let filter = ListThoughtsFilter {
                    query: Some(rest.to_owned()),
                    limit: 50,
                    ..Default::default()
                };
                self.overlay = Some(Overlay::Thoughts(Box::new(ThoughtsViewState::new_browser(
                    format!("search: {rest}"),
                    filter.clone(),
                    self.thoughts_config.retention_days,
                ))));
                self.clear_selection();
                self.send(sink, Command::ListThoughts(filter));
            }
            "stats" => {
                let days = match rest {
                    "" | "30d" => Some(30),
                    "7d" => Some(7),
                    "all" | "0" => None,
                    other => {
                        let clean = other.trim_end_matches('d');
                        match clean.parse::<u32>() {
                            Ok(0) => None,
                            Ok(n) => Some(n),
                            Err(_) => {
                                self.log_error("Usage: /thoughts stats [7d|30d|all|<days>]");
                                return;
                            }
                        }
                    }
                };
                let scope_label = match days {
                    Some(d) => format!("last {d}d"),
                    None => "all time".to_owned(),
                };
                let filter = ListThoughtsFilter {
                    days,
                    limit: 50,
                    ..Default::default()
                };
                self.overlay = Some(Overlay::Thoughts(Box::new(ThoughtsViewState::new_stats(
                    scope_label,
                    filter,
                    self.thoughts_config.retention_days,
                ))));
                self.clear_selection();
                self.send(
                    sink,
                    Command::rpc(
                        RpcTag::ThoughtStats,
                        RpcRequest::GetThoughtStats(pb::ThoughtStatsRequest {
                            workspace_id: None,
                            days,
                        }),
                    ),
                );
            }
            "retention" => {
                if rest.is_empty() {
                    let cur = if self.thoughts_config.retention_days == 0 {
                        "unlimited".into()
                    } else {
                        format!("{} days", self.thoughts_config.retention_days)
                    };
                    self.log(&format!(
                        "Raw CoT retention: {cur}. Usage: /thoughts retention <1..=3650|unlimited>"
                    ));
                    return;
                }
                let days = if rest.eq_ignore_ascii_case("unlimited") || rest == "0" {
                    0
                } else {
                    match rest.trim_end_matches('d').parse::<u32>() {
                        Ok(n) if (1..=3650).contains(&n) => n,
                        _ => {
                            self.log_error(
                                "Usage: /thoughts retention <1..=3650|unlimited> (stats are always kept)",
                            );
                            return;
                        }
                    }
                };
                self.thoughts_config.retention_days = days;
                if let Some(prefs) = self.session.preferences.as_ref() {
                    let _ = prefs.set_thoughts_config(&self.thoughts_config);
                }
                let label = if days == 0 {
                    "unlimited (auto-prune disabled)".into()
                } else {
                    format!("{days} day(s)")
                };
                self.log(&format!(
                    "Raw CoT retention set to {label}. Quantitative stats remain permanently."
                ));
            }
            "display" => {
                if rest.is_empty() {
                    self.log(&format!(
                        "Thoughts display mode: {}. Usage: /thoughts display minimal|preview|expanded|off",
                        self.thoughts_config.display.as_str()
                    ));
                    return;
                }
                let Some(mode) = ThoughtsDisplayMode::parse(rest) else {
                    self.log_error("Usage: /thoughts display minimal|preview|expanded|off");
                    return;
                };
                self.thoughts_config.display = mode;
                if let Some(prefs) = self.session.preferences.as_ref() {
                    let _ = prefs.set_thoughts_config(&self.thoughts_config);
                }
                self.tool_blocks.bump_layout_rev();
                self.log(&format!("Thoughts display mode set to {}.", mode.as_str()));
            }
            "preview" => {
                let Ok(n) = rest.parse::<u8>() else {
                    self.log_error("Usage: /thoughts preview <2..=12>");
                    return;
                };
                if !(2..=12).contains(&n) {
                    self.log_error("Usage: /thoughts preview <2..=12>");
                    return;
                }
                self.thoughts_config.live_preview_lines = n;
                if let Some(prefs) = self.session.preferences.as_ref() {
                    let _ = prefs.set_thoughts_config(&self.thoughts_config);
                }
                self.tool_blocks.bump_layout_rev();
                self.log(&format!("Thoughts live preview lines set to {n}."));
            }
            "prune" => {
                let mut days: Option<u32> = None;
                let mut dry_run = false;
                for tok in rest.split_whitespace() {
                    if tok == "--dry-run" {
                        dry_run = true;
                    } else if let Ok(n) = tok.trim_end_matches('d').parse::<u32>() {
                        if n == 0 {
                            self.log_error("Usage: /thoughts prune [DAYS>=1] [--dry-run]");
                            return;
                        }
                        days = Some(n);
                    } else {
                        self.log_error("Usage: /thoughts prune [DAYS] [--dry-run]");
                        return;
                    }
                }
                self.log(if dry_run {
                    "Checking eligible raw CoT blocks…"
                } else {
                    "Pruning expired raw CoT blocks (stats preserved)…"
                });
                self.send(
                    sink,
                    Command::rpc(
                        RpcTag::ThoughtsPruned,
                        RpcRequest::PruneThoughts(pb::PruneThoughtsRequest { days, dry_run }),
                    ),
                );
            }
            "config" => {
                let ret = if self.thoughts_config.retention_days == 0 {
                    "unlimited".into()
                } else {
                    format!("{}d", self.thoughts_config.retention_days)
                };
                self.log(&format!(
                    "Thoughts config: display={} · preview_lines={} · retention={} · /temp=stats-only",
                    self.thoughts_config.display.as_str(),
                    self.thoughts_config.live_preview_lines,
                    ret
                ));
            }
            _ => {
                self.log_error(
                    "Usage: /thoughts [all | search <q> | stats [7d|30d|all] | retention <N|unlimited> | display <minimal|preview|expanded|off> | preview <2..=12> | prune [DAYS] [--dry-run] | config]",
                );
            }
        }
    }

    pub(in crate::tui) fn handle_thoughts_list(
        &mut self,
        items: Vec<ThoughtSummaryRecord>,
        total: u64,
    ) {
        self.finish_loading_if_idle();
        if let Some(view) = self.thoughts_view_mut() {
            view.items = items;
            view.total = total;
            view.selected = 0;
            view.detail = None;
            view.detail_scroll = 0;
            view.narrow_show_detail = false;
        }
    }

    pub(in crate::tui) fn handle_thought_stats(&mut self, stats: ThoughtStatsRecord) {
        self.finish_loading_if_idle();
        if let Some(view) = self.thoughts_view_mut() {
            view.stats = Some(stats);
            view.stats_scroll = 0;
            view.stats_selected_outlier = 0;
            view.mode = ThoughtsViewMode::Stats;
        } else {
            for line in thoughts_view::format_stats_plain(&stats) {
                self.log(&line);
            }
        }
    }

    pub(in crate::tui) fn handle_thoughts_pruned(&mut self, res: PruneThoughtsResultRecord) {
        self.finish_loading_if_idle();
        let verb = if res.dry_run { "Would prune" } else { "Pruned" };
        let count = if res.dry_run {
            res.eligible_steps
        } else {
            res.pruned_steps
        };
        let ret = if res.effective_days == 0 {
            "unlimited".into()
        } else {
            format!("{}d", res.effective_days)
        };
        self.log(&format!(
            "{verb} {count} raw CoT step(s) (retention {ret}, reclaimed {} KB; stats preserved).",
            res.reclaimed_bytes / 1024
        ));
    }
}
