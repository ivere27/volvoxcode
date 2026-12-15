//! Unit tests for `/subagent` (`/sa`) config overlay, 2-step routing drill-down, limit editors,
//! and slash commands (`status`, `route`, `limit`, `fallback`, `reset`).
use super::*;
use crate::{
    cli::PromptOptions,
    rpc::{
        client::{RpcRequest, RpcResponse},
        pb,
    },
    store::{SubagentConfig, SubagentModeConfig},
    tools::SubagentMode,
    tui::{
        features::subagent::{LimitsTarget, SubagentStep},
        worker::{Command, RpcTag, Update},
    },
};
use crossterm::event::{self, KeyCode, KeyModifiers};
use std::sync::mpsc;

fn state_with_accounts() -> (State, tempfile::TempDir) {
    let mut state = State::new(PromptOptions::default());
    let dir = tempfile::tempdir().unwrap();
    let prefs = Preferences::open(dir.path()).unwrap();
    prefs
        .set_model_selection("gemini-work", Some("gemini-2.5-flash"), Some("low"))
        .unwrap();
    state.session.preferences = Some(prefs);
    state.daemon.status = Some(pb::HostStatus {
        providers: vec![
            pb::ProviderInfo {
                id: "gemini-api".into(),
                transport: pb::ProviderTransport::Api as i32,
                ..Default::default()
            },
            pb::ProviderInfo {
                id: "claude-api".into(),
                transport: pb::ProviderTransport::Api as i32,
                ..Default::default()
            },
        ],
        accounts: vec![
            pb::AccountStatus {
                id: "gemini-work".into(),
                provider: "gemini-api".into(),
                state: "ready".into(),
                credentials_configured: true,
                ..Default::default()
            },
            pb::AccountStatus {
                id: "claude-api".into(),
                provider: "claude-api".into(),
                state: "ready".into(),
                credentials_configured: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    (state, dir)
}

fn take_rpc(rx: &mpsc::Receiver<Command>) -> (RpcTag, RpcRequest) {
    match rx.try_recv().expect("expected RPC command") {
        Command::Rpc { tag, req, .. } => (tag, *req),
        _ => panic!("expected Command::Rpc"),
    }
}

#[test]
fn subagent_overlay_cycles_accounts_drills_down_edits_limits_resets_and_toggles_fallback() {
    let (mut state, _dir) = state_with_accounts();
    let (mut tx, rx) = mpsc::sync_channel(16);

    // 1. `/subagent` emits GetSubagentConfig and opens 4-row matrix on response.
    state.composer.editor.set("/subagent".into());
    state.submit(&mut tx);
    let (tag, req) = take_rpc(&rx);
    assert_eq!(tag, RpcTag::SubagentConfigOpen);
    assert!(matches!(req, RpcRequest::GetSubagentConfig(_)));
    state.update(
        Update::Rpc {
            tag: RpcTag::SubagentConfigOpen,
            result: Ok(Box::new(RpcResponse::GetSubagentConfig(
                SubagentConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    assert!(state.subagent_config_overlay().is_some());

    // 2. Right arrow cycles explore from inherit -> gemini-work and emits SetSubagentConfig;
    // master row renders saved model hint, limits, and fits width.
    overlay_key(&mut state, KeyCode::Right, &mut tx);
    let modal = state.subagent_config_overlay().unwrap();
    assert_eq!(
        modal.config.mode_config(SubagentMode::Explore),
        Some(&SubagentModeConfig {
            account_id: Some("gemini-work".into()),
            ..Default::default()
        })
    );
    let row = modal.master_row_label_for_width(SubagentMode::Explore, 100);
    assert!(row.contains("gemini-work"), "row: {row}");
    assert!(row.contains("steps:24"), "row: {row}");
    assert!(row.contains("idle:10m"), "row: {row}");
    assert!(row.contains("[parallel · read/web]"), "row: {row}");
    let (tag, req) = take_rpc(&rx);
    let first_save_tag = tag.clone();
    assert!(matches!(tag, RpcTag::SubagentConfigSave { .. }));
    match req {
        RpcRequest::SetSubagentConfig(proto) => {
            assert_eq!(
                proto
                    .modes
                    .get("explore")
                    .and_then(|e| e.account_id.as_deref()),
                Some("gemini-work")
            );
            assert_eq!(
                proto.modes.get("explore").and_then(|e| e.model.as_deref()),
                None
            );
        }
        other => panic!("expected SetSubagentConfig, got {other:?}"),
    }

    // 3. `l` opens EditLimits for selected mode (explore); Right arrow sets max_steps=10;
    // Esc returns to Master; subsequent route change MUST preserve max_steps!
    overlay_key(&mut state, KeyCode::Char('l'), &mut tx);
    assert!(matches!(
        state.subagent_config_overlay().unwrap().step,
        SubagentStep::EditLimits {
            target: LimitsTarget::Mode(SubagentMode::Explore),
            selected: 0,
            editing: None
        }
    ));
    overlay_key(&mut state, KeyCode::Right, &mut tx);
    assert_eq!(
        state
            .subagent_config_overlay()
            .unwrap()
            .config
            .mode_config(SubagentMode::Explore)
            .and_then(|c| c.max_steps),
        Some(10)
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentConfig(proto) => {
            assert_eq!(
                proto.modes.get("explore").and_then(|e| e.max_steps),
                Some(10)
            );
        }
        other => panic!("expected SetSubagentConfig(max_steps=10), got {other:?}"),
    }
    overlay_key(&mut state, KeyCode::Esc, &mut tx);
    assert!(matches!(
        state.subagent_config_overlay().unwrap().step,
        SubagentStep::Master
    ));

    // Cycling account on explore preserves max_steps=10!
    overlay_key(&mut state, KeyCode::Right, &mut tx);
    let exp_cfg = state
        .subagent_config_overlay()
        .unwrap()
        .config
        .mode_config(SubagentMode::Explore)
        .unwrap();
    assert_eq!(exp_cfg.account_id.as_deref(), Some("claude-api"));
    assert_eq!(exp_cfg.max_steps, Some(10));
    let _ = take_rpc(&rx);

    // 4. `g` opens EditLimits for global Defaults; Right arrow cycles idle_timeout_secs -> 300s (5m).
    overlay_key(&mut state, KeyCode::Char('g'), &mut tx);
    assert!(matches!(
        state.subagent_config_overlay().unwrap().step,
        SubagentStep::EditLimits {
            target: LimitsTarget::Defaults,
            selected: 0,
            editing: None
        }
    ));
    overlay_key(&mut state, KeyCode::Right, &mut tx);
    assert_eq!(
        state
            .subagent_config_overlay()
            .unwrap()
            .config
            .defaults
            .idle_timeout_secs,
        Some(300)
    );
    let _ = take_rpc(&rx);
    overlay_key(&mut state, KeyCode::Esc, &mut tx);

    // 5. `f` toggles fallback_to_parent off and emits SetSubagentConfig.
    // A stale response from step 2 must NOT overwrite the newer optimistic state.
    overlay_key(&mut state, KeyCode::Char('f'), &mut tx);
    assert!(
        !state
            .subagent_config_overlay()
            .unwrap()
            .config
            .fallback_to_parent
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentConfig(proto) => assert!(!proto.fallback_to_parent),
        other => panic!("expected SetSubagentConfig(fallback=false), got {other:?}"),
    }
    let stale_cfg = SubagentConfig::default();
    state.update(
        Update::Rpc {
            tag: first_save_tag,
            result: Ok(Box::new(RpcResponse::SetSubagentConfig(
                stale_cfg.to_proto(),
            ))),
        },
        &mut tx,
    );
    assert!(
        !state
            .subagent_config_overlay()
            .unwrap()
            .config
            .fallback_to_parent,
        "stale SetSubagentConfig response must not clobber newer optimistic state"
    );

    // 6. Move down twice (explore -> review -> verify), press Enter -> PickAccount -> select claude-api -> PickModel.
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    assert_eq!(
        state.subagent_config_overlay().unwrap().selected_mode(),
        SubagentMode::Review
    );
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert!(matches!(
        state.subagent_config_overlay().unwrap().step,
        SubagentStep::PickAccount {
            mode: SubagentMode::Verify,
            selected: 0
        }
    ));
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    let (catalog_tag, req) = take_rpc(&rx);
    assert!(matches!(
        &catalog_tag,
        RpcTag::SubagentModelCatalog {
            mode: SubagentMode::Verify,
            account_id,
            ..
        } if account_id == "claude-api"
    ));
    match req {
        RpcRequest::GetCatalog(r) => assert_eq!(r.account_id, "claude-api"),
        other => panic!("expected GetCatalog, got {other:?}"),
    }

    let mut model_thinking = std::collections::HashMap::new();
    model_thinking.insert(
        "claude-sonnet-4-5".into(),
        pb::ThinkingOptions {
            options: vec![
                pb::ThinkingOption {
                    level: "low".into(),
                    label: "Low".into(),
                    selected: false,
                    ..Default::default()
                },
                pb::ThinkingOption {
                    level: "high".into(),
                    label: "High".into(),
                    selected: false,
                    ..Default::default()
                },
            ],
        },
    );
    state.update(
        Update::Rpc {
            tag: catalog_tag,
            result: Ok(Box::new(RpcResponse::GetCatalog(pb::ModelCatalog {
                models: vec![pb::ModelOption {
                    mode_id: "claude-sonnet-4-5".into(),
                    label: "Claude Sonnet 4.5".into(),
                    ..Default::default()
                }],
                thinking: vec![pb::ThinkingOption {
                    level: "low".into(),
                    label: "Low".into(),
                    selected: true,
                    ..Default::default()
                }],
                model_thinking,
                ..Default::default()
            }))),
        },
        &mut tx,
    );
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Right, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    let modal = state.subagent_config_overlay().unwrap();
    assert!(matches!(modal.step, SubagentStep::Master));
    assert_eq!(
        modal.config.mode_config(SubagentMode::Verify),
        Some(&SubagentModeConfig {
            account_id: Some("claude-api".into()),
            model: Some("claude-sonnet-4-5".into()),
            thinking: Some("high".into()),
            ..Default::default()
        })
    );
    let _ = take_rpc(&rx);

    // 7. `d` resets current mode (`verify`); `R` resets all; daemon error rolls back.
    overlay_key(&mut state, KeyCode::Char('d'), &mut tx);
    assert!(state
        .subagent_config_overlay()
        .unwrap()
        .config
        .mode_config(SubagentMode::Verify)
        .is_none());
    let _ = take_rpc(&rx);

    assert!(state.handle_overlay_key(
        event::KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT),
        &mut tx,
    ));
    assert_eq!(
        state.subagent_config_overlay().unwrap().config,
        SubagentConfig::default()
    );
    let (rollback_tag, _) = take_rpc(&rx);
    state.update(
        Update::Rpc {
            tag: rollback_tag,
            result: Err("admin required".into()),
        },
        &mut tx,
    );
    assert!(
        state
            .subagent_config_overlay()
            .unwrap()
            .config
            .mode_config(SubagentMode::Explore)
            .is_some(),
        "rejected SetSubagentConfig must roll back overlay config"
    );

    // 8. Esc closes overlay.
    overlay_key(&mut state, KeyCode::Esc, &mut tx);
    assert!(state.subagent_config_overlay().is_none());
}

#[test]
fn subagent_slash_subcommands_route_limit_fallback_and_reset() {
    let (mut state, _dir) = state_with_accounts();
    let (mut tx, rx) = mpsc::sync_channel(16);

    // 1. `/sa route explore gemini-work gemini-2.5-flash low`
    state
        .composer
        .editor
        .set("/sa route explore gemini-work gemini-2.5-flash low".into());
    state.submit(&mut tx);
    let (tag, req) = take_rpc(&rx);
    assert!(matches!(req, RpcRequest::GetSubagentConfig(_)));
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentConfig(
                SubagentConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    let (tag, req) = take_rpc(&rx);
    match (tag, req) {
        (RpcTag::SubagentConfigSave { announce, .. }, RpcRequest::SetSubagentConfig(proto)) => {
            assert_eq!(
                proto.modes.get("explore"),
                Some(&pb::SubagentModeConfig {
                    account_id: Some("gemini-work".into()),
                    model: Some("gemini-2.5-flash".into()),
                    thinking: Some("low".into()),
                    ..Default::default()
                })
            );
            assert!(announce.unwrap().contains("explore"));
        }
        other => panic!("expected SetSubagentConfig, got {other:?}"),
    }

    // 2. `/subagent limit explore steps=30 idle=15m`
    state
        .composer
        .editor
        .set("/subagent limit explore steps=30 idle=15m".into());
    state.submit(&mut tx);
    let (tag, _) = take_rpc(&rx);
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentConfig(
                SubagentConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentConfig(proto) => {
            let exp = proto.modes.get("explore").expect("explore mode");
            assert_eq!(exp.max_steps, Some(30));
            assert_eq!(exp.idle_timeout_secs, Some(900));
        }
        other => panic!("expected SetSubagentConfig(limits), got {other:?}"),
    }

    // 3. `/subagent limit defaults idle=off grace=60s repeat=3 err=off retention=1h`
    state
        .composer
        .editor
        .set("/subagent limit defaults idle=off grace=60s repeat=3 err=off retention=1h".into());
    state.submit(&mut tx);
    let (tag, _) = take_rpc(&rx);
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentConfig(
                SubagentConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentConfig(proto) => {
            let d = proto.defaults.expect("defaults");
            assert_eq!(d.idle_timeout_secs, Some(0));
            assert_eq!(d.grace_timeout_secs, Some(60));
            assert_eq!(d.stuck_repeat_limit, Some(3));
            assert_eq!(d.stuck_error_limit, Some(0));
            assert_eq!(d.retention_secs, Some(3600));
        }
        other => panic!("expected SetSubagentConfig(defaults), got {other:?}"),
    }

    // 4. `/subagent reset all`
    state.composer.editor.set("/subagent reset all".into());
    state.submit(&mut tx);
    let (tag, _) = take_rpc(&rx);
    let mut existing = SubagentConfig::default();
    existing.set_mode_route(
        SubagentMode::Explore,
        Some("gemini-work".into()),
        None,
        None,
    );
    existing.fallback_to_parent = false;
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentConfig(
                existing.to_proto(),
            ))),
        },
        &mut tx,
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentConfig(proto) => {
            assert!(proto.modes.is_empty());
            assert!(proto.fallback_to_parent);
        }
        other => panic!("expected SetSubagentConfig(reset all), got {other:?}"),
    }

    // 5. `/subagent fallback off`
    state.composer.editor.set("/subagent fallback off".into());
    state.submit(&mut tx);
    let (tag, _) = take_rpc(&rx);
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentConfig(
                SubagentConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentConfig(proto) => assert!(!proto.fallback_to_parent),
        other => panic!("expected SetSubagentConfig(fallback=false), got {other:?}"),
    }
}

#[test]
fn subagent_overlay_displays_human_label_for_gemini_web_opaque_mode_id() {
    let (mut state, _dir) = state_with_accounts();
    state
        .session
        .preferences
        .as_ref()
        .unwrap()
        .set_model_selection("gemini-work", Some("56fdd199312815e2"), None)
        .unwrap();
    let (mut tx, rx) = mpsc::sync_channel(16);

    state.composer.editor.set("/subagent".into());
    state.submit(&mut tx);
    let (tag, _) = take_rpc(&rx);
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentConfig(
                SubagentConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );

    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    let (cat_tag, _) = take_rpc(&rx);
    state.update(
        Update::Rpc {
            tag: cat_tag,
            result: Ok(Box::new(RpcResponse::GetCatalog(pb::ModelCatalog {
                models: vec![pb::ModelOption {
                    mode_id: "56fdd199312815e2".into(),
                    label: "Neon".into(),
                    sublabel: "Gemini 2.5 Flash".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }))),
        },
        &mut tx,
    );
    if let SubagentStep::PickModel { picker, .. } = &state.subagent_config_overlay().unwrap().step {
        assert_eq!(picker.items[0].label, "Account default (Neon)");
    } else {
        panic!("expected PickModel");
    }

    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    let modal = state.subagent_config_overlay().unwrap();
    assert_eq!(
        modal
            .config
            .mode_config(SubagentMode::Explore)
            .and_then(|e| e.model.as_deref()),
        Some("56fdd199312815e2")
    );
    let row = modal.master_row_label_for_width(SubagentMode::Explore, 110);
    assert!(
        row.contains("Neon"),
        "expected human label 'Neon' in row: {row}"
    );
    assert!(
        !row.contains("56fdd199312815e2"),
        "raw hex mode_id must not leak into master row: {row}"
    );
}

#[test]
fn subagent_master_rows_align_steps_idle_and_badges_across_modes() {
    let (mut state, _dir) = state_with_accounts();
    let mut cfg = SubagentConfig::default();
    cfg.set_mode_route(
        SubagentMode::Explore,
        Some("gemini-work".into()),
        Some("gemini-2.5-flash".into()),
        Some("low".into()),
    );
    cfg.set_mode_route(
        SubagentMode::Review,
        Some("missing-acct".into()),
        None,
        None,
    );
    cfg.modes.insert(
        SubagentMode::Verify,
        SubagentModeConfig {
            max_steps: Some(100),
            idle_timeout_secs: Some(0),
            ..Default::default()
        },
    );
    state.open_subagent_config(cfg);
    let modal = state.subagent_config_overlay().unwrap();

    let rows: Vec<String> = SubagentMode::ALL
        .iter()
        .map(|&m| modal.master_row_label_for_width(m, 110))
        .collect();
    let steps_cols: Vec<usize> = rows
        .iter()
        .map(|r| r.find("steps:").expect("steps column"))
        .collect();
    let idle_cols: Vec<usize> = rows
        .iter()
        .map(|r| r.find("idle:").expect("idle column"))
        .collect();
    let badge_cols: Vec<usize> = rows
        .iter()
        .map(|r| r.find('[').expect("badge column"))
        .collect();

    assert!(
        steps_cols.iter().all(|&c| c == steps_cols[0]),
        "steps columns must align across all modes: {steps_cols:?}\n{}",
        rows.join("\n")
    );
    assert!(
        idle_cols.iter().all(|&c| c == idle_cols[0]),
        "idle columns must align across all modes: {idle_cols:?}\n{}",
        rows.join("\n")
    );
    assert!(
        badge_cols.iter().all(|&c| c == badge_cols[0]),
        "badge columns must align across all modes: {badge_cols:?}\n{}",
        rows.join("\n")
    );
}

#[test]
fn subagent_edit_limits_displays_right_side_help_for_mode_and_defaults() {
    let (mut state, _dir) = state_with_accounts();
    let (mut tx, _rx) = mpsc::sync_channel(16);
    state.open_subagent_config(SubagentConfig::default());

    // Mode limits (`l`)
    overlay_key(&mut state, KeyCode::Char('l'), &mut tx);
    let entries = state
        .subagent_config_overlay()
        .unwrap()
        .edit_limits_entries(LimitsTarget::Mode(SubagentMode::Explore), 0, None);
    assert_eq!(entries.len(), 5);
    assert!(entries.iter().all(|(_, _, help)| !help.is_empty()));

    let mut out = Vec::new();
    state
        .render_frame(&mut out, 100, 26)
        .expect("render mode limits");
    let rendered = String::from_utf8_lossy(&out);
    for (_, _, help) in &entries {
        assert!(
            rendered.contains(help),
            "expected help '{help}' in rendered EditLimits frame"
        );
    }

    // Global defaults (`g`) on a fresh frame so cell-diffing doesn't split matching cells.
    let (mut def_state, _def_dir) = state_with_accounts();
    def_state.open_subagent_config(SubagentConfig::default());
    overlay_key(&mut def_state, KeyCode::Char('g'), &mut tx);
    let def_entries = def_state
        .subagent_config_overlay()
        .unwrap()
        .edit_limits_entries(LimitsTarget::Defaults, 0, None);
    assert_eq!(def_entries.len(), 5);
    assert!(def_entries.iter().all(|(_, _, help)| !help.is_empty()));

    let mut out = Vec::new();
    def_state
        .render_frame(&mut out, 100, 26)
        .expect("render global defaults");
    let rendered = String::from_utf8_lossy(&out);
    for (_, _, help) in &def_entries {
        assert!(
            rendered.contains(help),
            "expected help '{help}' in rendered Defaults frame"
        );
    }
}
