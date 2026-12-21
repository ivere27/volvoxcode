use super::*;

#[test]
fn cache_runtime_commands_preview_prune_and_preserve_active_work_state() {
    let mut state = State::new(PromptOptions::default());
    let (mut tx, rx) = mpsc::sync_channel(8);
    for (input, prune, dry_run, days) in [
        ("/cache", false, false, 7),
        ("/cache prune --dry-run", true, true, 7),
        ("/cache prune 14", true, false, 14),
    ] {
        state.composer.editor.set(input.into());
        state.submit(&mut tx);
        let (RpcTag::Cache(options), RpcRequest::ManageCache(req)) =
            unwrap_rpc(rx.try_recv().unwrap())
        else {
            panic!("expected cache request");
        };
        assert_eq!(
            (options.prune, options.dry_run, options.days),
            (prune, dry_run, days)
        );
        assert_eq!((req.prune, req.dry_run, req.days), (prune, dry_run, days));
    }
    state.composer.editor.set("/cache prune 0".into());
    state.submit(&mut tx);
    assert!(rx.try_recv().is_err());
    apply(
        &mut state,
        Update::Started {
            id: "active-run".into(),
            conversation_id: "active-run".into(),
        },
    );
    let activity = state.activity.clone();
    state.composer.editor.set("keep this draft".into());
    let cache_opts = crate::store::cache::Options {
        prune: true,
        dry_run: true,
        ..Default::default()
    };
    apply(
        &mut state,
        Update::rpc(
            RpcTag::Cache(cache_opts),
            Ok(RpcResponse::ManageCache(pb::CacheReport {
                stores: vec![
                    pb::CacheStoreReport {
                        role: "workspace".into(),
                        stats: Some(pb::CacheStats {
                            busy: true,
                            reclaimable_bytes: 4096,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    pb::CacheStoreReport {
                        role: "provider".into(),
                        error: "connection unavailable".into(),
                        ..Default::default()
                    },
                ],
            })),
        ),
    );
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::Cache(cache_opts),
            result: Err("storage unavailable".into()),
        },
    );
    assert_eq!(state.turn.active.as_deref(), Some("active-run"));
    assert_eq!(state.activity, activity);
    assert_eq!(state.composer.editor.text, "keep this draft");
    let logs = state.logs();
    assert!(logs.contains("Preview only"));
    assert!(logs.contains("attachment deletion deferred"));
    assert!(logs.contains("provider: unavailable / incomplete"));
}

#[test]
fn copy_tracks_assistant_source_and_does_not_copy_status_or_tool_output() {
    let mut state = State::new(PromptOptions::default());
    let (mut tx, rx) = mpsc::sync_channel(4);
    state.composer.editor.set("/copy".into());
    state.submit(&mut tx);
    assert!(state.logs().contains("No assistant response to copy yet."));
    assert!(rx.try_recv().is_err());
    let source = "**Keep Markdown**\n\n| A | B |\n| - | - |\n| \u{754c}\u{8a9e} | 42 |\n";
    apply(&mut state, pb_finished("completed", source));
    assert_eq!(state.turn.copy_response, source);
    state.log("an unrelated status message");
    apply(
        &mut state,
        Update::Started {
            id: "next-turn".into(),
            conversation_id: "next-turn".into(),
        },
    );
    assert_eq!(state.turn.copy_response, source);
    apply(
        &mut state,
        ev_assistant_msg(
            1,
            "next-turn",
            "**Working**\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{}}]}\n```\n",
        ),
    );
    assert_eq!(state.turn.copy_response, "**Working**\n");
    state.turn.active = None;
    state.composer.editor.set("/new".into());
    state.submit(&mut tx);
    assert!(state.turn.copy_response.is_empty());
}

#[test]
fn load_replays_multiturn_transcript_and_separates_conversation_from_active_turn() {
    let mut state = State::new(PromptOptions::default());
    let text_part = |s: &str| pb::ContentPart {
        kind: Some(pb::content_part::Kind::Text(s.into())),
    };
    let session = pb::Session {
        id: "conv-multi".into(),
        workspace_id: "ws_1".into(),
        title: "first prompt".into(),
        status: pb::SessionStatus::Running as i32,
        isolation: pb::SessionIsolation::SharedDir as i32,
        profile_id: "coding".into(),
        model: Some(pb::ModelSelection {
            account_id: "default".into(),
            model: None,
            thinking: None,
        }),
        policy_override: None,
        active_run_id: Some("run-2".into()),
        worktree_path: None,
        worktree_branch: None,
        last_seq: 3,
        pending_interactions: 0,
        created_at_ms: 10,
        updated_at_ms: 20,
        temporary: false,
    };
    // Intentionally pass out-of-order seqs to confirm chronological sorting.
    let items = vec![
        pb::TimelineItem {
            id: "ti-3".into(),
            session_id: "conv-multi".into(),
            seq: 3,
            run_id: Some("run-2".into()),
            created_at_ms: 20,
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: None,
                parts: vec![text_part("second prompt")],
                steered: false,
            })),
        },
        pb::TimelineItem {
            id: "ti-1".into(),
            session_id: "conv-multi".into(),
            seq: 1,
            run_id: Some("run-1".into()),
            created_at_ms: 10,
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: None,
                parts: vec![text_part("first prompt")],
                steered: false,
            })),
        },
        pb::TimelineItem {
            id: "ti-2".into(),
            session_id: "conv-multi".into(),
            seq: 2,
            run_id: Some("run-1".into()),
            created_at_ms: 11,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![text_part("first answer")],
                    model: None,
                    usage: None,
                    timing: None,
                    files_changed: vec![],
                },
            )),
        },
    ];
    let restored = crate::session_restore::reconstruct_session(
        session,
        items,
        PromptOptions::default().workspace,
        "default",
        false,
    );
    apply(&mut state, Update::Loaded(Box::new(restored)));

    assert_eq!(state.session.conversation_id.as_deref(), Some("conv-multi"));
    // Active handle must be the session ID (`conv-multi`) so CancelRun/Steer target the session.
    assert_eq!(state.turn.active.as_deref(), Some("conv-multi"));
    assert_eq!(state.activity, Activity::Running);
    assert_eq!(state.turn.copy_response, "first answer");
    let logs = state.logs();
    assert!(logs.contains("Resumed conv-multi · running · 2 turns"));
    let pos1 = logs.find("first prompt").expect("turn 1 prompt rendered");
    let pos2 = logs.find("second prompt").expect("turn 2 prompt rendered");
    assert!(pos1 < pos2, "turns must render in chronological order");
}

