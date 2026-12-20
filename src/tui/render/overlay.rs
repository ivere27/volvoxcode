//! Layer 2 Modal Overlay placement & Canvas painting dispatcher + Shortcuts overlay.
use crate::tui::{
    alerts,
    canvas::Canvas,
    features::session::{ShortcutSection, SHORTCUT_QUICK_COMMANDS, SHORTCUT_SECTIONS},
    hit_map::HitMap,
    layout::{self, Placement, Rect},
    markdown::{self, Face, Span},
    provider_form,
    reducer::State,
    thoughts_view,
    transcript::clip,
    ui::overlay::Overlay,
};
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

const SHORTCUTS_TWO_COL_MIN_WIDTH: usize = 96;

fn shortcut_section_lines(section: &ShortcutSection, col_w: usize) -> Vec<markdown::Line> {
    if col_w == 0 {
        return Vec::new();
    }
    let mut rows = Vec::with_capacity(section.items.len() + 1);
    let mut heading = Vec::new();
    let title = clip(&format!(" {}", section.title), col_w);
    let title_w = title.width();
    if !title.is_empty() {
        heading.push(Span {
            text: title,
            face: Face::HEADING,
        });
    }
    if let Some(sub) = section.subtitle {
        let sub_text = format!("  ({sub})");
        let rem = col_w.saturating_sub(title_w);
        if rem >= sub_text.width() {
            heading.push(Span {
                text: sub_text,
                face: Face::MUTED,
            });
        }
    }
    rows.push(heading);

    let key_face = if section.highlight_key {
        Face::HIGHLIGHT_BOLD
    } else {
        Face::ACCENT_BOLD
    };
    let key_col = if col_w >= 42 {
        15
    } else {
        12.min(col_w.saturating_sub(4))
    };
    for &(key, desc) in section.items {
        let mut line = Vec::new();
        let mut used = 0usize;
        if col_w >= 2 {
            line.push(Span {
                text: "  ".into(),
                face: Face::TEXT,
            });
            used = 2;
        }
        let key_budget = col_w.saturating_sub(used);
        let clipped_key = clip(key, key_budget);
        let kw = clipped_key.width();
        if !clipped_key.is_empty() {
            line.push(Span {
                text: clipped_key,
                face: key_face,
            });
            used += kw;
        }
        let pad_len = key_col
            .saturating_sub(kw)
            .saturating_add(1)
            .min(col_w.saturating_sub(used));
        if pad_len > 0 {
            line.push(Span {
                text: " ".repeat(pad_len),
                face: Face::TEXT,
            });
            used += pad_len;
        }
        let desc_budget = col_w.saturating_sub(used);
        if desc_budget > 0 {
            let clipped_desc = clip(desc, desc_budget);
            if !clipped_desc.is_empty() {
                line.push(Span {
                    text: clipped_desc,
                    face: Face::TEXT,
                });
            }
        }
        rows.push(line);
    }
    rows
}

fn clip_line_to_width(line: markdown::Line, max_w: usize) -> markdown::Line {
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in line {
        if used >= max_w {
            break;
        }
        let w = span.text.width();
        if used + w <= max_w {
            used += w;
            out.push(span);
        } else {
            let text = clip(&span.text, max_w - used);
            if !text.is_empty() {
                out.push(Span {
                    text,
                    face: span.face,
                });
            }
            break;
        }
    }
    out
}

