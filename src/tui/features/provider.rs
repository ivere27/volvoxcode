//! Provider configuration (`/provider`), provider switcher menu, and API provider form dispatch.
use super::CommandSpec;
use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        canvas::Canvas,
        hit_map::HitMap,
        layout::{Placement, Rect},
        provider_form::{FormAction, ProviderFormState},
        reducer::{Activity, EffectSink, State},
        theme::Theme,
        ui::{
            overlay::Overlay,
            simple_menu::{list_nav_key, move_index, render_simple_list, simple_list_placement},
        },
        worker::{Command, RpcTag},
    },
};
use crossterm::event::{self, KeyCode};

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/provider",
    aliases: &[],
    summary: "Configure or select AI providers (/provider [add|edit|test|remove])",
    subcommands: &["add", "edit", "test", "remove"],
    run: run_provider,
};

pub(in crate::tui) enum ProviderMenuEntry {
    Switch {
        label: String,
        account_id: String,
        provider_id: String,
        provider_name: String,
    },
    Setup {
        label: String,
        provider_id: String,
        provider_name: String,
    },
    AddApi {
        label: String,
    },
}

impl ProviderMenuEntry {
    pub(in crate::tui) fn label(&self) -> &str {
        match self {
            Self::Switch { label, .. } | Self::Setup { label, .. } | Self::AddApi { label } => {
                label
            }
        }
    }

    pub(in crate::tui) fn provider_id(&self) -> Option<&str> {
        match self {
            Self::Switch { provider_id, .. } | Self::Setup { provider_id, .. } => {
                Some(provider_id.as_str())
            }
            Self::AddApi { .. } => None,
        }
    }
}

pub(in crate::tui) struct ProviderMenuOverlay {
    pub title: String,
    pub entries: Vec<ProviderMenuEntry>,
    pub selected: usize,
}

impl ProviderMenuOverlay {
    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        move_index(&mut self.selected, self.entries.len(), up);
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        simple_list_placement(self.entries.len())
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        let labels: Vec<&str> = self.entries.iter().map(ProviderMenuEntry::label).collect();
        render_simple_list(
            &self.title,
            true,
            &labels,
            self.selected,
            canvas,
            rect,
            hit_map,
            theme,
        )
    }
}

fn run_provider(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (arg, ""),
    };
    if state.busy() {
        state.log("Interrupt the current task before switching provider or account.");
    } else if subcmd == "add" && rest.is_empty() {
        state.open_add_provider_form();
    } else if matches!(subcmd, "edit" | "set") {
        if rest.is_empty() && !state.has_provider() {
            state.log_no_provider_guide(false);
        } else {
            let pid = if rest.is_empty() {
                state.provider_id().to_owned()
            } else {
                rest.to_owned()
            };
            state.open_edit_provider_form(&pid);
        }
    } else if subcmd == "test" {
        if rest.is_empty() && !state.has_provider() {
            state.log_no_provider_guide(false);
        } else {
            let pid = if rest.is_empty() {
                state.provider_id().to_owned()
            } else {
                rest.to_owned()
            };
            state.activity = Activity::Loading;
            state.log(&format!("Testing provider '{pid}'…"));
            state.send(
                sink,
                Command::rpc(
                    RpcTag::TestProvider(pid.clone()),
                    RpcRequest::TestProvider(pb::TestProviderRequest {
                        target: Some(pb::test_provider_request::Target::ProviderId(pid)),
                        account_id: None,
                    }),
                ),
            );
        }
    } else if matches!(subcmd, "remove" | "delete") {
        if rest.is_empty() {
            state.log("Usage: /provider remove <ID>");
        } else {
            state.activity = Activity::Loading;
            let id = rest.to_owned();
            state.send(
                sink,
                Command::rpc(
                    RpcTag::RemoveProvider(id.clone()),
                    RpcRequest::DeleteProvider(pb::DeleteProviderRequest {
                        id,
                        cascade_accounts: true,
                    }),
                ),
            );
        }
    } else if state.accounts().is_empty() {
        state.activity = Activity::Loading;
        let target = (!arg.is_empty()).then(|| arg.to_owned());
        state.send(
            sink,
            Command::rpc(
                RpcTag::Providers(target),
                RpcRequest::GetStatus(pb::Empty {}),
            ),
        );
    } else if arg.is_empty() {
        state.open_providers();
    } else {
        state.apply_provider_arg(arg, sink);
    }
    false
}