#[test]
fn history_cleanup_polls_announce_progress_once_and_keep_historical_results_quiet() {
    let mut state = State::new(PromptOptions::default());
    let status = |phase: &str, deleted: u32, updated: i64| pb::WebHistoryCleanupStatus {
        account_id: "default".into(),
        state: phase.into(),
        deleted,
        error: String::new(),
        started_at: 1,
        updated_at: updated,
    };
    state.notice_web_history(status("completed", 4, 1), false);
    assert!(state.logs().is_empty());
    state.notice_web_history(status("completed", 4, 2), false);
    assert!(state.logs().is_empty());
    state.notice_web_history(status("pending", 0, 3), true);
    assert!(state.logs().contains("pending"));
    assert!(state.status_text(120).contains("History:0 deleted"));
    state.notice_web_history(status("running", 2, 4), false);
    assert!(state.logs().contains("running · 2 chats deleted"));
    let logs = state.logs();
    state.notice_web_history(status("running", 2, 5), false);
    assert_eq!(state.logs(), logs);
    state.notice_web_history(status("completed", 4, 6), false);
    assert!(state.logs().contains("completed · 4 chats deleted"));
    assert!(!state.status_text(120).contains("History:"));
}

#[test]
fn cleanup_notifications_use_a_baseline_and_show_pending_and_failures() {
    let mut state = State::new(PromptOptions::default());
    let status = |pending: u32, completed: u32, failed: u32, error: &str| pb::HostStatus {
        chat_cleanup: Some(pb::ChatCleanupStatus {
            pending,
            running: 0,
            completed,
            failed,
            unmapped: 0,
            last_error: error.into(),
        }),
        ..Default::default()
    };
    apply(&mut state, Update::Status(status(0, 7, 0, "")));
    assert!(!state.logs().contains("Web chat cleanup"));
    apply(&mut state, Update::Status(status(1, 7, 0, "")));
    assert!(state.logs().contains("1 queued"));
    assert!(state.status_text(120).contains("Cleanup:1"));
    let prior_logs = state.logs();
    apply(&mut state, Update::Status(status(1, 7, 0, "")));
    assert_eq!(state.logs(), prior_logs);
    apply(&mut state, Update::Status(status(0, 8, 0, "")));
    assert!(state.logs().contains("8 completed"));
    assert!(!state.status_text(120).contains("Cleanup:"));
    apply(
        &mut state,
        Update::Status(status(0, 8, 1, "Sign in required")),
    );
    assert!(state.status_text(120).contains("Cleanup:!1"));
    assert!(state
        .turn
        .resume_notice
        .as_deref()
        .unwrap()
        .contains("Sign in required"));
    let details = state.chat_cleanup_details().unwrap();
    assert!(details.contains("1 failed"));
    assert!(details.contains("Latest cleanup issue: Sign in required"));
    apply(
        &mut state,
        Update::Status(status(1, 8, 1, "Sign in required")),
    );
    assert!(state
        .turn
        .resume_notice
        .as_deref()
        .unwrap()
        .starts_with("Web chat cleanup: 1 queued"));
}

#[test]
fn daemon_connection_status_reports_active_remote_and_preserves_context_when_disconnected() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let status = pb::HostStatus {
        server_id: "workspace_fixture".into(),
        accounts: vec![pb_account("default", "", "ready")],
        provider_connection: Some(pb::ProviderConnection {
            transport: "grpc".into(),
            endpoint: "https://browser.example:50051".into(),
            server_id: "browser_fixture".into(),
            connected: true,
            error: String::new(),
            ..Default::default()
        }),
        ..Default::default()
    };
    apply(&mut state, Update::Status(status.clone()));
    assert!(state
        .logs()
        .contains("Daemon: remote https://browser.example:50051 · connected"));
    let remote_footer = state.status_text(100);
    assert!(remote_footer.ends_with("remote(browser.example:50051)"));
    assert_eq!(
        unicode_width::UnicodeWidthStr::width(remote_footer.as_str()),
        100
    );
    let remote_spans = state.status_spans(100);
    assert_eq!(remote_spans.last().unwrap().1, markdown::Face::MUTED);
    let (mut tx, rx) = mpsc::sync_channel(4);
    state.composer.editor.set("/status".into());
    state.submit(&mut tx);
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (RpcTag::StatusReport, RpcRequest::GetStatus(_))
    ));
    apply(
        &mut state,
        Update::rpc(
            RpcTag::StatusReport,
            Ok(RpcResponse::GetStatus(status.clone())),
        ),
    );
    assert!(state.logs().contains("Daemon server: browser_fixture"));
    assert!(state.logs().contains("Workspace server: workspace_fixture"));
    assert!(!state.logs().contains("synthetic-secret"));
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::Rpc {
            tag: RpcTag::WebHistoryStatus { account_id, announce: true, report_error: true },
            ..
        } if account_id == "default"
    ));
    assert!(rx.try_recv().is_err());

    state.composer.editor.set("unfinished work".into());
    apply(&mut state, Update::StatusDisconnected);
    let offline_footer = state.status_text(100);
    assert!(offline_footer.ends_with("remote/offline(browser.example:50051)"));
    assert_eq!(
        unicode_width::UnicodeWidthStr::width(offline_footer.as_str()),
        100
    );
    assert_eq!(
        state.status_spans(100).last().unwrap().1,
        markdown::Face::DANGER_BOLD
    );
    let details = state.daemon_details();
    assert!(details.contains("https://browser.example:50051 · disconnected"));
    assert!(details.contains("Daemon server: browser_fixture"));
    assert!(details.contains("vxc connect status"));
    assert_eq!(state.composer.editor.text, "unfinished work");
    let logged = state.logs();
    apply(&mut state, Update::StatusDisconnected);
    assert_eq!(
        state.logs(),
        logged,
        "status polling must not repeat the same notice"
    );
    apply(&mut state, Update::Status(status));
    assert_eq!(state.daemon_label(), "remote");
    assert!(!state
        .daemon_details()
        .contains("Workspace status is unavailable"));
}