impl State {
    fn shortcuts_banner_rows(&self, max_w: usize) -> Vec<markdown::Line> {
        let logo_rows =
            crate::tui::logo::render_animated_logo(self.turn.started.elapsed().as_millis());
        let version = crate::build_info::display_version();
        let commit = crate::build_info::commit_head();

        let runtime = self.daemon.status.as_ref().and_then(|s| s.runtime.as_ref());
        let uptime_text = runtime
            .map(|rt| {
                let s = rt.uptime_ms / 1000;
                format!("{}h {:02}m {:02}s", s / 3600, (s / 60) % 60, s % 60)
            })
            .unwrap_or_else(|| "--".into());

        let age = self.daemon.last_status_at.map(|at| at.elapsed());
        let stale = self.daemon.status_disconnected
            || age.is_some_and(|e| e > self.daemon.status_stale_after());
        let (local_text, local_face) = if self.daemon.status_disconnected {
            ("disconnected", Face::DANGER_BOLD)
        } else if self.daemon.last_status_at.is_none() {
            ("waiting", Face::MUTED)
        } else if stale {
            ("stale", Face::DANGER_BOLD)
        } else if runtime.is_none() {
            ("not reported", Face::MUTED)
        } else if runtime.is_some_and(|r| r.stopping) {
            ("stopping", Face::DANGER_BOLD)
        } else {
            ("responding", Face::HIGHLIGHT_BOLD)
        };

        let connection = self
            .daemon
            .status
            .as_ref()
            .and_then(|s| s.provider_connection.as_ref());
        let (server_text, server_face, server_subrow) =
            match connection.map(|c| c.transport.as_str()) {
                Some("grpc") => {
                    let conn = connection.unwrap();
                    let connected = conn.connected;
                    let addr = self.daemon_remote_addr().unwrap_or_else(|| "remote".into());
                    let state_str = if connected { "connected" } else { "offline" };
                    let face = if connected {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::DANGER_BOLD
                    };
                    let mut sub = vec![Span {
                        text: "        ".into(),
                        face: Face::MUTED,
                    }];
                    if let Some(emoji) = self.daemon_tls_emoji() {
                        sub.push(Span {
                            text: format!("{emoji} · "),
                            face: Face::TEXT,
                        });
                    }
                    sub.push(Span {
                        text: state_str.into(),
                        face,
                    });
                    if connected {
                        if let Some(n) = conn.connected_clients {
                            let noun = if n == 1 { "host" } else { "hosts" };
                            sub.push(Span {
                                text: format!(" · {n} {noun}"),
                                face: Face::MUTED,
                            });
                        }
                    }
                    (format!("remote {addr}"), Face::TEXT, Some(sub))
                }
                Some("local") => {
                    let lbl = self.daemon_label();
                    (
                        lbl.to_owned(),
                        if lbl == "local" {
                            Face::HIGHLIGHT_BOLD
                        } else {
                            Face::DANGER_BOLD
                        },
                        None,
                    )
                }
                _ => {
                    let lbl = self.daemon_label();
                    let face = match lbl {
                        "local" | "remote" => Face::HIGHLIGHT_BOLD,
                        "checking" | "unknown" => Face::MUTED,
                        _ => Face::DANGER_BOLD,
                    };
                    (lbl.to_owned(), face, None)
                }
            };

        let mut info0 = vec![Span {
            text: format!("volvoxcode {version}"),
            face: Face::BOLD,
        }];
        if let Some(head) = commit {
            info0.push(Span {
                text: format!(" ({head})"),
                face: Face::MUTED,
            });
        }
        let mut local_row = vec![
            Span {
                text: "Local   ".into(),
                face: Face::MUTED,
            },
            Span {
                text: local_text.into(),
                face: local_face,
            },
        ];
        if !stale {
            if let Some(clients) = runtime.map(|r| r.connected_clients) {
                let noun = if clients == 1 { "TUI" } else { "TUIs" };
                local_row.push(Span {
                    text: format!(" · {clients} {noun}"),
                    face: Face::MUTED,
                });
            }
        }
        let mut info_rows: Vec<Vec<Span>> = vec![
            info0,
            vec![
                Span {
                    text: "Uptime  ".into(),
                    face: Face::MUTED,
                },
                Span {
                    text: uptime_text,
                    face: Face::TEXT,
                },
            ],
            local_row,
            vec![
                Span {
                    text: "Server  ".into(),
                    face: Face::MUTED,
                },
                Span {
                    text: server_text,
                    face: server_face,
                },
            ],
        ];
        if let Some(sub) = server_subrow {
            info_rows.push(sub);
        }

        let total = logo_rows.len().max(info_rows.len());
        let empty_logo_pad = " ".repeat(crate::tui::logo::LOGO_WIDTH);
        let mut rows = Vec::with_capacity(total);
        for idx in 0..total {
            let mut line = vec![Span {
                text: "  ".into(),
                face: Face::TEXT,
            }];
            if let Some(logo_row) = logo_rows.get(idx) {
                for seg in logo_row {
                    let face = match (seg.style.rgb, seg.style.bold) {
                        (Some((r, g, b)), true) => Face::rgb_bold(r, g, b),
                        (Some((r, g, b)), false) => Face::rgb(r, g, b),
                        (None, true) => Face::BOLD,
                        (None, false) => Face::TEXT,
                    };
                    line.push(Span {
                        text: seg.text.clone(),
                        face,
                    });
                }
            } else {
                line.push(Span {
                    text: empty_logo_pad.clone(),
                    face: Face::TEXT,
                });
            }
            if let Some(info_spans) = info_rows.get(idx) {
                line.push(Span {
                    text: "   ".into(),
                    face: Face::TEXT,
                });
                line.extend(info_spans.iter().cloned());
            }
            rows.push(clip_line_to_width(line, max_w));
        }
        rows
    }