impl State {
    pub(in crate::tui) fn open_providers(&mut self) {
        self.open_providers_focused(None);
    }

    pub(in crate::tui) fn open_providers_focused(&mut self, focus_provider_id: Option<&str>) {
        let mut entries = Vec::new();
        let mut selected = 0;
        let mut matched_focus = false;
        let mut configured_providers = std::collections::HashSet::new();
        for acct in self.accounts() {
            if acct.id.is_empty() {
                continue;
            }
            let account_id = acct.id.as_str();
            let provider_id = if acct.provider.is_empty() {
                crate::provider::DEFAULT_PROVIDER_ID
            } else {
                acct.provider.as_str()
            };
            configured_providers.insert(provider_id.to_owned());
            let provider_name = self.provider_display_name(provider_id).to_owned();
            let state_str = if self.is_provider_registered(provider_id) {
                if acct.state.is_empty() {
                    "unknown"
                } else {
                    acct.state.as_str()
                }
            } else {
                "unregistered"
            };
            if let Some(target_pid) = focus_provider_id {
                if !matched_focus && provider_id == target_pid {
                    selected = entries.len();
                    matched_focus = true;
                }
            } else if account_id == self.session.options.account {
                selected = entries.len();
            }
            let display = Self::format_account_entry(acct);
            entries.push(ProviderMenuEntry::Switch {
                label: format!("{provider_name} ({provider_id}) · account {display} · {state_str}"),
                account_id: account_id.to_owned(),
                provider_id: provider_id.to_owned(),
                provider_name,
            });
        }
        for prov in self.providers() {
            if prov.id.is_empty() || configured_providers.contains(prov.id.as_str()) {
                continue;
            }
            let provider_id = prov.id.as_str();
            let provider_name = if prov.name.is_empty() {
                provider_id.to_owned()
            } else {
                prov.name.clone()
            };
            if let Some(target_pid) = focus_provider_id {
                if !matched_focus && provider_id == target_pid {
                    selected = entries.len();
                    matched_focus = true;
                }
            }
            entries.push(ProviderMenuEntry::Setup {
                label: format!("{provider_name} ({provider_id}) · setup & sign in"),
                provider_id: provider_id.to_owned(),
                provider_name,
            });
        }
        entries.push(ProviderMenuEntry::AddApi {
            label: "+ Add API Provider…".into(),
        });
        self.overlay = Some(Overlay::Providers(ProviderMenuOverlay {
            title: "Provider & account · Enter switch · e edit · t test · d remove · Esc close"
                .into(),
            entries,
            selected,
        }));
    }