#[test]
fn footer_right_aligns_daemon_ip_port_and_turns_red_when_disconnected() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        workspace: "/tmp/project".into(),
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "ready")],
            provider_connection: Some(pb::ProviderConnection {
                transport: "grpc".into(),
                endpoint: "https://192.168.1.10:50051".into(),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    let connected = state.status_text(110);
    assert!(connected.ends_with("  remote(192.168.1.10:50051)"));
    assert_eq!(
        unicode_width::UnicodeWidthStr::width(connected.as_str()),
        110
    );
    assert_eq!(
        state.status_spans(110).last().unwrap().1,
        markdown::Face::MUTED
    );

    // Remote daemon offline while workspace daemon is still reachable -> red at bottom-right.
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "ready")],
            provider_connection: Some(pb::ProviderConnection {
                transport: "grpc".into(),
                endpoint: "https://192.168.1.10:50051".into(),
                connected: false,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    let remote_down = state.status_text(110);
    assert!(remote_down.ends_with("  remote/offline(192.168.1.10:50051)"));
    assert_eq!(
        state.status_spans(110).last().unwrap().1,
        markdown::Face::DANGER_BOLD
    );

    let mut out = Vec::new();
    state.render_frame(&mut out, 110, 26).expect("render_frame");
    let rendered = String::from_utf8_lossy(&out);
    let footer_pos = rendered.find("\x1b[26;1H").expect("footer row");
    let footer_ansi = &rendered[footer_pos..];
    let danger_fg = format!(
        "{}",
        crossterm::style::SetForegroundColor(state.theme.danger)
    );
    assert!(
        footer_ansi.contains(&danger_fg),
        "disconnected daemon badge must use theme danger color"
    );
    assert!(footer_ansi.contains("remote/offline(192.168.1.10:50051)"));

    // IPv6 endpoint and local disconnect also align right and use danger color.
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            provider_connection: Some(pb::ProviderConnection {
                transport: "grpc".into(),
                endpoint: "https://[::1]:50051".into(),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    assert!(state.status_text(110).ends_with("  remote([::1]:50051)"));

    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            provider_connection: Some(pb::ProviderConnection {
                transport: "local".into(),
                endpoint: String::new(),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    assert!(state.status_text(110).ends_with("  local"));
    assert_eq!(
        state.status_spans(110).last().unwrap().1,
        markdown::Face::MUTED
    );
    apply(&mut state, Update::StatusDisconnected);
    assert!(state.status_text(110).ends_with("  local/offline"));
    assert_eq!(
        state.status_spans(110).last().unwrap().1,
        markdown::Face::DANGER_BOLD
    );

    // Long quota notice stays untruncated on very narrow terminals (e.g. 48 cols / safe_w=47).
    apply_web_usage(
        &mut state,
        "default",
        "",
        &[
            ("Current usage", 25.0, "Resets at 5:41 AM"),
            ("Weekly limit", 0.0, "Resets Nov 20 at 3:41 PM"),
        ],
    );
    assert!(state
        .status_text(47)
        .starts_with("Left:≈75% @5:41am Wk:≈100% @Nov 20 3:41pm"));
    // When right-aligned daemon badge is omitted on narrow terminals, remaining space renders left items.
    let narrow_52 = state.status_text(52);
    assert!(narrow_52.starts_with("Left:≈75% @5:41am Wk:≈100% @Nov 20 3:41pm · "));
    assert_eq!(
        unicode_width::UnicodeWidthStr::width(narrow_52.as_str()),
        52
    );
}

#[test]
fn daemon_startup_log_includes_four_tls_fingerprint_emojis_while_footer_stays_plain() {
    let mut state = State::new(PromptOptions::default());
    let pin = crate::domain::digest(b"abc");
    state.daemon.remote_tls_pin = Some(pin);
    state.daemon.remote_tls_endpoint = Some("https://example.com:50051".into());
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "ready")],
            provider_connection: Some(pb::ProviderConnection {
                transport: "grpc".into(),
                endpoint: "https://example.com:50051/".into(),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    assert!(state
        .logs()
        .contains("Daemon: remote https://example.com:50051/ (🦍🐆🦇🐪) · connected"));
    let footer = state.status_text(110);
    assert!(footer.ends_with("  remote(example.com:50051)"));
    assert!(!footer.contains("🦍"));

    apply(&mut state, Update::StatusDisconnected);
    assert!(state
        .logs()
        .contains("Daemon: remote https://example.com:50051/ (🦍🐆🦇🐪) · disconnected"));

    // Missing reported endpoint must not match saved TLS pin.
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            provider_connection: Some(pb::ProviderConnection {
                transport: "grpc".into(),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    assert_eq!(state.daemon_tls_emoji(), None);
}

#[test]
fn local_runtime_is_distinguished_from_hosts_without_connection_metadata() {
    let mut state = State::new(PromptOptions::default());
    assert_eq!(state.daemon_label(), "checking");
    {
        let transport = "local";
        apply(
            &mut state,
            Update::Status(pb::HostStatus {
                provider_connection: Some(pb::ProviderConnection {
                    transport: transport.into(),
                    endpoint: String::new(),
                    server_id: "local_browser".into(),
                    connected: true,
                    error: String::new(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        );
        assert_eq!(state.daemon_label(), "local");
        assert_eq!(state.daemon_summary(), "Runtime: local");
        assert!(state
            .daemon_details()
            .contains(&format!("Daemon transport: {transport}")));
    }
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            server_id: "older_workspace".into(),
            ..Default::default()
        }),
    );
    assert_eq!(state.daemon_label(), "unknown");
    assert!(!state.daemon_summary().contains("connected"));
    apply(&mut state, Update::StatusDisconnected);
    assert_eq!(state.daemon_label(), "offline");
}

#[test]
fn runtime_health_separates_ipc_from_browser_and_marks_old_data() {
    let mut state = State::new(PromptOptions::default());
    let status = pb::HostStatus {
        runtime: Some(pb::RuntimeStatus {
            pid: 4321,
            version: "fixture".into(),
            automatic: true,
            transport: "unix".into(),
            endpoint: "/tmp/fixture.sock".into(),
            uptime_ms: 65000,
            connected_clients: 2,
            stopping: false,
        }),
        active_runs: 3,
        usage: Some(pb::Usage {
            queued: 1,
            running: 2,
            ..Default::default()
        }),
        provider_connection: Some(pb::ProviderConnection {
            transport: "grpc".into(),
            endpoint: "https://browser.example:50051".into(),
            connected: false,
            error: "Browser daemon connection failed".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    apply(
        &mut state,
        Update::rpc(
            RpcTag::StatusReport,
            Ok(RpcResponse::GetStatus(status.clone())),
        ),
    );
    let details = state.runtime_details();
    assert!(details.contains("Local daemon: responding"));
    assert!(details.contains("PID: 4321"));
    assert!(details.contains("automatic; exits after last client"));
    assert!(details.contains("Uptime: 0h 01m 05s"));
    assert!(details.contains("Connected clients: 2 (includes this TUI)"));
    assert!(details.contains("Workspace jobs: 3 agents, 1 queued turns, 2 running turns"));
    assert_eq!(state.daemon_label(), "remote/offline");
    assert!(!state.logs().contains("never-print-this"));

    state.daemon.last_status_at = Some(Instant::now() - Duration::from_secs(8));
    assert!(state
        .runtime_details()
        .contains("Local daemon: status is stale"));
    assert!(state.runtime_details().contains("last known values"));

    // With global_stream connected (45s idle healthcheck), an 8s-old reply is healthy,
    // while a >60s reply is marked stale.
    apply(&mut state, Update::GlobalStreamConnected(true));
    assert!(state.runtime_details().contains("Local daemon: responding"));
    state.daemon.last_status_at = Some(Instant::now() - Duration::from_secs(65));
    assert!(state
        .runtime_details()
        .contains("Local daemon: status is stale"));
    apply(&mut state, Update::GlobalStreamConnected(false));
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::StatusReport,
            result: Err("disconnected".into()),
        },
    );
    assert!(state
        .runtime_details()
        .contains("Local daemon: disconnected"));
    assert!(state.runtime_details().contains("PID: 4321"));
    apply(
        &mut state,
        Update::rpc(RpcTag::StatusReport, Ok(RpcResponse::GetStatus(status))),
    );
    assert!(state.runtime_details().contains("Local daemon: responding"));
    assert!(!state.runtime_details().contains("last known values"));
}

#[test]
fn background_web_history_poll_errors_log_when_reported_and_silent_probes_stay_quiet() {
    let mut state = State::new(PromptOptions::default());

    // Silent startup/switch probe errors stay quiet and do not mark dirty.
    assert!(!apply(
        &mut state,
        Update::rpc(
            RpcTag::WebHistoryStatus {
                account_id: "default".into(),
                announce: false,
                report_error: false,
            },
            Err("initial probe timeout".into()),
        ),
    ));
    assert!(!state.logs().contains("initial probe timeout"));

    // Background polling errors during active cleanup (`announce: false, report_error: true`)
    // MUST surface to the user instead of being silently dropped.
    assert!(apply(
        &mut state,
        Update::rpc(
            RpcTag::WebHistoryStatus {
                account_id: "default".into(),
                announce: false,
                report_error: true,
            },
            Err("poll failed: browser disconnected".into()),
        ),
    ));
    assert!(state
        .logs()
        .contains("Could not check Gemini history cleanup: poll failed: browser disconnected"));
}

#[test]
fn human_verification_keeps_draft_and_requires_explicit_resubmission() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(4);
    state.composer.editor.set("Finish the task".into());
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "awaiting_human")],
            ..Default::default()
        }),
    );
    assert!(!state.submit(&mut tx));
    assert_eq!(state.composer.editor.text, "Finish the task");
    assert!(rx.try_recv().is_err());
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "ready")],
            ..Default::default()
        }),
    );
    assert!(
        rx.try_recv().is_err(),
        "verification must not replay the draft"
    );
    assert!(state.logs().contains("resume explicitly"));
}