    pub(super) fn shortcuts_panel_rows(&self, width: usize) -> Vec<markdown::Line> {
        if width == 0 {
            return Vec::new();
        }
        if width >= SHORTCUTS_TWO_COL_MIN_WIDTH {
            let left_w = width.saturating_sub(1) / 2;
            let right_w = width.saturating_sub(left_w + 1);
            let mut left_rows = self.shortcuts_banner_rows(left_w);
            for section in &SHORTCUT_SECTIONS[..2] {
                left_rows.push(Vec::new());
                left_rows.extend(shortcut_section_lines(section, left_w));
            }

            let mut right_rows = Vec::new();
            for (i, section) in SHORTCUT_SECTIONS[2..].iter().enumerate() {
                if i > 0 {
                    right_rows.push(Vec::new());
                }
                right_rows.extend(shortcut_section_lines(section, right_w));
            }
            right_rows.push(Vec::new());
            right_rows.extend(shortcut_section_lines(&SHORTCUT_QUICK_COMMANDS, right_w));

            let total = left_rows.len().max(right_rows.len());
            let mut combined = Vec::with_capacity(total);
            for i in 0..total {
                let mut row = Vec::new();
                let mut lw = 0usize;
                if let Some(l) = left_rows.get(i) {
                    for span in l {
                        lw += span.text.width();
                        row.push(span.clone());
                    }
                }
                if lw < left_w {
                    row.push(Span {
                        text: " ".repeat(left_w - lw),
                        face: Face::TEXT,
                    });
                }
                row.push(Span {
                    text: "│".into(),
                    face: Face::SUBTLE,
                });
                if let Some(r) = right_rows.get(i) {
                    row.extend(r.iter().cloned());
                }
                combined.push(row);
            }
            combined
        } else {
            let mut rows = self.shortcuts_banner_rows(width);
            for section in SHORTCUT_SECTIONS {
                rows.push(Vec::new());
                rows.extend(shortcut_section_lines(section, width));
            }
            rows.push(Vec::new());
            rows.extend(shortcut_section_lines(&SHORTCUT_QUICK_COMMANDS, width));
            rows
        }
    }

    pub(in crate::tui) fn shortcuts_panel_metrics(
        &self,
        width: usize,
        avail_rows: usize,
    ) -> (usize, usize) {
        let total = self.shortcuts_panel_rows(width).len();
        let visible = total.min(avail_rows.saturating_sub(1));
        (total, visible)
    }

    fn paint_shortcuts_overlay(
        &self,
        scroll: usize,
        canvas: &mut Canvas<'_>,
        rect: Rect,
    ) -> Option<(u16, u16)> {
        if rect.h < 2 || rect.w == 0 {
            return None;
        }
        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let w = usize::from(rect.w);
        let rows = self.shortcuts_panel_rows(w);
        let total_body = rows.len();
        let visible_body = total_body.min(usize::from(rect.h.saturating_sub(1)));
        if visible_body == 0 {
            return None;
        }
        let max_scroll = total_body.saturating_sub(visible_body);
        let scroll = scroll.min(max_scroll);

        let title = " Shortcuts ";
        let controls = if max_scroll > 0 {
            format!(
                " {}-{}/{} · ↑↓ scroll · Esc/? close ",
                scroll + 1,
                scroll + visible_body,
                total_body
            )
        } else {
            " Esc / ? close ".to_owned()
        };
        let mut header_line: markdown::Line = Vec::new();
        let title_w = title.width();
        let ctrl_w = controls.width();
        if w >= title_w + ctrl_w + 4 {
            let mid_rules = w - title_w - ctrl_w - 2;
            header_line.push(Span {
                text: "─".into(),
                face: Face::SUBTLE,
            });
            header_line.push(Span {
                text: title.into(),
                face: Face::ACCENT_BOLD,
            });
            header_line.push(Span {
                text: "─".repeat(mid_rules),
                face: Face::SUBTLE,
            });
            header_line.push(Span {
                text: controls,
                face: Face::MUTED,
            });
            header_line.push(Span {
                text: "─".into(),
                face: Face::SUBTLE,
            });
        } else if w >= title_w + 2 {
            let right_rules = w - title_w - 1;
            header_line.push(Span {
                text: "─".into(),
                face: Face::SUBTLE,
            });
            header_line.push(Span {
                text: title.into(),
                face: Face::ACCENT_BOLD,
            });
            header_line.push(Span {
                text: "─".repeat(right_rules),
                face: Face::SUBTLE,
            });
        } else {
            header_line.push(Span {
                text: clip(" Shortcuts", w),
                face: Face::ACCENT_BOLD,
            });
        }
        canvas.draw_line_padded(0, 0, &header_line, &self.theme, false, rect.w);

        for (i, line) in rows.iter().skip(scroll).take(visible_body).enumerate() {
            canvas.draw_line_padded(0, 1 + i as u16, line, &self.theme, false, rect.w);
        }
        None
    }

