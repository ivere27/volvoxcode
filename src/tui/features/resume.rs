//! Conversation resume & deletion (`/resume`) with self-contained delete confirmation state.
use super::CommandSpec;
use crate::{
    domain::ConversationSummary,
    tui::{
        canvas::Canvas,
        hit_map::HitMap,
        layout::{Placement, Rect},
        reducer::{Activity, EffectSink, State},
        theme::Theme,
        transcript::clip,
        ui::{
            overlay::Overlay,
            simple_menu::{list_nav_key, move_index, render_simple_list, simple_list_placement},
        },
        worker::{Command, Update},
    },
};
use crossterm::event::{self, KeyCode, KeyModifiers};

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/resume",
    aliases: &[],
    summary: "Reopen or delete saved conversations",
    subcommands: &[],
    run: run_resume,
};

#[derive(Clone, Debug)]
pub(in crate::tui) struct ResumeEntry {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct ResumeOverlay {
    pub entries: Vec<ResumeEntry>,
    pub selected: usize,
    /// When `Some((target_id, target_label, confirm_idx))`, shows the 2-option delete
    /// confirmation (`0 = Cancel`, `1 = Delete: <label>`) without discarding the list.
    pub confirm_delete: Option<(String, String, usize)>,
}

impl ResumeOverlay {
    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        if let Some((_, _, idx)) = self.confirm_delete.as_mut() {
            *idx = if up { 0 } else { 1 };
            return;
        }
        move_index(&mut self.selected, self.entries.len(), up);
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        if self.confirm_delete.is_some() {
            simple_list_placement(2)
        } else {
            simple_list_placement(self.entries.len())
        }
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        if let Some((_, label, idx)) = &self.confirm_delete {
            let del_label = format!("Delete: {label}");
            let labels = ["Cancel", del_label.as_str()];
            return render_simple_list(
                "Delete conversation? · d confirm · Esc cancel",
                false,
                &labels,
                *idx,
                canvas,
                rect,
                hit_map,
                theme,
            );
        }
        let labels: Vec<&str> = self.entries.iter().map(|e| e.label.as_str()).collect();
        render_simple_list(
            "Resume conversation · d delete · D all web chats",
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

fn local_year_month_day(epoch_secs: i64) -> Option<(i32, u32, u32)> {
    #[cfg(unix)]
    {
        let raw = libc::time_t::try_from(epoch_secs).ok()?;
        let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
        let ptr = unsafe { libc::localtime_r(&raw, tm.as_mut_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let tm = unsafe { tm.assume_init() };
        Some((
            tm.tm_year + 1900,
            u32::try_from(tm.tm_mon + 1).ok()?,
            u32::try_from(tm.tm_mday).ok()?,
        ))
    }
    #[cfg(not(unix))]
    {
        let days = epoch_secs.div_euclid(86_400) + 719_468;
        let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
        let doe = (days - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
        Some((year, m as u32, d as u32))
    }
}

fn format_resume_time(ts: i64, now_ms: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let ts_ms = if ts > 10_000_000_000 { ts } else { ts * 1000 };
    let elapsed_secs = now_ms.saturating_sub(ts_ms) / 1000;
    if elapsed_secs < 60 {
        return "now".into();
    }
    if elapsed_secs < 3_600 {
        return format!("{}m ago", elapsed_secs / 60);
    }
    if elapsed_secs < 86_400 {
        return format!("{}h ago", elapsed_secs / 3_600);
    }
    let ts_secs = ts_ms / 1000;
    let now_secs = now_ms / 1000;
    if let (Some((ty, tm, td)), Some((ny, _, _))) = (
        local_year_month_day(ts_secs),
        local_year_month_day(now_secs),
    ) {
        if ty == ny {
            format!("{tm:02}/{td:02}")
        } else {
            format!("{ty:04}-{tm:02}-{td:02}")
        }
    } else {
        format!("{}d ago", elapsed_secs / 86_400)
    }
}

fn run_resume(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    if state.busy() {
        state.log("Interrupt with Esc before resuming another conversation.");
    } else {
        state.activity = Activity::Loading;
        let command = if arg.is_empty() {
            Command::ListConversations(
                state.session.options.workspace.clone(),
                state.session.options.account.clone(),
            )
        } else {
            Command::LoadConversation(arg.into(), state.session.options.clone())
        };
        state.send(sink, command);
    }
    false
}

impl State {
    pub(in crate::tui) fn handle_conversations(&mut self, conversations: Vec<ConversationSummary>) {
        self.turn.resume_notice = None;
        self.activity = Activity::Idle;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let entries: Vec<_> = conversations
            .into_iter()
            .take(30)
            .map(|c| {
                let temp = if c.is_temporary() { " [temp]" } else { "" };
                let ts = if c.updated_at > 0 {
                    c.updated_at
                } else {
                    c.created_at
                };
                let when = format_resume_time(ts, now_ms);
                let when_part = if when.is_empty() {
                    String::new()
                } else {
                    format!(" · {when}")
                };
                ResumeEntry {
                    id: c.id,
                    label: format!(
                        "{}{} · {}t{} · {}",
                        c.state,
                        temp,
                        c.turn_count.max(1),
                        when_part,
                        clip(&c.title, 72)
                    ),
                }
            })
            .collect();
        if entries.is_empty() {
            self.log("No saved conversations in this directory. Use /account clear-history to delete all web chats.");
        } else {
            self.overlay = Some(Overlay::Resume(ResumeOverlay {
                entries,
                selected: 0,
                confirm_delete: None,
            }));
        }
    }

    pub(in crate::tui) fn handle_conversation_deleted(&mut self, id: String) {
        self.turn.deleting_conversation = None;
        self.activity = Activity::Idle;
        if self.session.conversation_id.as_deref() == Some(&id) {
            self.session.conversation_id = None;
            self.session.conversation_temporary = None;
            self.session.pending_temporary = None;
            self.reset_temporary_to_preference();
            self.turn.active_model = None;
            self.reset_turn_metrics();
            self.turn.last_response.clear();
            self.turn.copy_response.clear();
        }
        if let Some(Overlay::Resume(resume)) = self.overlay.as_mut() {
            resume.entries.retain(|entry| entry.id != id);
            resume.selected = resume.selected.min(resume.entries.len().saturating_sub(1));
            if resume.entries.is_empty() {
                self.overlay = None;
                self.log("No saved conversations in this directory.");
            }
        }
        let message = format!("Deleted saved conversation {id}. Web cleanup: /status.");
        self.log(&message);
        self.turn.resume_notice = Some(message);
    }

    fn execute_delete_conversation(&mut self, id: String, sink: &mut dyn EffectSink) {
        self.activity = Activity::Deleting;
        self.turn.deleting_conversation = Some(id.clone());
        if let Err(error) = sink.send_command(Command::DeleteConversation(
            id,
            self.session.options.clone(),
        )) {
            self.update(
                Update::ConversationDeleteError(format!("could not queue deletion: {error}")),
                sink,
            );
        }
    }

    pub(in crate::tui) fn clear_resume_web_history(&mut self) {
        let is_plain_resume = matches!(
            self.overlay.as_ref(),
            Some(Overlay::Resume(r)) if r.confirm_delete.is_none()
        );
        if !is_plain_resume {
            return;
        }
        if self.busy() {
            self.log("Finish the current task before deleting web chat history.");
            return;
        }
        if let Some(Overlay::Resume(resume)) = self.overlay.take() {
            self.open_history_clear_with_return(Some(resume));
        }
    }

    pub(in crate::tui) fn handle_resume_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if self.turn.deleting_conversation.is_some() {
            return;
        }
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::Resume(r)) = self.overlay.as_mut() {
                r.move_selection(up);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(Overlay::Resume(r)) = self.overlay.as_mut() {
                    if r.confirm_delete.is_some() {
                        r.confirm_delete = None;
                        return;
                    }
                }
                self.overlay = None;
            }
            KeyCode::Delete => {
                if !self.busy() {
                    if let Some(Overlay::Resume(r)) = self.overlay.as_mut() {
                        if r.confirm_delete.is_none() {
                            if let Some(entry) = r.entries.get(r.selected) {
                                r.confirm_delete =
                                    Some((entry.id.clone(), clip(&entry.label, 72), 0));
                                self.turn.resume_notice = None;
                            }
                        }
                    }
                }
            }
            KeyCode::Char('d')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                let is_busy = self.busy();
                let mut delete_id = None;
                let mut clear_notice = false;
                if let Some(Overlay::Resume(r)) = self.overlay.as_mut() {
                    if let Some((id, _, _)) = r.confirm_delete.take() {
                        delete_id = Some(id);
                    } else if !is_busy {
                        if let Some(entry) = r.entries.get(r.selected) {
                            r.confirm_delete = Some((entry.id.clone(), clip(&entry.label, 72), 0));
                            clear_notice = true;
                        }
                    }
                }
                if clear_notice {
                    self.turn.resume_notice = None;
                }
                if let Some(id) = delete_id {
                    self.execute_delete_conversation(id, sink);
                }
            }
            KeyCode::Char('D')
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && key.kind == event::KeyEventKind::Press =>
            {
                self.clear_resume_web_history();
            }
            KeyCode::Enter => {
                let mut delete_id = None;
                if let Some(Overlay::Resume(r)) = self.overlay.as_mut() {
                    if let Some((id, _, idx)) = r.confirm_delete.take() {
                        if idx == 1 {
                            delete_id = Some(id);
                        } else {
                            return;
                        }
                    }
                }
                if let Some(id) = delete_id {
                    self.execute_delete_conversation(id, sink);
                    return;
                }
                let Some(Overlay::Resume(mut r)) = self.overlay.take() else {
                    return;
                };
                if r.entries.is_empty() {
                    return;
                }
                let idx = r.selected.min(r.entries.len() - 1);
                let id = r.entries.remove(idx).id;
                self.activity = Activity::Loading;
                self.send(
                    sink,
                    Command::LoadConversation(id, self.session.options.clone()),
                );
            }
            _ => {}
        }
    }
}
