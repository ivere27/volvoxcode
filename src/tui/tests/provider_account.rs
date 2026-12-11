use super::*;

#[test]
fn clear_all_history_requires_exact_confirmation_and_freezes_account() {
    let mut state = State::new(PromptOptions {
        account: "chosen-account".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(4);
    let key = |code| event::KeyEvent::new(code, KeyModifiers::NONE);
    state.open_history_clear();
    state.history_clear_key(key(KeyCode::Enter), &mut tx);
    assert!(!state.is_history_clear_open());
    assert!(rx.try_recv().is_err());
    state.open_history_clear();
    for ch in "delete".chars() {
        state.history_clear_key(key(KeyCode::Char(ch)), &mut tx);
    }
    state.history_clear_key(key(KeyCode::Enter), &mut tx);
    assert!(state.is_history_clear_open());
    assert!(rx.try_recv().is_err());
    state.history_clear_key(key(KeyCode::Esc), &mut tx);
    assert!(!state.is_history_clear_open());
    state.open_history_clear();
    state.session.options.account = "different-account".into();
    for ch in "DELETE".chars() {
        state.history_clear_key(key(KeyCode::Char(ch)), &mut tx);
    }
    let repeated_enter = event::KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        event::KeyEventKind::Repeat,
    );
    state.history_clear_key(repeated_enter, &mut tx);
    assert!(rx.try_recv().is_err());
    state.history_clear_key(key(KeyCode::Enter), &mut tx);
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::ClearWebHistory { account_id },
            RpcRequest::ClearWebHistory(pb::AccountRef { account_id: req_id }),
        ) if account_id == "chosen-account" && req_id == "chosen-account"
    ));
    assert!(state.busy());
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::ClearWebHistory {
                account_id: "chosen-account".into(),
            },
            result: Err("fixture rejected".into()),
        },
    );
    assert!(!state.busy());
    assert!(state.logs().contains("fixture rejected"));
    state.turn.active = Some("active-task".into());
    state.open_history_clear();
    assert!(!state.is_history_clear_open());
    assert!(rx.try_recv().is_err());
}