    pub(in crate::tui) fn handle_providers_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::Providers(m)) = self.overlay.as_mut() {
                m.move_selection(up);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Char(ch @ ('e' | 't' | 'd'))
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                let pid = match self.overlay.as_ref() {
                    Some(Overlay::Providers(m)) => m
                        .entries
                        .get(m.selected)
                        .and_then(ProviderMenuEntry::provider_id)
                        .map(str::to_owned),
                    _ => None,
                };
                let Some(provider_id) = pid else {
                    return;
                };
                match ch {
                    'e' => self.open_edit_provider_form(&provider_id),
                    't' => {
                        self.overlay = None;
                        self.activity = Activity::Loading;
                        self.log(&format!("Testing provider '{provider_id}'…"));
                        self.send(
                            sink,
                            Command::rpc(
                                RpcTag::TestProvider(provider_id.clone()),
                                RpcRequest::TestProvider(pb::TestProviderRequest {
                                    target: Some(pb::test_provider_request::Target::ProviderId(
                                        provider_id,
                                    )),
                                    account_id: None,
                                }),
                            ),
                        );
                    }
                    'd' => {
                        if !self.is_api_provider(&provider_id) {
                            self.log(&format!(
                                "Built-in web provider '{provider_id}' cannot be removed from here."
                            ));
                            return;
                        }
                        self.overlay = None;
                        self.activity = Activity::Loading;
                        self.send(
                            sink,
                            Command::rpc(
                                RpcTag::RemoveProvider(provider_id.clone()),
                                RpcRequest::DeleteProvider(pb::DeleteProviderRequest {
                                    id: provider_id,
                                    cascade_accounts: true,
                                }),
                            ),
                        );
                    }
                    _ => {}
                }
            }
            KeyCode::Enter => {
                let Some(Overlay::Providers(mut m)) = self.overlay.take() else {
                    return;
                };
                if m.entries.is_empty() {
                    return;
                }
                let idx = m.selected.min(m.entries.len() - 1);
                match m.entries.remove(idx) {
                    ProviderMenuEntry::Switch {
                        account_id,
                        provider_id,
                        provider_name,
                        ..
                    } => {
                        self.switch_provider_with_sink(
                            &account_id,
                            &provider_id,
                            &provider_name,
                            Some(sink),
                        );
                    }
                    ProviderMenuEntry::Setup {
                        provider_id,
                        provider_name,
                        ..
                    } => {
                        self.begin_provider_setup(&provider_id, &provider_name, false, sink);
                    }
                    ProviderMenuEntry::AddApi { .. } => self.open_add_provider_form(),
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn open_add_provider_form(&mut self) {
        if self.busy() {
            self.log("Interrupt the current task before adding a provider.");
            return;
        }
        self.composer.completion = None;
        self.clear_mention();
        self.overlay = Some(Overlay::ProviderForm(
            Box::new(ProviderFormState::new_add()),
        ));
    }

    pub(in crate::tui) fn open_edit_provider_form(&mut self, provider_id: &str) {
        if self.busy() {
            self.log("Interrupt the current task before editing a provider.");
            return;
        }
        let Some(prov) = self.provider_info(provider_id).cloned() else {
            self.log(&format!("Unknown provider '{provider_id}'."));
            return;
        };
        if prov.transport != pb::ProviderTransport::Api as i32 {
            self.log(&format!(
                "Provider '{provider_id}' is a web provider; only API providers can be edited here."
            ));
            return;
        }
        let acct = self
            .accounts()
            .iter()
            .find(|a| a.provider == provider_id)
            .cloned();
        self.composer.completion = None;
        self.clear_mention();
        self.overlay = Some(Overlay::ProviderForm(Box::new(
            ProviderFormState::from_existing(&prov, acct.as_ref()),
        )));
    }

    pub(in crate::tui) fn provider_form_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let Some(form) = self.provider_form_mut() else {
            return;
        };
        let action = form.handle_key(key);
        self.dispatch_provider_form_action(action, sink);
    }

    pub(in crate::tui) fn provider_form_paste(&mut self, text: &str, sink: &mut dyn EffectSink) {
        let Some(form) = self.provider_form_mut() else {
            return;
        };
        let action = form.handle_paste(text);
        self.dispatch_provider_form_action(action, sink);
    }

    fn dispatch_provider_form_action(&mut self, action: FormAction, sink: &mut dyn EffectSink) {
        match action {
            FormAction::None => {}
            FormAction::Cancel => {
                self.overlay = None;
                self.open_providers();
            }
            FormAction::Probe {
                seq,
                request,
                fallback_v1_url,
            } => {
                self.send(
                    sink,
                    Command::ProbeProviderCandidate {
                        seq,
                        request,
                        fallback_v1_url,
                    },
                );
            }
            FormAction::Save(payload) => {
                self.send(
                    sink,
                    Command::SaveProvider {
                        provider_id: payload.provider_id,
                        upsert_provider: payload.upsert_provider,
                        extra_account: payload.extra_account,
                    },
                );
            }
        }
    }

    pub(in crate::tui) fn apply_provider_arg(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        let accounts = self.accounts();
        let chosen = accounts.iter().find(|a| a.id == arg).or_else(|| {
            let mut matching = accounts.iter().filter(|a| a.provider == arg);
            matching
                .clone()
                .find(|a| a.state == "ready")
                .or_else(|| matching.next())
        });
        if let Some((account_id, provider_id)) = chosen.and_then(|acct| {
            (!acct.id.is_empty()).then(|| {
                let provider_id = if acct.provider.is_empty() {
                    crate::provider::DEFAULT_PROVIDER_ID.to_owned()
                } else {
                    acct.provider.clone()
                };
                (acct.id.clone(), provider_id)
            })
        }) {
            let provider_name = self.provider_display_name(&provider_id).to_owned();
            self.switch_provider_with_sink(&account_id, &provider_id, &provider_name, Some(sink));
            return;
        }
        if let Some((provider_id, provider_name)) = self
            .providers()
            .iter()
            .find(|p| p.id == arg || p.name.eq_ignore_ascii_case(arg))
            .filter(|p| !p.id.is_empty())
            .map(|p| {
                let name = if p.name.is_empty() {
                    p.id.clone()
                } else {
                    p.name.clone()
                };
                (p.id.clone(), name)
            })
        {
            self.begin_provider_setup(&provider_id, &provider_name, false, sink);
        } else {
            self.log(&format!(
                "Unknown provider or account '{arg}'. Run /provider to choose or set up a provider."
            ));
        }
    }

    pub(in crate::tui) fn begin_provider_setup(
        &mut self,
        provider_id: &str,
        provider_name: &str,
        force_login: bool,
        sink: &mut dyn EffectSink,
    ) {
        if self.busy() {
            self.log("Interrupt the current task before switching provider or account.");
            return;
        }
        let open_login = force_login || !self.provider_allows_anonymous(provider_id);
        self.activity = Activity::Loading;
        if open_login {
            self.log(&format!(
                "Creating account for {provider_name} ({provider_id}) and opening Chrome sign-in…"
            ));
        } else {
            self.log(&format!(
                "Setting up {provider_name} ({provider_id}) for free anonymous use…"
            ));
        }
        self.send(
            sink,
            Command::SetupProvider {
                provider_id: provider_id.to_owned(),
                provider_name: provider_name.to_owned(),
                open_login,
            },
        );
    }

    pub(in crate::tui) fn handle_provider_tested(
        &mut self,
        provider_id: String,
        ok: bool,
        latency_ms: u64,
        models: Vec<String>,
        detail: String,
    ) {
        self.set_idle_if_inactive();
        if ok {
            self.log(&format!(
                "Provider '{provider_id}' OK ({latency_ms}ms, {} model(s): {}).",
                models.len(),
                if models.is_empty() {
                    detail
                } else {
                    models
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ));
        } else {
            self.log_error(&format!("Provider '{provider_id}' test failed: {detail}"));
        }
    }

    pub(in crate::tui) fn handle_provider_saved(
        &mut self,
        provider_id: String,
        warnings: Vec<String>,
        status: pb::HostStatus,
    ) {
        self.set_idle_if_inactive();
        if self.provider_form().is_some() {
            self.overlay = None;
        }
        self.apply_status(status);
        self.log(&format!(
            "Saved provider '{provider_id}'. Press Enter to switch or Esc to keep current."
        ));
        for w in warnings {
            self.log_warning(&w);
        }
        self.open_providers_focused(Some(&provider_id));
    }

    pub(in crate::tui) fn handle_provider_setup(
        &mut self,
        status: pb::HostStatus,
        account_id: String,
        provider_id: String,
        provider_name: String,
        opened_login: bool,
        login_error: Option<String>,
    ) {
        self.set_idle_if_inactive();
        self.apply_status(status);
        self.switch_provider(&account_id, &provider_id, &provider_name);
        if let Some(err) = login_error {
            self.log_error(&format!(
                "Account '{account_id}' created, but opening login failed: {err}"
            ));
        } else if !opened_login {
            self.log(&format!(
                "Ready to use {provider_name} in anonymous mode. If you use a free or paid account, run /account view to sign in, then /model refresh."
            ));
        } else if let Some(login) = self.account().and_then(|a| a.login.clone()) {
            self.notice_login(Some(login));
        }
    }
}
