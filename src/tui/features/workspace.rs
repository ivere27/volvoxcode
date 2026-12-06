//! Workspace switching command (`/workspace`, alias `/ws`) and picker integration.
use super::CommandSpec;
use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        reducer::{Activity, EffectSink, State},
        transcript::clip,
        ui::{
            overlay::Overlay,
            simple_menu::{PickerAction, SimpleMenu, SimpleMenuItem},
        },
        worker::{Command, RpcTag},
    },
};

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/workspace",
    aliases: &["/ws"],
    summary: "Switch active workspace (coding project, notebook, or personal; alias: /ws)",
    subcommands: &[],
    run: run_workspace,
};

fn run_workspace(state: &mut State, _arg: &str, sink: &mut dyn EffectSink) -> bool {
    if state.busy() {
        state.log("Interrupt with Esc before switching workspaces.");
    } else {
        state.activity = Activity::Loading;
        state.send(
            sink,
            Command::rpc(
                RpcTag::ListWorkspaces,
                RpcRequest::ListWorkspaces(pb::ListWorkspacesRequest {
                    include_archived: false,
                }),
            ),
        );
    }
    false
}

impl State {
    pub(in crate::tui) fn handle_workspaces(&mut self, workspaces: Vec<pb::Workspace>) {
        self.activity = Activity::Idle;
        let mut selected = 0usize;
        let current_root = self
            .session
            .options
            .workspace
            .to_string_lossy()
            .into_owned();
        let items: Vec<_> = workspaces
            .into_iter()
            .enumerate()
            .map(|(idx, ws)| {
                let is_current = self.session.active_workspace_id.as_deref().map_or_else(
                    || ws.root_path.as_deref() == Some(current_root.as_str()),
                    |id| id == ws.id,
                );
                if is_current {
                    selected = idx;
                }
                let marker = if is_current { "●" } else { " " };
                let kind = crate::core::model::workspace_kind_str(ws.kind);
                let loc = ws
                    .root_path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .unwrap_or("(virtual)");
                SimpleMenuItem {
                    label: format!(
                        "{marker} [{kind}] {} · {} · {}",
                        ws.name,
                        ws.default_profile_id,
                        clip(loc, 48)
                    ),
                    value: PickerAction::Workspace {
                        id: ws.id,
                        name: ws.name,
                        root_path: ws.root_path,
                        profile_id: ws.default_profile_id,
                    },
                }
            })
            .collect();
        if items.is_empty() {
            self.log("No workspaces found. Create one via `vxc workspace create`.");
        } else {
            self.overlay = Some(Overlay::Picker(SimpleMenu::new(
                "Switch workspace · Enter select · Esc cancel",
                items,
                selected,
            )));
        }
    }

    pub(in crate::tui) fn select_workspace(
        &mut self,
        id: String,
        name: String,
        root_path: Option<String>,
        profile_id: String,
        sink: &mut dyn EffectSink,
    ) {
        self.session.active_workspace_id = Some(id.clone());
        self.session.active_workspace_name = Some(name.clone());
        if let Some(root) = root_path.as_deref().filter(|p| !p.trim().is_empty()) {
            self.session.options.workspace = std::path::PathBuf::from(root);
        }
        self.session.conversation_id = None;
        self.activity = Activity::Idle;
        self.send(sink, Command::SelectWorkspace(Some(id)));
        let path_hint = root_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .map(|p| format!(" · {p}"))
            .unwrap_or_default();
        self.log(&format!(
            "Switched workspace → {name} ({profile_id}){path_hint}"
        ));
    }
}