#[test]
fn login_completion_loads_choices_without_opening_a_menu_or_submitting_the_draft() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(4);
    state
        .composer
        .editor
        .set("Keep this unfinished task".into());
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb::AccountStatus {
                id: "default".into(),
                state: "awaiting_human".into(),
                login: Some(pb::LoginStatus {
                    state: "waiting".into(),
                    error: String::new(),
                }),
                ..Default::default()
            }],
            ..Default::default()
        }),
    );
    assert!(state
        .logs()
        .contains("Model choices will load automatically"));
    assert!(!state.submit(&mut tx));
    assert!(rx.try_recv().is_err());
    let ready = pb::HostStatus {
        accounts: vec![pb::AccountStatus {
            id: "default".into(),
            state: "ready".into(),
            catalog: Some(pb_catalog_models(&["fresh-model"])),
            login: Some(pb::LoginStatus {
                state: "ready".into(),
                error: String::new(),
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    apply(&mut state, Update::Status(ready.clone()));
    assert_eq!(state.daemon.catalog.models[0].mode_id, "fresh-model");
    assert!(state.logs().contains("Model choices are ready"));
    assert_eq!(state.composer.editor.text, "Keep this unfinished task");
    assert!(!state.has_overlay());
    assert!(
        rx.try_recv().is_err(),
        "login completion must not submit a task"
    );
    let logged = state.logs();
    apply(&mut state, Update::Status(ready));
    assert_eq!(
        state.logs(),
        logged,
        "polling must not repeat completion notices"
    );
}

#[test]
fn login_failure_keeps_the_previous_choices_and_reports_recovery_once() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let status = |account_state: &str, login_state: &str, login_error: &str| pb::HostStatus {
        accounts: vec![pb::AccountStatus {
            id: "default".into(),
            state: account_state.into(),
            catalog: Some(pb_catalog_models(&["saved-model"])),
            login: Some(pb::LoginStatus {
                state: login_state.into(),
                error: login_error.into(),
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    apply(
        &mut state,
        Update::Status(status("awaiting_human", "waiting", "")),
    );
    state.composer.editor.set("unfinished draft".into());
    let failed = status(
        "adapter_error",
        "failed",
        "Automatic model refresh failed (UiContractChanged at models): UI contract changed: empty thinking menu. Retry with /model refresh.",
    );
    apply(&mut state, Update::Status(failed.clone()));
    assert!(state.logs().contains("empty thinking menu"));
    assert!(state.logs().contains("Retry with /model refresh"));
    assert_eq!(state.logs().matches("/model refresh").count(), 1);
    assert!(!state.logs().contains(".."));
    assert!(!state.logs().contains("Account is available again"));
    assert_eq!(state.daemon.catalog.models[0].mode_id, "saved-model");
    assert_eq!(state.composer.editor.text, "unfinished draft");
    let logged = state.logs();
    apply(&mut state, Update::Status(failed));
    assert_eq!(state.logs(), logged);
}

#[test]
fn web_usage_footer_updates_survives_polling_and_stays_visible_in_small_terminals() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let status = pb::HostStatus {
        provider_connection: Some(pb::ProviderConnection {
            server_id: "browser-a".into(),
            transport: "local".into(),
            connected: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    apply(&mut state, Update::Status(status.clone()));
    apply_web_usage(
        &mut state,
        "default",
        "browser-a",
        &[("Current usage", 25.0, ""), ("Weekly limit", 0.0, "")],
    );
    assert!(state.status_text(120).contains("Left:≈75% Wk:≈100%"));
    apply(&mut state, Update::Status(status));
    assert!(clip(&state.status_text(48), 48).contains("Left:≈75% Wk:≈100%"));
    let err_seq = state.next_usage_seq();
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Usage {
                account_id: "default".into(),
                seq: err_seq,
            },
            result: Err("usage page unavailable".into()),
        },
    );
    let stale = clip(&state.status_text(48), 48);
    assert!(stale.contains("Left:≈75% Wk:≈100% (stale)"));
    assert!(state.logs().contains("usage page unavailable"));
    apply_web_usage(
        &mut state,
        "default",
        "browser-a",
        &[("Current usage", 100.0, "")],
    );
    assert!(state.status_text(48).starts_with("Left:≈0%"));
    assert!(!state.status_text(48).contains("stale"));
}

#[test]
fn web_usage_footer_does_not_cross_account_or_browser_identity() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    apply_web_usage(
        &mut state,
        "default",
        "browser-a",
        &[("Current usage", 25.0, "")],
    );
    assert!(state.status_text(48).contains("Left:≈75%"));
    state.session.options.account = "other".into();
    assert!(!state.status_text(48).contains("Left:"));
    state.session.options.account = "default".into();
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            provider_connection: Some(pb::ProviderConnection {
                server_id: "browser-b".into(),
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    assert!(!state.status_text(48).contains("Left:"));
}

#[test]
fn footer_tracks_live_model_workspace_and_usage() {
    let options = PromptOptions {
        account: "default".into(),
        workspace: "/tmp/work".into(),
        ..Default::default()
    };
    let mut state = State::new(options);
    state.session.options.model = Some("chosen".into());
    assert!(state.status_text(100).contains("chosen"));
    state.turn.active_model = Some("actual".into());
    state.turn.in_chars = 123;
    state.turn.out_chars = 45;
    let footer = state.status_text(100);
    assert!(footer.contains("actual"));
    assert!(footer.contains("work"));
    assert!(footer.contains("U:123/45c T:?"));
    assert!(!footer.contains("chosen"));
}

#[test]
fn model_selection_persists_across_tui_restarts_and_respects_cli_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = PromptOptions {
        account: "default".into(),
        workspace: dir.path().into(),
        ..Default::default()
    };
    let mut state = State::new(options.clone());
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.overlay = Some(Overlay::Models(ModelPickerOverlay {
        title: "Model".into(),
        items: vec![ModelPickerItem {
            label: "Pro".into(),
            choice: ModelChoice::new(
                Some("pro-id".into()),
                &[pb::ThinkingOption {
                    level: "high".into(),
                    label: "High".into(),
                    selected: true,
                    ..Default::default()
                }],
                None,
            ),
        }],
        selected: 0,
    }));
    let (mut tx, _) = mpsc::sync_channel(4);
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert_eq!(state.session.options.model.as_deref(), Some("pro-id"));
    assert_eq!(state.session.options.thinking.as_deref(), Some("high"));

    let mut restarted = State::new(options.clone());
    restarted.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    restarted.load_model_preference();
    assert_eq!(restarted.session.options.model.as_deref(), Some("pro-id"));
    assert_eq!(restarted.session.options.thinking.as_deref(), Some("high"));

    options.model = Some("cli-model".into());
    options.overrides.insert("model".into());
    let mut overridden = State::new(options);
    overridden.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    overridden.load_model_preference();
    assert_eq!(
        overridden.session.options.model.as_deref(),
        Some("cli-model")
    );
    assert!(overridden.session.options.thinking.is_none());
}

#[test]
fn startup_banner_and_status_show_no_provider_help_on_first_run() {
    let mut state = State::new(PromptOptions {
        workspace: std::path::PathBuf::from("/tmp/fixture-proj"),
        ..Default::default()
    });
    assert!(!state.has_provider());
    state.log_startup_banner();

    let logs = state.logs();
    assert!(logs.contains("No provider configured"));
    assert!(logs.contains("Run /provider to add an API provider or sign in to a web provider."));
    assert!(logs.contains("/help"));
    assert!(!logs.contains("Gemini Web"));

    let status = state.status_text(140);
    assert!(status.contains("no provider"), "status was: {status}");
    assert!(!status.contains("gemini-web"), "status was: {status}");

    // Submitting a prompt without a provider keeps the draft and shows /provider help.
    let (mut tx, rx) = mpsc::sync_channel(4);
    state.composer.editor.set("hello world".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.composer.editor.text, "hello world");
    assert!(rx.try_recv().is_err());
    assert!(state.logs().contains("No provider configured · Draft kept"));

    // Removing the last account returns to the unconfigured state.
    state.session.options.account = "openai-main".into();
    state.session.options.provider = Some("openai".into());
    assert!(state.has_provider());
    apply(
        &mut state,
        Update::rpc(
            RpcTag::RemoveAccount("openai-main".into()),
            Ok(RpcResponse::DeleteAccount(pb::Empty {})),
        ),
    );
    assert!(!state.has_provider());
    assert!(state.status_text(140).contains("no provider"));
}

#[test]
fn provider_command_switches_account_resets_conversation_and_blocks_while_busy() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.session.conversation_id = Some("conv-gemini".into());
    state.turn.active_model = Some("Argon High".into());

    // Without cached status, `/provider` queues a status fetch.
    state.composer.editor.set("/provider".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (RpcTag::Providers(None), RpcRequest::GetStatus(_))
    ));
    let providers = vec![
        pb_provider("gemini-web", "Gemini Web", pb::ProviderTransport::Web),
        pb_provider("claude-web", "Claude Web", pb::ProviderTransport::Web),
        pb_provider("chatgpt-web", "ChatGPT Web", pb::ProviderTransport::Web),
    ];
    let mut gemini_acct = pb_account("default", "gemini-web", "ready");
    gemini_acct.catalog = Some(pb_catalog_models(&["argon"]));
    let mut claude_acct = pb_account("claude", "claude-web", "ready");
    claude_acct.catalog = Some(pb_catalog_models(&["Sonnet 5.5"]));
    apply(
        &mut state,
        Update::rpc(
            RpcTag::Providers(None),
            Ok(RpcResponse::GetStatus(pb::HostStatus {
                providers: providers.clone(),
                accounts: vec![gemini_acct.clone(), claude_acct.clone()],
                ..Default::default()
            })),
        ),
    );
    assert!(!state.busy());
    let menu = state.providers_overlay_mut().expect("provider menu open");
    assert_eq!(menu.entries.len(), 4);
    assert!(menu.entries[2].label().contains("setup & sign in"));
    assert!(menu.entries[3].label().contains("Add API Provider"));
    assert_eq!(menu.selected, 0);
    menu.selected = 1;
    overlay_key(&mut state, KeyCode::Enter, &mut tx);

    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::Rpc {
            tag: RpcTag::SetActiveAccount(id),
            ..
        } if id == "claude"
    ));
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::Rpc {
            tag: RpcTag::WebHistoryStatus { account_id, announce: false, report_error: false },
            ..
        } if account_id == "claude"
    ));

    assert_eq!(state.session.options.account, "claude");
    assert_eq!(
        state.session.options.provider.as_deref(),
        Some("claude-web")
    );
    assert_eq!(state.provider_name(), "Claude Web");
    assert!(state.session.conversation_id.is_none());
    assert!(state.turn.active_model.is_none());
    assert_eq!(state.daemon.catalog.models[0].mode_id, "Sonnet 5.5");
    assert!(state.status_text(120).contains("claude-web:ready"));
    assert!(!state.status_text(120).contains("claude-web/claude:ready"));

    // Direct `/provider chatgpt-web` on an unconfigured provider triggers automatic account + login setup.
    state.composer.editor.set("/provider chatgpt-web".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::SetupProvider { provider_id, .. } if provider_id == "chatgpt-web"
    ));
    let mut chatgpt_acct = pb_account("chatgpt", "chatgpt-web", "auth_required");
    chatgpt_acct.login = Some(pb::LoginStatus {
        state: "waiting".into(),
        error: String::new(),
    });
    apply(
        &mut state,
        Update::ProviderSetup {
            status: pb::HostStatus {
                providers,
                accounts: vec![gemini_acct, claude_acct, chatgpt_acct],
                ..Default::default()
            },
            account_id: "chatgpt".into(),
            provider_id: "chatgpt-web".into(),
            provider_name: "ChatGPT Web".into(),
            opened_login: true,
            login_error: None,
        },
    );
    assert_eq!(state.session.options.account, "chatgpt");
    assert_eq!(state.provider_id(), "chatgpt-web");

    // Direct `/provider default` switches back by account ID.
    state.composer.editor.set("/provider default".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.session.options.account, "default");
    assert_eq!(state.provider_id(), "gemini-web");

    // Switching while a run is active is rejected.
    state.turn.active = Some("running-job".into());
    state.composer.editor.set("/provider claude-web".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.session.options.account, "default");
    assert!(state.logs().contains("Interrupt the current task"));
}

#[test]
fn account_add_prompt_selects_provider_validates_id_and_sends_command() {
    let mut state = State::new(PromptOptions {
        account: "gemini".into(),
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            providers: vec![
                pb_provider("gemini-web", "Gemini Web", pb::ProviderTransport::Web),
                pb_provider("claude-web", "Claude Web", pb::ProviderTransport::Web),
            ],
            accounts: vec![],
            ..Default::default()
        }),
    );
    let (mut tx, rx) = mpsc::sync_channel(4);
    let key = |code| event::KeyEvent::new(code, KeyModifiers::NONE);
    // Step 1: expanded provider list menu (supports j/k vim navigation)
    state.open_account_add_provider_picker("gemini-web");
    let menu = state.picker().expect("provider picker menu open");
    assert_eq!(menu.items.len(), 2);
    assert_eq!(menu.selected, 0);
    // Move down with vim 'j' to claude-web and press Enter.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(key(KeyCode::Char('j'))),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.picker().unwrap().selected, 1);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(key(KeyCode::Enter)),
        &mut tx,
    )
    .unwrap();
    assert!(state.picker().is_none());
    assert!(state.account_add_prompt().is_some());
    assert_eq!(
        state.account_add_prompt().unwrap().provider_id(),
        "claude-web"
    );
    // Step 2: enter account id & label with cursor editing
    for ch in "Work-2".chars() {
        state.account_add_key(key(KeyCode::Char(ch)), &mut tx);
    }
    state.account_add_key(key(KeyCode::Tab), &mut tx);
    for ch in "Work Gmail".chars() {
        state.account_add_key(key(KeyCode::Char(ch)), &mut tx);
    }
    state.account_add_key(key(KeyCode::Enter), &mut tx);
    assert!(state.account_add_prompt().is_none());
    match rx.try_recv().unwrap() {
        Command::AddAccount {
            provider_id,
            account_id,
            label,
            open_login,
            ..
        } => {
            assert_eq!(provider_id, "claude-web");
            assert_eq!(account_id.as_deref(), Some("ork-2"));
            assert_eq!(label.as_deref(), Some("Work Gmail"));
            assert!(open_login);
        }
        _ => panic!("expected AddAccount"),
    }
    state.open_account_add_prompt("gemini-web", "Gemini Web");
    state.account_add_key(key(KeyCode::Esc), &mut tx);
    assert!(state.account_add_prompt().is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn status_bar_omits_email_and_shows_provider() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "gemini-alice".into(),
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            providers: vec![
                pb_provider("gemini-web", "Gemini Web", pb::ProviderTransport::Web),
                pb_provider("claude-web", "Claude Web", pb::ProviderTransport::Web),
            ],
            accounts: vec![
                pb::AccountStatus {
                    id: "gemini-alice".into(),
                    provider: "gemini-web".into(),
                    state: "ready".into(),
                    identity: Some("alice@example.com".into()),
                    label: Some("alice@example.com".into()),
                    ..Default::default()
                },
                pb::AccountStatus {
                    id: "gemini-plain".into(),
                    provider: "gemini-web".into(),
                    state: "ready".into(),
                    identity: Some("bob@example.com".into()),
                    ..Default::default()
                },
                pb::AccountStatus {
                    id: "claude".into(),
                    provider: "claude-web".into(),
                    state: "ready".into(),
                    identity: Some("carol@example.com".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }),
    );
    let with_slot = state.status_text(120);
    assert!(
        with_slot.contains(" · gemini-web(gemini-alice):ready"),
        "{with_slot}"
    );
    assert!(!with_slot.contains("alice@example.com"), "{with_slot}");

    state.session.options.account = "gemini-plain".into();
    let without_slot = state.status_text(120);
    assert!(
        without_slot.contains(" · gemini-web(gemini-plain):ready"),
        "{without_slot}"
    );
    assert!(!without_slot.contains("bob@example.com"), "{without_slot}");

    // A custom non-email label (alias) is shown in preference to the raw account ID.
    state.daemon.status.as_mut().unwrap().accounts[1].label = Some("work".into());
    let with_alias = state.status_text(120);
    assert!(
        with_alias.contains(" · gemini-web(work):ready"),
        "{with_alias}"
    );

    state.session.options.account = "claude".into();
    state.session.options.provider = Some("claude-web".into());
    let other_provider = state.status_text(120);
    assert!(
        other_provider.contains(" · claude-web:ready"),
        "{other_provider}"
    );
    assert!(
        !other_provider.contains("carol@example.com"),
        "{other_provider}"
    );
}