#[test]
fn failed_command_delivery_cleans_up_temp_files() {
    let patch_dir =
        std::env::temp_dir().join(format!("volvoxcode-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&patch_dir).unwrap();
    let patch_file = patch_dir.join("test.patch");
    std::fs::write(&patch_file, "diff").unwrap();

    let (mut tx, rx) = mpsc::sync_channel::<Command>(0);
    drop(rx); // Disconnected

    let cmd = Command::Steer {
        id: "test-id".into(),
        message: "test".into(),
        attachments: vec![crate::input::AttachmentSource::TempFile {
            path: patch_file.clone(),
            name: "test.patch".into(),
            mime: Some("text/plain"),
            cleanup_dir: Some(patch_dir.clone()),
        }],
        account: "default".into(),
        policy: crate::agent::sandbox::ExecutionPolicy::default_coding(),
        seq: 1,
    };
    assert!(patch_file.exists());
    let res = tx.send_command(cmd);
    assert!(res.is_err());
    assert!(!patch_file.exists());
    assert!(!patch_dir.exists());
}

#[test]
fn system_and_command_messages_render_with_theme_faces() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    state.theme = theme::find("nord").unwrap();
    let (mut tx, _) = mpsc::sync_channel(4);
    state.composer.editor.set("/help".into());
    state.submit(&mut tx);
    state.composer.editor.set("/status".into());
    state.submit(&mut tx);
    state.error("file_name_with_underscores failed");

    let rendered = state.transcript_lines(100);
    let mut bytes = Vec::new();
    for line in &rendered {
        markdown::write_line(&mut bytes, line, &state.theme).unwrap();
        bytes.push(b'\n');
    }
    let output = String::from_utf8(bytes).unwrap();
    // Nord background (46,52,64), accent (136,192,208), highlight (163,190,140),
    // danger (191,97,106), muted (216,222,233), text (236,239,244)
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetBackgroundColor(crossterm::style::Color::Rgb {
            r: 46,
            g: 52,
            b: 64
        })
    )));
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 136,
            g: 192,
            b: 208
        })
    )));
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 163,
            g: 190,
            b: 140
        })
    )));
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 191,
            g: 97,
            b: 106
        })
    )));
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 216,
            g: 222,
            b: 233
        })
    )));
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 236,
            g: 239,
            b: 244
        })
    )));
    assert!(output.contains("Commands"));
    assert!(output.contains("/help"));
    assert!(output.contains("Conversation: new"));
    assert!(output.contains("file_name_with_underscores failed"));

    // Verify a single /status and status_spans line uses multiple theme colors while preserving exact text
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "ready")],
            ..Default::default()
        }),
    );
    state.composer.editor.set("open @README.md".into());
    state.submit(&mut tx);
    let status_parts = state.status_spans(110);
    let joined_status: String = status_parts.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(joined_status, state.status_text(110));
    let status_refs: Vec<(&str, markdown::Face)> =
        status_parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
    let status_line = &markdown::spans(&status_refs, 110)[0];
    let mut status_bytes = Vec::new();
    markdown::write_line(&mut status_bytes, status_line, &state.theme).unwrap();
    let status_output = String::from_utf8(status_bytes).unwrap();
    assert!(status_output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 136,
            g: 192,
            b: 208
        })
    )));
    assert!(status_output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 163,
            g: 190,
            b: 140
        })
    )));
    assert!(status_output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 216,
            g: 222,
            b: 233
        })
    )));
}

