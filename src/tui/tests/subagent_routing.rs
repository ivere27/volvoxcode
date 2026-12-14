//! Unit tests for `/subagent` (`/sa`) routing overlay, 2-step drill-down, and slash commands.
use super::*;
use crate::{
    cli::PromptOptions,
    rpc::{
        client::{RpcRequest, RpcResponse},
        pb,
    },
    store::{SubagentRouteEntry, SubagentRoutesConfig},
    tools::SubagentMode,
    tui::{
        features::subagent::SubagentStep,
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
fn subagent_overlay_cycles_accounts_drills_down_resets_and_toggles_fallback() {
    let (mut state, _dir) = state_with_accounts();
    let (mut tx, rx) = mpsc::sync_channel(16);

    // 1. `/subagent` emits GetSubagentRoutes and opens 4-row matrix on response.
    state.composer.editor.set("/subagent".into());
    state.submit(&mut tx);
    let (tag, req) = take_rpc(&rx);
    assert_eq!(tag, RpcTag::SubagentRoutesOpen);
    assert!(matches!(req, RpcRequest::GetSubagentRoutes(_)));
    state.update(
        Update::Rpc {
            tag: RpcTag::SubagentRoutesOpen,
            result: Ok(Box::new(RpcResponse::GetSubagentRoutes(
                SubagentRoutesConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    assert!(state.subagent_routes_overlay().is_some());

    // 2. Right arrow cycles explore from inherit -> gemini-work (dynamic default: model/thinking None)
    // and emits SetSubagentRoutes; master row renders saved model hint and fits 80-col width.
    overlay_key(&mut state, KeyCode::Right, &mut tx);
    let modal = state.subagent_routes_overlay().unwrap();
    assert_eq!(
        modal.routes.for_mode(SubagentMode::Explore),
        Some(&SubagentRouteEntry {
            account_id: "gemini-work".into(),
            model: None,
            thinking: None,
        })
    );
    let row80 = modal.master_row_label_for_width(SubagentMode::Explore, 77);
    assert!(row80.contains("gemini-work"));
    assert!(row80.contains("default (gemini-2.5-flash)"));
    assert!(row80.contains("[parallel · read/web]"));
    assert!(row80.chars().count() <= 77);
    let (tag, req) = take_rpc(&rx);
    let first_save_tag = tag.clone();
    assert!(matches!(tag, RpcTag::SubagentRoutesSave { .. }));
    match req {
        RpcRequest::SetSubagentRoutes(proto) => {
            assert_eq!(
                proto.routes.get("explore").map(|e| e.account_id.as_str()),
                Some("gemini-work")
            );
            assert_eq!(
                proto.routes.get("explore").and_then(|e| e.model.as_deref()),
                None
            );
        }
        other => panic!("expected SetSubagentRoutes, got {other:?}"),
    }

    // 3. `f` toggles fallback_to_parent off and emits SetSubagentRoutes.
    // A stale response from step 2 must NOT overwrite the newer optimistic state.
    overlay_key(&mut state, KeyCode::Char('f'), &mut tx);
    assert!(
        !state
            .subagent_routes_overlay()
            .unwrap()
            .routes
            .fallback_to_parent
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentRoutes(proto) => assert!(!proto.fallback_to_parent),
        other => panic!("expected SetSubagentRoutes(fallback=false), got {other:?}"),
    }
    let mut stale_cfg = SubagentRoutesConfig::default();
    stale_cfg.set_mode(
        SubagentMode::Explore,
        Some(SubagentRouteEntry {
            account_id: "gemini-work".into(),
            model: None,
            thinking: None,
        }),
    );
    state.update(
        Update::Rpc {
            tag: first_save_tag,
            result: Ok(Box::new(RpcResponse::SetSubagentRoutes(
                stale_cfg.to_proto(),
            ))),
        },
        &mut tx,
    );
    assert!(
        !state
            .subagent_routes_overlay()
            .unwrap()
            .routes
            .fallback_to_parent,
        "stale SetSubagentRoutes response must not clobber newer optimistic state"
    );

    // 4. Move down twice (explore -> review -> verify), press Enter -> Step 1 PickAccount -> select claude-api -> GetCatalog -> Step 2 PickModel.
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    assert_eq!(
        state.subagent_routes_overlay().unwrap().selected_mode(),
        SubagentMode::Review
    );
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert!(matches!(
        state.subagent_routes_overlay().unwrap().step,
        SubagentStep::PickAccount {
            mode: SubagentMode::Verify,
            selected: 0
        }
    ));
    // Move down twice: 0=inherit -> 1=gemini-work -> 2=claude-api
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

    // Deliver catalog response with a model, top-level thinking options, and model thinking levels.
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
    // Verify Step 2 invariants:
    // - Account default does NOT get `(current)` because verify was not bound to claude-api.
    // - Account default's initial thinking level is `None` (so pressing Enter preserves thinking=None).
    if let SubagentStep::PickModel {
        mode: SubagentMode::Verify,
        picker,
        ..
    } = &state.subagent_routes_overlay().unwrap().step
    {
        assert!(!picker.items[0].choice.is_current);
        assert_eq!(picker.items[0].choice.level().id, None);
    } else {
        panic!("expected SubagentStep::PickModel for Verify");
    }
    // Move down from "Account default" to "Claude Sonnet 4.5" (starts at "low"), shift thinking right -> "high", press Enter.
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Right, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    let modal = state.subagent_routes_overlay().unwrap();
    assert!(matches!(modal.step, SubagentStep::Master));
    assert_eq!(
        modal.routes.for_mode(SubagentMode::Verify),
        Some(&SubagentRouteEntry {
            account_id: "claude-api".into(),
            model: Some("claude-sonnet-4-5".into()),
            thinking: Some("high".into()),
        })
    );
    let _ = take_rpc(&rx);

    // 5. `d` resets current mode (`verify`) immediately to inherit.
    overlay_key(&mut state, KeyCode::Char('d'), &mut tx);
    assert!(state
        .subagent_routes_overlay()
        .unwrap()
        .routes
        .for_mode(SubagentMode::Verify)
        .is_none());
    assert!(state
        .subagent_routes_overlay()
        .unwrap()
        .routes
        .for_mode(SubagentMode::Explore)
        .is_some());
    let _ = take_rpc(&rx);

    // 6. `R` (Shift+R) resets all modes to inherit.
    assert!(state.handle_overlay_key(
        event::KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT),
        &mut tx,
    ));
    assert!(state
        .subagent_routes_overlay()
        .unwrap()
        .routes
        .for_mode(SubagentMode::Explore)
        .is_none());
    let (rollback_tag, _) = take_rpc(&rx);

    // 7. Daemon rejection rolls back the overlay state cleanly.
    state.update(
        Update::Rpc {
            tag: rollback_tag,
            result: Err("admin required".into()),
        },
        &mut tx,
    );
    assert!(
        state
            .subagent_routes_overlay()
            .unwrap()
            .routes
            .for_mode(SubagentMode::Explore)
            .is_some(),
        "rejected SetSubagentRoutes must roll back overlay routes"
    );

    // 8. Esc from PickAccount cancels in-flight catalog response (stale seq ignored).
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    let (stale_cat_tag, _) = take_rpc(&rx);
    overlay_key(&mut state, KeyCode::Esc, &mut tx);
    assert!(matches!(
        state.subagent_routes_overlay().unwrap().step,
        SubagentStep::Master
    ));
    state.update(
        Update::Rpc {
            tag: stale_cat_tag,
            result: Ok(Box::new(RpcResponse::GetCatalog(
                pb::ModelCatalog::default(),
            ))),
        },
        &mut tx,
    );
    assert!(
        matches!(
            state.subagent_routes_overlay().unwrap().step,
            SubagentStep::Master
        ),
        "stale GetCatalog response after Esc must not reopen PickModel"
    );

    // 9. Esc closes overlay.
    overlay_key(&mut state, KeyCode::Esc, &mut tx);
    assert!(state.subagent_routes_overlay().is_none());
}

#[test]
fn subagent_slash_subcommands_set_unset_and_fallback() {
    let (mut state, _dir) = state_with_accounts();
    let (mut tx, rx) = mpsc::sync_channel(16);

    // `/sa set explore gemini-work gemini-2.5-flash low`
    state
        .composer
        .editor
        .set("/sa set explore gemini-work gemini-2.5-flash low".into());
    state.submit(&mut tx);
    let (tag, req) = take_rpc(&rx);
    assert!(matches!(req, RpcRequest::GetSubagentRoutes(_)));
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentRoutes(
                SubagentRoutesConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    let (tag, req) = take_rpc(&rx);
    match (tag, req) {
        (RpcTag::SubagentRoutesSave { announce, .. }, RpcRequest::SetSubagentRoutes(proto)) => {
            assert_eq!(
                proto.routes.get("explore"),
                Some(&pb::SubagentRouteEntry {
                    account_id: "gemini-work".into(),
                    model: Some("gemini-2.5-flash".into()),
                    thinking: Some("low".into()),
                })
            );
            assert!(announce.unwrap().contains("explore"));
        }
        other => panic!("expected SetSubagentRoutes, got {other:?}"),
    }

    // `/subagent unset all`
    state.composer.editor.set("/subagent unset all".into());
    state.submit(&mut tx);
    let (tag, _) = take_rpc(&rx);
    let mut existing = SubagentRoutesConfig::default();
    existing.set_mode(
        SubagentMode::Explore,
        Some(SubagentRouteEntry {
            account_id: "gemini-work".into(),
            model: None,
            thinking: None,
        }),
    );
    existing.set_mode(
        SubagentMode::Review,
        Some(SubagentRouteEntry {
            account_id: "claude-api".into(),
            model: None,
            thinking: None,
        }),
    );
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentRoutes(
                existing.to_proto(),
            ))),
        },
        &mut tx,
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentRoutes(proto) => {
            assert!(proto.routes.is_empty());
        }
        other => panic!("expected SetSubagentRoutes(all cleared), got {other:?}"),
    }

    // `/subagent fallback off`
    state.composer.editor.set("/subagent fallback off".into());
    state.submit(&mut tx);
    let (tag, _) = take_rpc(&rx);
    state.update(
        Update::Rpc {
            tag,
            result: Ok(Box::new(RpcResponse::GetSubagentRoutes(
                SubagentRoutesConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );
    let (_, req) = take_rpc(&rx);
    match req {
        RpcRequest::SetSubagentRoutes(proto) => assert!(!proto.fallback_to_parent),
        other => panic!("expected SetSubagentRoutes(fallback=false), got {other:?}"),
    }
}

#[test]
fn subagent_overlay_displays_human_label_for_gemini_web_opaque_mode_id() {
    let (mut state, _dir) = state_with_accounts();
    // Simulate Gemini Web account with opaque 16-hex `mode_id` whose display label is "Neon".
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
            result: Ok(Box::new(RpcResponse::GetSubagentRoutes(
                SubagentRoutesConfig::default().to_proto(),
            ))),
        },
        &mut tx,
    );

    // Drill into explore -> gemini-work -> receive catalog with opaque mode_id "56fdd199312815e2" ("Neon").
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
    // Step 2 "Account default" must show "Neon" (not the raw hex mode_id).
    if let SubagentStep::PickModel { picker, .. } = &state.subagent_routes_overlay().unwrap().step {
        assert_eq!(picker.items[0].label, "Account default (Neon)");
    } else {
        panic!("expected PickModel");
    }

    // Select "Neon" -> stores raw mode_id "56fdd199312815e2", but renders "Neon" in Master View.
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    let modal = state.subagent_routes_overlay().unwrap();
    assert_eq!(
        modal
            .routes
            .for_mode(SubagentMode::Explore)
            .and_then(|e| e.model.as_deref()),
        Some("56fdd199312815e2")
    );
    let row = modal.master_row_label_for_width(SubagentMode::Explore, 100);
    assert!(
        row.contains("Neon"),
        "expected human label 'Neon' in row: {row}"
    );
    assert!(
        !row.contains("56fdd199312815e2"),
        "raw hex mode_id must not leak into master row: {row}"
    );
}