#[test]
fn provider_command_rejects_switching_to_account_with_unregistered_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, _rx) = mpsc::sync_channel(4);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.conversation_id = Some("conv-gemini".into());
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            providers: vec![pb_provider(
                "gemini-web",
                "Gemini Web",
                pb::ProviderTransport::Web,
            )],
            accounts: vec![
                pb_account("default", "gemini-web", "ready"),
                pb_account("claude", "claude-web", "ready"),
            ],
            ..Default::default()
        }),
    );

    // Menu marks unregistered provider accounts cleanly and refuses switching.
    state.composer.editor.set("/provider".into());
    assert!(!state.submit(&mut tx));
    let menu = state.providers_overlay_mut().expect("provider menu open");
    assert!(menu.entries[1].label().contains("unregistered"));
    menu.selected = 1;
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert_eq!(state.session.options.account, "default");
    assert_eq!(
        state.session.conversation_id.as_deref(),
        Some("conv-gemini")
    );
    assert!(state.logs().contains("is not registered"));
    assert!(state.logs().contains("vxc provider add"));

    // Direct `/provider claude` or `/provider claude-web` also blocks immediately.
    state.composer.editor.set("/provider claude".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.session.options.account, "default");
}

#[test]
fn usage_command_runs_during_active_turn_without_clearing_phase_or_pending() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx) = mpsc::sync_channel(4);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "claude".into(),
        ..Default::default()
    });
    state.turn.active = Some("agent_turn_1".into());
    state.activity = Activity::Answering;
    state.turn.pending = Some((editor::Draft::plain("queued follow up".into()), vec![]));

    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    let seq1 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (
            RpcTag::Usage { account_id, seq },
            RpcRequest::GetAccountUsage(pb::AccountRef { account_id: req_id }),
        ) if account_id == "claude" && req_id == "claude" => seq,
        _ => panic!("expected GetAccountUsage RPC"),
    };
    assert_eq!(state.activity, Activity::Answering);
    assert!(state.logs().contains("Checking web account usage limits"));

    // Usage failure during an active turn must keep active phase & pending draft intact.
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Usage {
                account_id: "claude".into(),
                seq: seq1,
            },
            result: Err("temporary scrape error".into()),
        },
    );
    assert_eq!(state.activity, Activity::Answering);
    assert!(state.turn.pending.is_some());
    assert!(state.daemon.web_usage_stale);
    assert!(state.logs().contains("! temporary scrape error"));

    // Successful usage update during an active turn keeps active phase & pending draft intact.
    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    let seq2 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (
            RpcTag::Usage { account_id, seq },
            RpcRequest::GetAccountUsage(pb::AccountRef { account_id: req_id }),
        ) if account_id == "claude" && req_id == "claude" => seq,
        _ => panic!("expected GetAccountUsage RPC"),
    };
    assert_ne!(seq1, seq2);
    apply(
        &mut state,
        pb_web_usage_update("claude", seq2, "", &[("Session", 20.0, "15:00")]),
    );
    assert_eq!(state.activity, Activity::Answering);
    assert!(state.turn.pending.is_some());
    assert!(!state.daemon.web_usage_stale);
    assert!(state.daemon.web_usage.is_some());

    // If a usage request was started during an active turn and the turn finishes first,
    // Esc/Ctrl+C must NOT intercept when activity is Idle (no loading spinner shown).
    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    let _seq3 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (
            RpcTag::Usage { account_id, seq },
            RpcRequest::GetAccountUsage(pb::AccountRef { account_id: req_id }),
        ) if account_id == "claude" && req_id == "claude" => seq,
        _ => panic!("expected GetAccountUsage RPC"),
    };
    state.turn.active = None;
    state.turn.pending = None;
    state.activity = Activity::Idle;
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(state.activity, Activity::Idle);

    // Still blocks during bulk history cleanup or active sign-in.
    state.turn.clearing_web_history = true;
    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    assert!(rx.try_recv().is_err());
    assert!(state
        .logs()
        .contains("Finish sign-in or cleanup before checking web account usage."));
}