    pub(super) fn resolve_overlay_rect(&self, screen: Rect, workspace: Rect) -> Option<Rect> {
        let overlay = self.overlay.as_ref()?;
        let shortcuts_rows = match overlay {
            Overlay::Shortcuts { .. } => self.shortcuts_panel_rows(usize::from(workspace.w)).len(),
            _ => 0,
        };
        let placement: Placement = overlay.placement(workspace, shortcuts_rows);
        let rect = layout::place(screen, workspace, placement);
        (!rect.is_empty()).then_some(rect)
    }

    pub(super) fn paint_active_overlay(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
    ) -> Option<(u16, u16)> {
        let overlay = self.overlay.as_ref()?;
        match overlay {
            Overlay::Picker(menu) => menu.render(canvas, rect, hit_map, &self.theme),
            Overlay::Models(models) => models.render(canvas, rect, hit_map, &self.theme),
            Overlay::Theme(picker) => picker.render(canvas, rect, hit_map, &self.theme),
            Overlay::Inspector(modal) => modal.render(canvas, rect, hit_map, &self.theme),
            Overlay::Permissions(modal) => modal.render(canvas, rect, hit_map, &self.theme),
            Overlay::SubagentConfig(modal) => modal.render(canvas, rect, hit_map, &self.theme),
            Overlay::Providers(modal) => modal.render(canvas, rect, hit_map, &self.theme),
            Overlay::Accounts(modal) => modal.render(canvas, rect, hit_map, &self.theme),
            Overlay::Resume(modal) => modal.render(canvas, rect, hit_map, &self.theme),
            Overlay::Shortcuts { scroll } => {
                let cursor = self.paint_shortcuts_overlay(*scroll, canvas, rect);
                self.paint_overlay_selection(canvas, rect);
                cursor
            }
            Overlay::Thoughts(view) => {
                thoughts_view::render_thoughts_overlay(view, canvas, rect, hit_map, &self.theme)
            }
            Overlay::ProviderForm(form) => {
                provider_form::render_provider_form(form, canvas, rect, hit_map, &self.theme)
            }
            Overlay::SnippetEditor(editor) => editor.render(canvas, rect, hit_map, &self.theme),
            Overlay::AccountAdd(p) => p.render(canvas, rect, hit_map, &self.theme),
            Overlay::AccountRename(p) => p.render(canvas, rect, hit_map, &self.theme),
            Overlay::HistoryClear(hc) => hc.render(canvas, rect, hit_map, &self.theme),
            Overlay::Alerts(panel) => {
                let cursor = panel.render(&self.alerts, canvas, rect, &self.theme);
                self.paint_overlay_selection(canvas, rect);
                cursor
            }
        }
    }

    fn paint_overlay_selection(&self, canvas: &mut Canvas<'_>, overlay_rect: Rect) {
        let Some(active) = self.frame.active_selection.as_ref() else {
            return;
        };
        let crate::tui::reducer::SelectionTarget::Overlay(sel_rect) = active.target else {
            return;
        };
        let selection = &active.selection;
        if sel_rect.x < overlay_rect.x
            || sel_rect.y < overlay_rect.y
            || sel_rect.right() > overlay_rect.right()
            || sel_rect.bottom() > overlay_rect.bottom()
        {
            return;
        }
        let rel_x = sel_rect.x - overlay_rect.x;
        let rel_y = sel_rect.y - overlay_rect.y;
        let max_w = usize::from(sel_rect.w);
        for row in 0..sel_rect.h {
            if let Some((col, selected)) = selection.fragment_spans(usize::from(row)) {
                if !selected.is_empty() && col < max_w {
                    canvas.draw_line(
                        rel_x + col as u16,
                        rel_y + row,
                        &selected,
                        &self.theme,
                        true,
                    );
                }
            }
        }
    }

    pub(super) fn resolve_popup_rect(
        &self,
        screen: Rect,
        workspace: Rect,
        now: Instant,
    ) -> Option<Rect> {
        if self.has_overlay() {
            return None;
        }
        let placement = alerts::toast_placement(&self.alerts, workspace, now)?;
        let rect = layout::place(screen, workspace, placement);
        (!rect.is_empty()).then_some(rect)
    }

    pub(super) fn paint_active_popup(
        &self,
        now: Instant,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
    ) {
        alerts::paint_toast(&self.alerts, now, canvas, rect, hit_map, &self.theme);
    }
}