#[test]
fn human_action_guide_highlights_commands_and_steps_with_theme_colors() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    state.theme = theme::find("nord").unwrap();
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "awaiting_human")],
            ..Default::default()
        }),
    );
    state.composer.editor.set("resume prompt".into());
    let (mut tx, _) = mpsc::sync_channel(4);
    state.submit(&mut tx);
    state.log_human_action_guide(true, Some(false), false);

    let rendered = state.transcript_lines(120);
    let mut bytes = Vec::new();
    for line in &rendered {
        markdown::write_line(&mut bytes, line, &state.theme).unwrap();
        bytes.push(b'\n');
    }
    let output = String::from_utf8(bytes).unwrap();
    // Danger red headline, highlight green badges/steps, accent cyan commands
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 191,
            g: 97,
            b: 106
        })
    )));
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 163,
            g: 190,
            b: 140
        })
    )));
    assert!(output.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 136,
            g: 192,
            b: 208
        })
    )));
    assert!(output.contains("Human verification (CAPTCHA) required"));
    assert!(output.contains("Draft kept"));
    assert!(output.contains("/account view"));
    assert!(output.contains("/account refresh"));
    assert!(output.contains("/account hide"));
    assert!(output.contains("/account login"));
    assert!(output.contains("Google sign-in required"));
}

#[test]
fn startup_banner_displays_version_commit_head_and_logo() {
    let mut state = State::new(PromptOptions {
        workspace: std::path::PathBuf::from("/tmp/fixture-proj"),
        account: "default".into(),
        ..Default::default()
    });
    state.log_startup_banner();

    let expected_version = crate::build_info::display_version();
    assert!(!expected_version.is_empty());
    let commit = crate::build_info::commit_head().expect("git HEAD short hash in repo");
    let sha = commit.strip_suffix("-dirty").unwrap_or(&commit);
    assert_eq!(sha.len(), 7);
    assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));

    let mut frame = Vec::new();
    state.render_frame(&mut frame, 100, 24).unwrap();
    let rendered = String::from_utf8(frame).unwrap();
    let sample_logo_text = crate::tui::logo::LOGO_ROWS
        .iter()
        .flat_map(|row| row.iter())
        .find(|span| !span.text.trim().is_empty())
        .expect("non-empty logo span")
        .text;
    assert!(rendered.contains(sample_logo_text));
    assert!(rendered.contains(&expected_version));
    assert!(rendered.contains(&format!("({commit})")));
    assert!(rendered.contains("Gemini Web · default"));
    assert!(rendered.contains("/tmp/fixture-proj"));
}