#[test]
fn temp_mode_warns_for_unsupported_provider_and_labels_resumed_conversations() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, _rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());

    let status_with_caps = pb::HostStatus {
        providers: vec![
            pb::ProviderInfo {
                id: "gemini-web".into(),
                name: "Gemini Web".into(),
                transport: pb::ProviderTransport::Web as i32,
                capabilities: Some(pb::ProviderCapabilities {
                    temporary_sessions: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            pb::ProviderInfo {
                id: "claude-web".into(),
                name: "Claude Web".into(),
                transport: pb::ProviderTransport::Web as i32,
                capabilities: Some(pb::ProviderCapabilities {
                    temporary_sessions: false,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ],
        accounts: vec![
            pb_account("default", "gemini-web", "ready"),
            pb_account("claude", "claude-web", "ready"),
        ],
        ..Default::default()
    };
    apply(&mut state, Update::Status(status_with_caps.clone()));

    // Gemini supports temporary sessions: enabling `/temp on` stays quiet (no warning).
    state.composer.editor.set("/temp on".into());
    assert!(!state.submit(&mut tx));
    assert!(!state.logs().contains("does not support temporary sessions"));

    // Switching to Claude while temp is enabled warns once.
    state.composer.editor.set("/provider claude".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.provider_id(), "claude-web");
    assert!(state
        .logs()
        .contains("Claude Web (claude-web) does not support temporary sessions"));

    // Repeated status refreshes while staying on Claude do not duplicate the warning.
    let warning_count = state
        .logs()
        .matches("does not support temporary sessions")
        .count();
    assert_eq!(warning_count, 1);
    apply(&mut state, Update::Status(status_with_caps));
    assert_eq!(
        state
            .logs()
            .matches("does not support temporary sessions")
            .count(),
        1
    );

    // `/resume` conversation list tags temporary conversations with `[temp]`.
    apply(
        &mut state,
        Update::Conversations(vec![
            summary(
                "job-temp",
                "completed",
                "ephemeral question",
                crate::domain::SessionMode::Temporary,
            ),
            summary(
                "job-saved",
                "completed",
                "normal question",
                crate::domain::SessionMode::Chat,
            ),
        ]),
    );
    let menu = state.resume_overlay().expect("/resume menu opened");
    assert!(menu.entries[0]
        .label
        .contains("completed [temp] · 1t · ephemeral question"));
    assert!(!menu.entries[1].label.contains("[temp]"));
}

#[test]
fn switch_provider_resets_scroll_anchor_and_selection() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    state.daemon.status = Some(pb::HostStatus {
        providers: vec![
            pb_provider("gemini-web", "Gemini Web", pb::ProviderTransport::Web),
            pb_provider("claude-web", "Claude Web", pb::ProviderTransport::Web),
        ],
        accounts: vec![
            pb_account("default", "gemini-web", "ready"),
            pb_account("work", "claude-web", "ready"),
        ],
        ..Default::default()
    });
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.scroll_transcript(true, 8, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("scrolled render");
    let transcript_rect = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: transcript_rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state.frame.selection.is_some());
    assert_eq!(state.scroll.offset, 8);

    state.switch_provider("work", "claude-web", "Claude Web");
    assert_eq!(state.scroll.offset, 0);
    assert!(!state.scroll.relative);
    assert_eq!(state.scroll.anchor_width, 0);
    assert_eq!(state.scroll.anchor_total_lines, 0);
    assert_eq!(state.scroll.anchor_evicted_lines, 0);
    assert!(state.frame.selection.is_none());
    assert!(state.frame.all_transcript.is_empty());
}

#[test]
fn model_menu_renders_current_marker_and_thinking_level_slider() {
    let mut state = State::new(PromptOptions {
        model: Some("hydrogen".into()),
        thinking: Some("high".into()),
        ..PromptOptions::default()
    });
    let (mut tx, _rx) = mpsc::sync_channel(4);
    state.daemon.catalog = pb::ModelCatalog {
        models: vec![
            pb::ModelOption {
                mode_id: "neon".into(),
                label: "4 Neon".into(),
                sublabel: "Fast".into(),
                ..Default::default()
            },
            pb::ModelOption {
                mode_id: "hydrogen".into(),
                label: "4 Hydrogen".into(),
                sublabel: "Balanced".into(),
                selected: true,
                ..Default::default()
            },
            pb::ModelOption {
                mode_id: "flash".into(),
                label: "3.8 Flash".into(),
                sublabel: "Instant".into(),
                ..Default::default()
            },
        ],
        model_thinking: std::collections::HashMap::from([
            (
                "neon".into(),
                pb::ThinkingOptions {
                    options: vec![
                        pb::ThinkingOption {
                            level: "low".into(),
                            label: "Low".into(),
                            selected: false,
                            ..Default::default()
                        },
                        pb::ThinkingOption {
                            level: "medium".into(),
                            label: "Medium".into(),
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
            ),
            (
                "hydrogen".into(),
                pb::ThinkingOptions {
                    options: vec![
                        pb::ThinkingOption {
                            level: "low".into(),
                            label: "Low".into(),
                            selected: false,
                            ..Default::default()
                        },
                        pb::ThinkingOption {
                            level: "medium".into(),
                            label: "Medium".into(),
                            selected: false,
                            ..Default::default()
                        },
                        pb::ThinkingOption {
                            level: "high".into(),
                            label: "High".into(),
                            selected: false,
                            ..Default::default()
                        },
                        pb::ThinkingOption {
                            level: "xhigh".into(),
                            label: "XHigh".into(),
                            selected: false,
                            ..Default::default()
                        },
                    ],
                },
            ),
            ("flash".into(), pb::ThinkingOptions { options: vec![] }),
        ]),
        thinking: vec![pb::ThinkingOption {
            level: "medium".into(),
            label: "Medium".into(),
            selected: true,
            ..Default::default()
        }],
        ..Default::default()
    };

    state.open_models();
    let mut out = Vec::new();
    state.render_frame(&mut out, 90, 24).unwrap();
    let frame = String::from_utf8(out).unwrap();
    assert!(frame.contains("Model · ↑↓ model"));
    assert!(frame.contains("4 Hydrogen · Balanced  (current)"));
    assert!(frame.contains("Thinking"));
    assert!(frame.contains("●"));
    assert!(frame.contains("◉"));
    assert!(frame.contains("○"));
    assert!(frame.contains("Low"));
    assert!(frame.contains("Medium"));
    assert!(frame.contains("High"));
    assert!(frame.contains("XHigh"));

    // Pressing Right shifts Hydrogen from High -> XHigh (no trailing hollow `○`).
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    let mut out = Vec::new();
    state.render_frame(&mut out, 90, 24).unwrap();
    let at_max = String::from_utf8(out).unwrap();
    assert!(at_max.contains("◉"));
    assert!(!at_max.contains("○"));

    // Narrow terminal falls back cleanly to 1-line compact strip showing all levels.
    let mut out = Vec::new();
    state.render_frame(&mut out, 46, 24).unwrap();
    let narrow = String::from_utf8(out).unwrap();
    assert!(narrow.contains("Thinking"));
    assert!(narrow.contains("[XHigh]"));
    assert!(narrow.contains("Low"));

    // Moving down to Flash (no thinking levels) shows Unavailable cleanly.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    let mut out = Vec::new();
    state.render_frame(&mut out, 90, 24).unwrap();
    let flash_frame = String::from_utf8(out).unwrap();
    assert!(flash_frame.contains("Thinking"));
    assert!(flash_frame.contains("Unavailable"));
}

#[test]
fn account_rename_via_popup_e_key_and_slash_command() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "work".into(),
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            providers: vec![pb_provider(
                "gemini-web",
                "Gemini Web",
                pb::ProviderTransport::Web,
            )],
            accounts: vec![
                pb::AccountStatus {
                    id: "work".into(),
                    provider: "gemini-web".into(),
                    state: "ready".into(),
                    label: Some("Old Work".into()),
                    identity: Some("work@example.com".into()),
                    ..Default::default()
                },
                pb::AccountStatus {
                    id: "personal".into(),
                    provider: "gemini-web".into(),
                    state: "ready".into(),
                    label: Some("Personal".into()),
                    identity: Some("me@example.com".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }),
    );

    // 1. `/account` popup + `e` opens rename prompt pre-filled with current label.
    state.composer.editor.set("/account".into());
    assert!(!state.submit(&mut tx));
    let menu = state.accounts_overlay().unwrap();
    assert!(menu.title.contains("e rename"));
    assert!(
        menu.entries[0]
            .label()
            .contains("Old Work (work@example.com) [work]"),
        "{}",
        menu.entries[0].label()
    );
    assert!(
        menu.entries[1]
            .label()
            .contains("personal (me@example.com)"),
        "{}",
        menu.entries[1].label()
    );
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.accounts_overlay().is_none());
    let prompt = state.account_rename_prompt().expect("rename prompt open");
    assert_eq!(prompt.account_id, "work");
    assert_eq!(prompt.label.as_str(), "Old Work");
    assert!(state.blocking_overlay());

    // Cursor movement works in rename mode (Left/Home/insert/Delete).
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(
        state.account_rename_prompt().unwrap().label.as_str(),
        "!Old Work"
    );

    // Ctrl+U clears, typing + Enter sends Command::RenameAccount.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        )),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.account_rename_prompt().unwrap().label.as_str(), "");
    for ch in "Company".chars() {
        crate::tui::input_loop::handle_input(
            &mut state,
            event::Event::Key(event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut tx,
        )
        .unwrap();
    }
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.account_rename_prompt().is_none());
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::RenameAccount { account_id },
            RpcRequest::UpsertAccount(pb::UpsertAccountRequest {
                provider,
                label: Some(label),
                ..
            }),
        ) if account_id == "work" && provider == "gemini-web" && label == "Company"
    ));

    // Reducer handles RenameAccount response cleanly and returns phase to ready.
    apply(
        &mut state,
        Update::rpc(
            RpcTag::RenameAccount {
                account_id: "work".into(),
            },
            Ok(RpcResponse::UpsertAccount(pb::Account {
                id: "work".into(),
                provider: "gemini-web".into(),
                label: Some("Company".into()),
                ..Default::default()
            })),
        ),
    );
    assert!(state
        .logs()
        .contains("Renamed account 'work' to 'Company'."));

    // 2. `/account rename personal Home Gmail` renames explicit target account.
    state
        .composer
        .editor
        .set("/account rename personal Home Gmail".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::RenameAccount { account_id },
            RpcRequest::UpsertAccount(pb::UpsertAccountRequest {
                provider,
                label: Some(label),
                ..
            }),
        ) if account_id == "personal" && provider == "gemini-web" && label == "Home Gmail"
    ));
    apply(
        &mut state,
        Update::rpc(
            RpcTag::RenameAccount {
                account_id: "personal".into(),
            },
            Ok(RpcResponse::UpsertAccount(pb::Account {
                id: "personal".into(),
                provider: "gemini-web".into(),
                label: Some("Home Gmail".into()),
                ..Default::default()
            })),
        ),
    );

    // 3. `/account rename --clear` clears current account's label.
    state.composer.editor.set("/account rename --clear".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::RenameAccount { account_id },
            RpcRequest::UpsertAccount(pb::UpsertAccountRequest {
                label: Some(label),
                ..
            }),
        ) if account_id == "work" && label.is_empty()
    ));
    apply(
        &mut state,
        Update::rpc(
            RpcTag::RenameAccount {
                account_id: "work".into(),
            },
            Ok(RpcResponse::UpsertAccount(pb::Account {
                id: "work".into(),
                provider: "gemini-web".into(),
                label: None,
                ..Default::default()
            })),
        ),
    );
    assert!(state.logs().contains("Cleared label for account 'work'."));
}

#[test]
fn account_session_and_browser_commands_with_subcommand_completion() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = Editor::default();
    // Collision-free first-letter completion for /account, /browser, and /workspace.
    e.set("/a".into());
    assert_eq!(complete(&e, dir.path()).unwrap().values, vec!["/account "]);
    e.set("/b".into());
    assert_eq!(complete(&e, dir.path()).unwrap().values, vec!["/browser "]);
    e.set("/w".into());
    assert_eq!(
        complete(&e, dir.path()).unwrap().values,
        vec!["/workspace "]
    );
    // Two-level subcommand completion.
    e.set("/account ".into());
    let acct_subs = complete(&e, dir.path()).unwrap();
    assert_eq!(acct_subs.start, "/account ".len());
    assert!(acct_subs.values.contains(&"login ".to_owned()));
    assert!(acct_subs.values.contains(&"view ".to_owned()));
    assert!(acct_subs.values.contains(&"hide ".to_owned()));
    assert!(acct_subs.values.contains(&"refresh ".to_owned()));
    assert!(acct_subs.values.contains(&"status ".to_owned()));
    e.set("/account v".into());
    assert_eq!(complete(&e, dir.path()).unwrap().values, vec!["view "]);
    e.set("/account view ".into());
    assert!(complete(&e, dir.path()).is_none());
    e.set("/browser sn".into());
    assert_eq!(complete(&e, dir.path()).unwrap().values, vec!["snapshot "]);
    e.set("/browser open ".into());
    assert!(complete(&e, dir.path()).is_none());

    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            providers: vec![pb_provider(
                "gemini-web",
                "Gemini Web",
                pb::ProviderTransport::Web,
            )],
            accounts: vec![
                pb_account("default", "gemini-web", "ready"),
                pb::AccountStatus {
                    id: "work".into(),
                    provider: "gemini-web".into(),
                    state: "ready".into(),
                    label: Some("Work Gmail".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }),
    );
    state.turn.active = Some("job-running".into());
    assert!(state.busy());
    let (mut tx, rx) = mpsc::sync_channel(8);

    // /account view, hide, and status remain allowed while busy (including explicit target).
    state.composer.editor.set("/account view".into());
    state.submit(&mut tx);
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::AccountSession { is_login: false },
            RpcRequest::SetAccountView(pb::SetAccountViewRequest { account_id, mode }),
        ) if account_id == "default" && mode == pb::AccountViewMode::Visible as i32
    ));

    state.composer.editor.set("/account hide work".into());
    state.submit(&mut tx);
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::AccountSession { is_login: false },
            RpcRequest::SetAccountView(pb::SetAccountViewRequest { account_id, mode }),
        ) if account_id == "work" && mode == pb::AccountViewMode::Hidden as i32
    ));

    state.composer.editor.set("/account status".into());
    state.submit(&mut tx);
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::AccountSession { is_login: false },
            RpcRequest::GetAccountSession(pb::AccountRef { account_id }),
        ) if account_id == "default"
    ));

    // Login and refresh remain blocked while a task is active.
    state.composer.editor.set("/account login".into());
    state.submit(&mut tx);
    assert!(rx.try_recv().is_err());
    assert!(state
        .logs()
        .contains("Interrupt the current task before changing account session state."));

    // /browser help is allowed even while busy; active page control is blocked while busy.
    for ch in "/browser help".chars() {
        crate::tui::input_loop::handle_input(
            &mut state,
            event::Event::Key(event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
            &mut tx,
        )
        .unwrap();
    }
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.logs().contains("Stateful browser commands"));
    let mut frame_buf = Vec::new();
    state.render_frame(&mut frame_buf, 110, 26).unwrap();
    let rendered = String::from_utf8(frame_buf).unwrap();
    assert!(
        rendered.contains("Sessions expire after 15 idle minutes."),
        "rendered tail did not contain end of browser HELP"
    );

    state
        .composer
        .editor
        .set("/browser open https://example.com".into());
    state.submit(&mut tx);
    assert!(rx.try_recv().is_err());
    assert!(state
        .logs()
        .contains("Interrupt the current task before controlling the browser session."));

    // /workspace (and /ws) report a clear busy message instead of Unknown command.
    state.composer.editor.set("/ws".into());
    state.submit(&mut tx);
    assert!(state
        .logs()
        .contains("Interrupt with Esc before switching workspaces."));

    // Repeated Tab cycles cleanly through ambiguous command and subcommand matches.
    let tab = event::Event::Key(event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    state.composer.editor.set("/mo".into());
    crate::tui::input_loop::handle_input(&mut state, tab.clone(), &mut tx).unwrap();
    assert_eq!(state.composer.editor.text, "/mode ");
    crate::tui::input_loop::handle_input(&mut state, tab.clone(), &mut tx).unwrap();
    assert_eq!(state.composer.editor.text, "/model ");
    crate::tui::input_loop::handle_input(&mut state, tab.clone(), &mut tx).unwrap();
    assert_eq!(state.composer.editor.text, "/mode ");

    state.composer.editor.set("/account ".into());
    crate::tui::input_loop::handle_input(&mut state, tab.clone(), &mut tx).unwrap();
    assert_eq!(state.composer.editor.text, "/account login ");
    crate::tui::input_loop::handle_input(&mut state, tab, &mut tx).unwrap();
    assert_eq!(state.composer.editor.text, "/account view ");

    // Once idle, /browser open dispatches BrowserControl RPC.
    state.turn.active = None;
    state
        .composer
        .editor
        .set("/browser open https://example.com".into());
    state.submit(&mut tx);
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (RpcTag::BrowserControl, RpcRequest::BrowserControl(_))
    ));
}