#[test]
fn render_frame_footer_renders_without_bottom_right_cell_overflow() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    state.render_frame(&mut out, 80, 26).expect("render_frame");
    let rendered = String::from_utf8_lossy(&out);

    // 1. ClearType::UntilNewLine (ESC[K or ESC[0K) must be emitted to clear
    //    the trailing cell(s) cleanly without causing autowrap scrolling.
    assert!(
        rendered.contains("\x1b[K") || rendered.contains("\x1b[0K"),
        "expected ClearType::UntilNewLine escape sequence in rendered output"
    );

    // 2. Locate footer output starting at MoveTo(0, 25), which is 1-based ESC[26;1H.
    let footer_pos = rendered
        .find("\x1b[26;1H")
        .expect("footer cursor position ESC[26;1H");
    let footer_output = &rendered[footer_pos..];

    // Ensure footer contains the Clear(UntilNewLine) sequence to pad the row end.
    assert!(
        footer_output.contains("\x1b[K") || footer_output.contains("\x1b[0K"),
        "footer must use ClearType::UntilNewLine"
    );

    // Strip ANSI escape sequences from footer output to verify visible character count.
    // The bottom row (safe_w = 79) must never print into column 80.
    let mut in_escape = false;
    let mut printable = String::new();
    for ch in footer_output.chars() {
        if ch == '\x1b' {
            in_escape = true;
        } else if in_escape {
            if ch.is_ascii_alphabetic() {
                in_escape = false;
            }
        } else {
            printable.push(ch);
        }
    }
    assert!(
        unicode_width::UnicodeWidthStr::width(printable.as_str()) < 80,
        "footer printable width must be strictly less than 80 columns, got: {}",
        unicode_width::UnicodeWidthStr::width(printable.as_str())
    );
}

#[test]
fn status_update_skips_redraw_when_only_runtime_uptime_changes() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let base_status = |uptime_ms: u64, account_state: &str| pb::HostStatus {
        runtime: Some(pb::RuntimeStatus {
            uptime_ms,
            ..Default::default()
        }),
        provider_connection: Some(pb::ProviderConnection {
            connected: true,
            transport: "local".into(),
            ..Default::default()
        }),
        accounts: vec![pb_account("default", "gemini-web", account_state)],
        ..Default::default()
    };

    assert!(apply(
        &mut state,
        Update::Status(base_status(1000, "ready"))
    ));
    assert!(!apply(
        &mut state,
        Update::Status(base_status(2000, "ready"))
    ));
    assert!(apply(&mut state, Update::Status(base_status(3000, "busy"))));

    assert!(apply(&mut state, Update::StatusDisconnected));
    assert!(!apply(&mut state, Update::StatusDisconnected));
    assert!(apply(&mut state, Update::Status(base_status(4000, "busy"))));
}