#[test]
fn tui_model_refresh_can_be_cancelled_with_esc_and_ctrl_c() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(16);

    // 1. `/model refresh` enters loading phase with Esc: cancel hint
    state.composer.editor.set("/model refresh".into());
    state.submit(&mut tx);
    assert_eq!(state.activity, Activity::Loading);
    let seq1 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (RpcTag::Models { seq, .. }, RpcRequest::RefreshCatalog(_)) => seq,
        _ => panic!("expected RefreshCatalog RPC"),
    };
    assert_eq!(
        state.active_refresh,
        Some((seq1, crate::tui::worker::RefreshKind::Models))
    );

    let mut out = Vec::new();
    state.render_frame(&mut out, 100, 24).unwrap();
    let hint_y = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap()
        .y;
    let hint_text = state.frame.renderer.grid_row_text(hint_y);
    assert!(
        hint_text.contains("loading...") && hint_text.contains("Esc: cancel"),
        "expected loading... · Esc: cancel hint, got: {hint_text:?}"
    );

    // 2. Pressing Esc cancels loading and emits Command::CancelRefresh
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.active_refresh.is_none());
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelRefresh));
    assert!(state.logs().contains("Model refresh cancelled."));

    // 3. Re-requesting `/model` (#2) then receiving stale #1 Ok and Err must NOT affect #2
    state.composer.editor.set("/model".into());
    state.submit(&mut tx);
    let seq2 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (RpcTag::Models { seq, .. }, RpcRequest::GetCatalog(_)) => seq,
        _ => panic!("expected GetCatalog RPC"),
    };
    assert_ne!(seq1, seq2);

    let cur_account = state.session.options.account.clone();
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Models {
                account_id: cur_account,
                seq: seq1,
            },
            result: Err("stale timeout".into()),
        },
    );
    assert_eq!(state.activity, Activity::Loading);
    assert!(!state.logs().contains("stale timeout"));

    state.daemon.status = Some(pb::HostStatus {
        accounts: vec![
            pb_account(&state.session.options.account, "", "ready"),
            pb_account("other-account", "", "ready"),
        ],
        ..Default::default()
    });
    apply(
        &mut state,
        Update::rpc(
            RpcTag::Models {
                account_id: "other-account".into(),
                seq: seq1,
            },
            Ok(RpcResponse::GetCatalog(pb_catalog_models(&["m1"]))),
        ),
    );
    assert!(!state.has_overlay());
    assert_eq!(state.activity, Activity::Loading);
    // Late catalog for another account must cache under other-account, never polluting current account.
    let accounts = &state.daemon.status.as_ref().unwrap().accounts;
    assert!(accounts[0]
        .catalog
        .as_ref()
        .is_none_or(|c| c.models.is_empty()));
    assert_eq!(accounts[1].catalog.as_ref().unwrap().models.len(), 1);

    // 4. Ctrl+C also cancels #2
    let should_exit = crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )),
        &mut tx,
    )
    .unwrap();
    assert!(!should_exit);
    assert_eq!(state.activity, Activity::Idle);
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelRefresh));

    // 5. Unrelated `phase == "loading"` (e.g. /workspaces) is NOT hijacked by Esc
    state.activity = Activity::Loading;
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.activity, Activity::Loading);
    assert!(rx.try_recv().is_err());
}

#[test]
fn usage_loading_can_be_cancelled_with_esc_and_ignores_stale_results() {
    let mut state = State::new(PromptOptions {
        account: "acct-1".into(),
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            active_account_id: Some("acct-1".into()),
            accounts: vec![pb_account("acct-1", "gemini-web", "ready")],
            providers: vec![pb_provider(
                "gemini-web",
                "Gemini Web",
                pb::ProviderTransport::Web,
            )],
            ..Default::default()
        }),
    );
    let (mut tx, rx) = mpsc::sync_channel(8);

    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.activity, Activity::Loading);
    let seq1 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (
            RpcTag::Usage { account_id, seq },
            RpcRequest::GetAccountUsage(pb::AccountRef { account_id: req_id }),
        ) => {
            assert_eq!(account_id, "acct-1");
            assert_eq!(req_id, "acct-1");
            seq
        }
        _ => panic!("expected GetAccountUsage RPC"),
    };
    assert_eq!(state.active_usage_seq, Some(seq1));
    assert!(state.active_refresh.is_none());

    let mut out = Vec::new();
    state.render_frame(&mut out, 100, 24).unwrap();
    let hint_y = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap()
        .y;
    let hint_text = state.frame.renderer.grid_row_text(hint_y);
    assert!(
        hint_text.contains("loading...") && hint_text.contains("Esc: cancel"),
        "expected loading... · Esc: cancel hint, got: {hint_text:?}"
    );

    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.active_usage_seq.is_none());
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelUsage));
    assert!(state.logs().contains("Usage check cancelled."));

    // Stale Usage results (Error, Web, Api) from cancelled request must be ignored.
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Usage {
                account_id: "acct-1".into(),
                seq: seq1,
            },
            result: Err("stale usage timeout".into()),
        },
    );
    apply(
        &mut state,
        pb_web_usage_update("acct-1", seq1, "", &[("Current usage", 50.0, "")]),
    );
    apply(
        &mut state,
        Update::rpc(
            RpcTag::Usage {
                account_id: "acct-1".into(),
                seq: seq1,
            },
            Ok(RpcResponse::GetAccountUsage(pb::AccountUsage {
                provider_id: "openai".into(),
                account_id: "acct-1".into(),
                quota: Some(pb::account_usage::Quota::Api(pb::ApiQuota {
                    provider_id: "openai".into(),
                    account_id: "acct-1".into(),
                    note: Some("stale api".into()),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        ),
    );
    assert!(!state.logs().contains("stale usage timeout"));
    assert!(!state.logs().contains("stale api"));
    assert!(!state.daemon.web_usage_stale);
    assert!(state.daemon.web_usage.is_none());

    // Consecutive /usage calls: older seq and mismatched account_id are ignored, latest succeeds.
    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    let seq2 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (RpcTag::Usage { seq, .. }, RpcRequest::GetAccountUsage(_)) => seq,
        _ => panic!("expected GetAccountUsage RPC"),
    };
    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    let seq3 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (RpcTag::Usage { seq, .. }, RpcRequest::GetAccountUsage(_)) => seq,
        _ => panic!("expected GetAccountUsage RPC"),
    };
    assert_ne!(seq2, seq3);

    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Usage {
                account_id: "acct-1".into(),
                seq: seq2,
            },
            result: Err("superseded seq2".into()),
        },
    );
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Usage {
                account_id: "other-acct".into(),
                seq: seq3,
            },
            result: Err("wrong account result".into()),
        },
    );
    assert_eq!(state.activity, Activity::Loading);
    assert!(!state.logs().contains("superseded seq2"));
    assert!(!state.logs().contains("wrong account result"));

    apply(
        &mut state,
        pb_web_usage_update("acct-1", seq3, "", &[("Current usage", 10.0, "")]),
    );
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.active_usage_seq.is_none());
    assert!(state.daemon.web_usage.is_some());

    // Concurrent /usage and /model: activity stays Loading until both complete or are cancelled.
    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    let usage_seq = match unwrap_rpc(rx.try_recv().unwrap()) {
        (RpcTag::Usage { seq, .. }, RpcRequest::GetAccountUsage(_)) => seq,
        _ => panic!("expected GetAccountUsage RPC"),
    };
    state.composer.editor.set("/model".into());
    assert!(!state.submit(&mut tx));
    let model_seq = match unwrap_rpc(rx.try_recv().unwrap()) {
        (RpcTag::Models { seq, .. }, RpcRequest::GetCatalog(_)) => seq,
        _ => panic!("expected GetCatalog RPC"),
    };
    assert_eq!(state.activity, Activity::Loading);

    // Completing usage while model refresh is still active keeps activity == Loading.
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Usage {
                account_id: "acct-1".into(),
                seq: usage_seq,
            },
            result: Err("usage failed".into()),
        },
    );
    assert_eq!(state.activity, Activity::Loading);
    assert!(state.active_usage_seq.is_none());
    assert_eq!(
        state.active_refresh,
        Some((model_seq, crate::tui::worker::RefreshKind::Models))
    );

    // Start another /usage while model refresh is active, then cancel both sequentially with Esc.
    state.composer.editor.set("/usage".into());
    assert!(!state.submit(&mut tx));
    let _usage_seq2 = match unwrap_rpc(rx.try_recv().unwrap()) {
        (RpcTag::Usage { seq, .. }, RpcRequest::GetAccountUsage(_)) => seq,
        _ => panic!("expected GetAccountUsage RPC"),
    };
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelRefresh));
    assert_eq!(state.activity, Activity::Loading);
    assert!(state.active_refresh.is_none());
    assert!(state.active_usage_seq.is_some());

    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelUsage));
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.active_usage_seq.is_none());

    // Non-loading activity (e.g. Starting) must still recover to Idle on error()
    // even when a background usage check is in flight.
    state.active_usage_seq = Some(999);
    state.activity = Activity::Starting;
    state.error("submission failed");
    assert_eq!(state.activity, Activity::Idle);
    state.active_usage_seq = None;
}

#[test]
fn account_session_target_before_status_and_busy_guards_and_trimmed_hint() {
    let (mut tx, rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions::default());

    // 1. Before initial status populates `accounts`, `/account view <id>` forwards the ID cleanly.
    state.composer.editor.set("/account view work".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::AccountSession { is_login: false },
            RpcRequest::SetAccountView(pb::SetAccountViewRequest { account_id, mode }),
        ) if account_id == "work" && mode == pb::AccountViewMode::Visible as i32
    ));

    // 2. While busy, `/resume`, `/new`, and `/clear` report busy guidance instead of Unknown command.
    state.turn.active = Some("run_1".into());
    for cmd in ["/resume", "/new", "/clear"] {
        state.composer.editor.set(cmd.into());
        assert!(!state.submit(&mut tx));
    }
    let logs = state.logs();
    assert!(!logs.contains("Unknown command"));
    assert!(logs.contains("Interrupt with Esc before resuming another conversation."));
    assert!(logs.contains("Interrupt with Esc before starting a new conversation."));
    state.turn.active = None;

    // 3. Tab completion preview trims trailing spaces so items are separated by exactly two spaces.
    state.composer.editor.set("/m".into());
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    let mut frame_buf = Vec::new();
    state.render_frame(&mut frame_buf, 110, 26).unwrap();
    let frame = String::from_utf8_lossy(&frame_buf);
    assert!(
        frame.contains("Tab (1/2) → /mode  /model"),
        "expected clean 2-space separator in completion hint, got:\n{frame}"
    );
    assert!(
        !frame.contains("/mode   /model"),
        "must not emit triple space in completion hint"
    );
}