#[test]
fn cancelled_run_stream_shrink_clears_deficit_and_stays_in_live_tail() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=36 {
        state.log(&format!("entry-{i:02}"));
    }
    apply(
        &mut state,
        Update::Started {
            id: "run-cancel".into(),
            conversation_id: "run-cancel".into(),
        },
    );
    let long_stream = (1..=20)
        .map(|i| format!("stream-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    apply(&mut state, ev_text_delta(1, "run-cancel", &long_stream));
    state.render_frame(&mut out, 80, 16).expect("stream render");

    // User scrolls up slightly (< stream length).
    state.scroll_transcript(true, 2, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("scrolled render");
    assert_eq!(state.scroll.offset, 2);

    // Run is cancelled with no final_response: stream clears and only short status lines remain.
    apply(
        &mut state,
        Update::Finished(TurnFinished {
            id: "run-cancel".into(),
            state: "cancelled".into(),
            ..Default::default()
        }),
    );
    state
        .render_frame(&mut out, 80, 16)
        .expect("cancelled render");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);
    assert_eq!(state.scroll.anchor_deficit, None);
    assert!(!state.scroll.has_unread_below);
    assert!(state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .is_none());

    // Subsequent logs (e.g. /status or /help) must NOT pop scroll > 0 from a stale deficit.
    for i in 1..=25 {
        state.log(&format!("later-output-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("later render");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);
    assert!(!state.scroll.has_unread_below);
}

#[test]
fn steady_state_repaint_avoids_full_screen_clear_and_clears_only_on_resize() {
    let mut state = State::new(PromptOptions::default());
    state.log("initial line");

    let mut frame1 = Vec::new();
    state.render_frame(&mut frame1, 100, 24).unwrap();
    let s1 = String::from_utf8(frame1).unwrap();
    assert!(
        s1.contains("\x1b[1;1H\x1b[J"),
        "initial frame must perform initial screen clear"
    );

    // Steady-state repaint at same dimensions must NOT emit `\x1b[J` (eliminates flicker).
    state.log("second line");
    let mut frame2 = Vec::new();
    state.render_frame(&mut frame2, 100, 24).unwrap();
    let s2 = String::from_utf8(frame2).unwrap();
    assert!(
        !s2.contains("\x1b[J") && !s2.contains("\x1b[2J"),
        "steady-state repaint must update rows in place without full-screen clear"
    );
    assert!(
        s2.contains("second line"),
        "steady-state cell diff must emit the newly added line"
    );
    let grid_after = state.frame.renderer.grid_text();
    assert!(grid_after.contains("initial line"));
    assert!(grid_after.contains("second line"));

    // Resizing terminal dimensions triggers clean full-screen clear once.
    let mut frame3 = Vec::new();
    state.render_frame(&mut frame3, 120, 30).unwrap();
    let s3 = String::from_utf8(frame3).unwrap();
    assert!(
        s3.contains("\x1b[1;1H\x1b[J"),
        "terminal resize must perform full-screen clear"
    );
}

#[test]
fn startup_banner_with_notice_renders_spacing_and_none_noop() {
    let make_state = || {
        State::new(PromptOptions {
            workspace: std::path::PathBuf::from("/tmp/fixture-proj"),
            account: "default".into(),
            ..Default::default()
        })
    };

    let mut baseline = make_state();
    baseline.log_startup_banner_with_notice(None);
    let base_logs = baseline.logs();
    let base_lines: Vec<&str> = base_logs.split('\n').collect();
    // Leading empty line, 5 banner rows (row0..row4), trailing empty line, plus final '\n'.
    assert_eq!(base_lines.len(), 8);
    assert_eq!(base_lines[0], "");
    assert_eq!(base_lines[4], "/tmp/fixture-proj");
    assert_eq!(base_lines[5], "");
    assert_eq!(base_lines[6], "");
    assert_eq!(base_lines[7], "");
    let base_rendered_80 = baseline.transcript_lines(80).to_vec();
    assert_eq!(base_rendered_80.len(), 7);
    let base_prefix_len = base_rendered_80.len() - 1;
    assert!(base_rendered_80[base_prefix_len].is_empty());
    assert_eq!(baseline.transcript_lines(100).len(), 7);

    let tip = crate::tui::notices::NoticeEntry {
        id: "tip-test".into(),
        kind: crate::tui::notices::NoticeKind::Tip,
        title: None,
        text: "Use /new for each task to keep context sharp; revisit via /resume.".into(),
        url: None,
        probability: 0.05,
        starts_at: None,
        expires_at: None,
    };
    let mut with_tip = make_state();
    with_tip.log_startup_banner_with_notice(Some(&tip));
    let tip_logs = with_tip.logs();
    let tip_lines: Vec<&str> = tip_logs.split('\n').collect();
    // row0..row4 -> blank line -> tip line -> trailing blank line.
    assert_eq!(tip_lines.len(), 10);
    assert_eq!(&tip_lines[..6], &base_lines[..6]);
    assert_eq!(tip_lines[6], "");
    assert_eq!(
        tip_lines[7],
        "  Tip · Use /new for each task to keep context sharp; revisit via /resume."
    );
    assert_eq!(tip_lines[8], "");
    assert_eq!(tip_lines[9], "");
    // On an 80-column terminal, the tip adds exactly 1 blank line + 1 unwrapped line.
    let tip_rendered = with_tip.transcript_lines(80).to_vec();
    assert_eq!(tip_rendered.len(), base_rendered_80.len() + 2);
    assert_eq!(
        &tip_rendered[..base_prefix_len],
        &base_rendered_80[..base_prefix_len]
    );
    assert!(tip_rendered[base_prefix_len].is_empty());
    assert_eq!(tip_rendered[base_prefix_len + 1][0].text, "  Tip · ");
    assert_eq!(
        tip_rendered[base_prefix_len + 1][0].face,
        markdown::Face::ACCENT
    );
    assert_eq!(
        tip_rendered[base_prefix_len + 1][1].face,
        markdown::Face::MUTED
    );
    assert!(tip_rendered[base_prefix_len + 2].is_empty());

    let author = crate::tui::notices::NoticeEntry {
        id: "author-test".into(),
        kind: crate::tui::notices::NoticeKind::Author,
        title: Some("Synurang".into()),
        text: "In-process gRPC/FFI bridge powering volvoxcode".into(),
        url: Some("https://github.com/ivere27/synurang".into()),
        probability: 0.01,
        starts_at: None,
        expires_at: None,
    };
    let mut with_author = make_state();
    with_author.log_startup_banner_with_notice(Some(&author));
    let author_logs = with_author.logs();
    let author_lines: Vec<&str> = author_logs.split('\n').collect();
    // row0..row4 -> blank line -> headline -> indented URL -> trailing blank line.
    assert_eq!(author_lines.len(), 11);
    assert_eq!(&author_lines[..6], &base_lines[..6]);
    assert_eq!(author_lines[6], "");
    assert_eq!(
        author_lines[7],
        "  Also by author · Synurang — In-process gRPC/FFI bridge powering volvoxcode"
    );
    assert_eq!(
        author_lines[8],
        "                   https://github.com/ivere27/synurang"
    );
    assert_eq!(author_lines[9], "");
    assert_eq!(author_lines[10], "");
    // On an 80-column terminal, the author notice adds 1 blank line + 2 unwrapped lines.
    let author_rendered = with_author.transcript_lines(80).to_vec();
    assert_eq!(author_rendered.len(), base_rendered_80.len() + 3);
    assert_eq!(
        &author_rendered[..base_prefix_len],
        &base_rendered_80[..base_prefix_len]
    );
    assert!(author_rendered[base_prefix_len].is_empty());
    assert_eq!(
        author_rendered[base_prefix_len + 1][0].face,
        markdown::Face::MUTED
    );
    assert_eq!(author_rendered[base_prefix_len + 1][1].text, "Synurang");
    assert_eq!(
        author_rendered[base_prefix_len + 1][1].face,
        markdown::Face::TEXT
    );
    assert_eq!(
        author_rendered[base_prefix_len + 1][2].face,
        markdown::Face::MUTED
    );
    assert_eq!(
        author_rendered[base_prefix_len + 2][0].text,
        "                   https://github.com/ivere27/synurang"
    );
    assert_eq!(
        author_rendered[base_prefix_len + 2][0].face,
        markdown::Face::MUTED
    );
    assert!(author_rendered[base_prefix_len + 3].is_empty());
}

#[test]
fn idle_hint_renders_full_solid_rule_and_preserves_copy_badge_and_contextual_hints() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();

    // 1. Idle state: full-width solid horizontal rule using SUBTLE face, no /help or key hints.
    state.render_frame(&mut out, 80, 20).expect("idle frame");
    let hint_rect = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap();
    assert_eq!(hint_rect.h, 1);
    assert_eq!(
        state.frame.renderer.grid_row_text(hint_rect.y),
        "─".repeat(80)
    );
    assert_eq!(
        state.frame.renderer.grid().get(0, hint_rect.y).unwrap().fg,
        crate::tui::canvas::PackedColor::from_color(state.theme.subtle)
    );

    // 2. Idle state with clipboard copy badge: rule fills left side, followed by space + badge.
    state.frame.clipboard_notice = Some("Copied 12 chars".into());
    out.clear();
    state
        .render_frame(&mut out, 80, 20)
        .expect("idle frame with copy badge");
    let hint_text = state.frame.renderer.grid_row_text(hint_rect.y);
    assert_eq!(hint_text.chars().count(), 80);
    assert!(hint_text.starts_with("────"));
    assert!(hint_text.ends_with(" ✓ Copied 12 chars "));
    assert_eq!(
        state.frame.renderer.grid().get(0, hint_rect.y).unwrap().fg,
        crate::tui::canvas::PackedColor::from_color(state.theme.subtle)
    );
    assert_eq!(
        state
            .frame
            .renderer
            .grid()
            .get(hint_rect.w - 3, hint_rect.y)
            .unwrap()
            .fg,
        crate::tui::canvas::PackedColor::from_color(state.theme.highlight)
    );

    // 3. Non-idle contextual hint (e.g. attached file) replaces the idle rule.
    state.frame.clipboard_notice = None;
    state
        .composer
        .files
        .push(std::path::PathBuf::from("notes.md"));
    out.clear();
    state
        .render_frame(&mut out, 80, 20)
        .expect("contextual hint frame");
    let file_hint = state.frame.renderer.grid_row_text(hint_rect.y);
    assert!(file_hint.contains("1 file(s): notes.md"));
    assert!(!file_hint.contains('─'));
}

#[test]
fn footer_shows_shortcuts_hint_when_idle_and_empty_and_hides_otherwise() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        workspace: "/tmp/project".into(),
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            accounts: vec![pb_account("default", "", "ready")],
            provider_connection: Some(pb::ProviderConnection {
                transport: "local".into(),
                endpoint: String::new(),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );

    // Idle + empty composer shows `? for shortcuts` before right-aligned `  local`.
    let idle_120 = state.status_text(120);
    assert!(idle_120.contains("? for shortcuts  local"), "{idle_120}");
    assert_eq!(
        unicode_width::UnicodeWidthStr::width(idle_120.as_str()),
        120
    );
    assert_eq!(
        state.status_spans(120).last().unwrap().1,
        markdown::Face::MUTED
    );

    // Even on an 80-col terminal (or 120-col with long quota), `? for shortcuts` remains visible.
    let idle_80 = state.status_text(80);
    assert!(idle_80.contains("? for shortcuts  local"), "{idle_80}");
    assert_eq!(unicode_width::UnicodeWidthStr::width(idle_80.as_str()), 80);

    // Typing into the composer hides the idle shortcut hint.
    state.composer.editor.set("hello".into());
    assert!(!state.status_text(120).contains("? for shortcuts"));
    assert!(!state.status_text(120).contains("? help"));

    // Clearing composer restores it; busy state hides it.
    state.composer.editor.set(String::new());
    assert!(state.status_text(120).contains("? for shortcuts"));
    state.turn.active = Some("turn-1".into());
    assert!(!state.status_text(120).contains("? for shortcuts"));
    state.turn.active = None;

    // Opening the shortcuts overlay hides the footer prompt (the panel itself shows Esc/? close).
    state.open_shortcuts();
    assert!(!state.status_text(120).contains("? for shortcuts"));
}

#[test]
fn clip_path_left_preserves_trailing_components_and_handles_unicode() {
    use crate::tui::render::clip_path_left;

    // Fits without truncation.
    assert_eq!(
        clip_path_left("~/repos/open/volvoxcode", 32),
        "~/repos/open/volvoxcode"
    );
    // Aligns to path separator boundary so directory names stay intact.
    assert_eq!(
        clip_path_left("~/repos/open/volvoxcode", 18),
        "…/open/volvoxcode"
    );
    assert_eq!(
        clip_path_left("~/repos/open/volvoxcode", 14),
        "…/volvoxcode"
    );
    // When even the final component doesn't fit with `…/`, keep the trailing chars.
    assert_eq!(clip_path_left("~/repos/open/volvoxcode", 8), "…voxcode");
    // Handles Windows backslashes and wide CJK characters without exceeding budget.
    assert_eq!(
        clip_path_left(r"C:\Users\dev\projects\volvoxcode", 18),
        r"…\volvoxcode"
    );
    let cjk = clip_path_left("/home/dev/프로젝트/volvoxcode", 16);
    assert!(cjk.ends_with("volvoxcode"), "{cjk}");
    assert!(unicode_width::UnicodeWidthStr::width(cjk.as_str()) <= 16);
}

#[test]
fn footer_workspace_path_uses_available_width_and_left_truncates_when_constrained() {
    let long_ws = "/opt/workspaces/very/deep/nested/project/volvoxcode";
    let mut state = State::new(PromptOptions {
        workspace: long_ws.into(),
        ..Default::default()
    });
    // Hide shortcut hint so we can also test full-width usage cleanly.
    state.composer.editor.set("draft".into());

    // Wide terminal: full path (> 32 chars) is shown without clipping the tail.
    let wide = state.status_text(180);
    assert!(
        wide.contains(long_ws),
        "wide footer should show full path: {wide}"
    );

    // Narrower terminal: path is left-truncated with `…/` so `volvoxcode` remains intact.
    let medium = state.status_text(110);
    assert!(
        medium.contains("…/") && medium.contains("volvoxcode"),
        "medium footer should left-truncate path while preserving project name: {medium}"
    );
    assert_eq!(unicode_width::UnicodeWidthStr::width(medium.as_str()), 110);
}

#[test]
fn browser_warning_stage_is_logged_even_without_debug_mode() {
    let mut state = State::new(PromptOptions::default());
    assert_eq!(state.debug.level, 0);
    apply(
        &mut state,
        ev_stage(
            1,
            "run_1",
            "browser_warning",
            "Browser page is taking longer than expected (models=false). Run `/account view` to inspect the browser.",
        ),
    );
    assert!(
        state
            .logs()
            .contains("Warning: Browser page is taking longer than expected"),
        "expected browser warning in transcript: {}",
        state.logs()
    );
    assert!(state.logs().contains("/account view"));
}