#[test]
fn account_login_opens_web_provider_picker_and_supports_direct_provider_targets() {
    let (mut tx, rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        account: "gemini".into(),
        ..PromptOptions::default()
    });
    state.daemon.status = Some(pb::HostStatus {
        active_account_id: Some("gemini".into()),
        accounts: vec![
            pb_account("gemini", "gemini-web", "auth_required"),
            pb_account("openai", "openai-api", "ready"),
        ],
        providers: vec![
            pb_provider("gemini-web", "Gemini Web", pb::ProviderTransport::Web),
            pb_provider("claude-web", "Claude Web", pb::ProviderTransport::Web),
            pb_provider("chatgpt-web", "ChatGPT Web", pb::ProviderTransport::Web),
            pb_provider("openai-api", "OpenAI", pb::ProviderTransport::Api),
        ],
        ..Default::default()
    });

    // 1. `/account login` without args opens a picker listing only web providers,
    //    with the currently active web account pre-selected.
    state.composer.editor.set("/account login".into());
    assert!(!state.submit(&mut tx));
    assert!(
        rx.try_recv().is_err(),
        "picker must open before triggering login"
    );
    let menu = state.picker().expect("web provider login picker must open");
    assert!(menu.title.contains("Login · choose web provider"));
    assert_eq!(menu.items.len(), 3);
    assert_eq!(menu.selected, 0);
    assert!(menu.items[0].label.contains("Gemini Web (gemini-web)"));
    assert!(menu.items[1]
        .label
        .contains("Claude Web (claude-web) · setup & sign in"));
    assert!(menu.items[2]
        .label
        .contains("ChatGPT Web (chatgpt-web) · setup & sign in"));
    assert!(!menu.items.iter().any(|c| c.label.contains("openai-api")));

    // 2. Selecting an unconfigured web provider (`claude-web`) runs SetupProvider with open_login=true.
    state.picker_mut().unwrap().selected = 1;
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::SetupProvider {
            provider_id,
            provider_name,
            open_login: true,
        } if provider_id == "claude-web" && provider_name == "Claude Web"
    ));

    // 2b. `/provider chatgpt-web` when `allow_anonymous: true` skips forced login (`open_login: false`).
    state.activity = Activity::Idle;
    state.daemon.status.as_mut().unwrap().providers[2].allow_anonymous = true;
    state.composer.editor.set("/provider chatgpt-web".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::SetupProvider {
            provider_id,
            open_login: false,
            ..
        } if provider_id == "chatgpt-web"
    ));

    // 3. Re-opening and confirming index 0 (`gemini-web`) triggers OpenAccountLogin.
    state.activity = Activity::Idle;
    state.composer.editor.set("/account login".into());
    assert!(!state.submit(&mut tx));
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::OpenAccountLogin { account_id } if account_id == "gemini"
    ));

    // 4. `/account login chatgpt-web` sets up and logs into that web provider directly.
    state
        .composer
        .editor
        .set("/account login chatgpt-web".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::SetupProvider { provider_id, .. } if provider_id == "chatgpt-web"
    ));

    // 5. `/account login openai-api` refuses browser login for API providers cleanly.
    state.activity = Activity::Idle;
    state
        .composer
        .editor
        .set("/account login openai-api".into());
    assert!(!state.submit(&mut tx));
    assert!(rx.try_recv().is_err());
    assert!(state
        .logs()
        .contains("is an API provider (uses API key, not browser login)"));
}

#[test]
fn remove_account_fallback_skips_duplicate_refresh_only_when_switch_emits_set_active() {
    let (mut tx, rx) = mpsc::sync_channel(8);

    // 1. Valid remaining account: switch emits SetActiveAccount (+ silent history probe)
    //    and omits redundant RefreshStatus (SetActiveAccount response refreshes status).
    let mut state = State::new(PromptOptions {
        account: "acct-1".into(),
        provider: Some("gemini-web".into()),
        ..Default::default()
    });
    state.daemon.status = Some(pb::HostStatus {
        active_account_id: Some("acct-1".into()),
        providers: vec![pb_provider(
            "gemini-web",
            "Gemini Web",
            pb::ProviderTransport::Web,
        )],
        accounts: vec![
            pb_account("acct-1", "gemini-web", "ready"),
            pb_account("acct-2", "gemini-web", "ready"),
        ],
        ..Default::default()
    });
    state.update(
        Update::rpc(
            RpcTag::RemoveAccount("acct-1".into()),
            Ok(RpcResponse::DeleteAccount(pb::Empty {})),
        ),
        &mut tx,
    );
    assert_eq!(state.session.options.account, "acct-2");
    let mut cmds = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        cmds.push(unwrap_rpc(cmd).0);
    }
    assert!(cmds
        .iter()
        .any(|t| matches!(t, RpcTag::SetActiveAccount(id) if id == "acct-2")));
    assert!(
        !cmds.iter().any(|t| matches!(t, RpcTag::RefreshStatus)),
        "should not send duplicate RefreshStatus when SetActiveAccount was queued: {cmds:?}"
    );

    // 2. Remaining account has an unregistered provider: switch aborts without queuing
    //    SetActiveAccount, so RemoveAccount MUST still queue RefreshStatus.
    let mut state2 = State::new(PromptOptions {
        account: "acct-1".into(),
        provider: Some("gemini-web".into()),
        ..Default::default()
    });
    state2.daemon.status = Some(pb::HostStatus {
        active_account_id: Some("acct-1".into()),
        providers: vec![pb_provider(
            "gemini-web",
            "Gemini Web",
            pb::ProviderTransport::Web,
        )],
        accounts: vec![
            pb_account("acct-1", "gemini-web", "ready"),
            pb_account("orphan", "unregistered-prov", "ready"),
        ],
        ..Default::default()
    });
    state2.update(
        Update::rpc(
            RpcTag::RemoveAccount("acct-1".into()),
            Ok(RpcResponse::DeleteAccount(pb::Empty {})),
        ),
        &mut tx,
    );
    assert_eq!(state2.session.options.account, "acct-1");
    let mut cmds2 = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        cmds2.push(unwrap_rpc(cmd).0);
    }
    assert!(!cmds2
        .iter()
        .any(|t| matches!(t, RpcTag::SetActiveAccount(_))));
    assert!(
        cmds2.iter().any(|t| matches!(t, RpcTag::RefreshStatus)),
        "must still emit RefreshStatus when fallback switch aborted: {cmds2:?}"
    );
}
