//! Fast standalone full-screen theme previewer backed by `src/tui/themes.json`
//! and optional runtime `<VOLVOXCODE_HOME>/themes.json` overrides.
//!
//! Usage:
//!   make theme
//!   make theme ARGS="path/to/themes.json"
//!   make theme ARGS="--export ~/.volvoxcode/themes.json"
//!   make theme ARGS="--list"
//!   make theme ARGS="--dump volvox"
//!
//! Interactive keys:
//!   Up/Down, j/k, Left/Right, Tab, 1-9 : switch theme
//!   r                                  : hot-reload JSON files from disk (no rebuild!)
//!   q / Esc / Ctrl-C                   : quit

#[allow(dead_code)]
#[path = "../../../src/tui/logo.rs"]
mod logo;

#[allow(dead_code)]
#[path = "../../../src/tui/theme.rs"]
mod theme;

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute, queue,
    style::{
        Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
    },
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use theme::{Theme, ThemeCatalog};

const REPO_THEMES_JSON: &str = "src/tui/themes.json";

#[derive(Clone)]
struct Span {
    text: String,
    fg: Color,
    bg: Color,
    bold: bool,
    italic: bool,
    strike: bool,
}

impl Span {
    fn new(text: impl Into<String>, fg: Color, bg: Color) -> Self {
        Self {
            text: text.into(),
            fg,
            bg,
            bold: false,
            italic: false,
            strike: false,
        }
    }

    fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    fn strike(mut self) -> Self {
        self.strike = true;
        self
    }
}

type Line = Vec<Span>;

fn char_width(ch: char) -> usize {
    let cp = ch as u32;
    if cp < 0x20 || (0x7f..0xa0).contains(&cp) {
        return 0;
    }
    // Hangul, CJK, Fullwidth forms
    if (0x1100..=0x115f).contains(&cp)
        || (0x2e80..=0xa4cf).contains(&cp)
        || (0xac00..=0xd7a3).contains(&cp)
        || (0xf900..=0xfaff).contains(&cp)
        || (0xfe10..=0xfe6f).contains(&cp)
        || (0xff00..=0xff60).contains(&cp)
        || (0xffe0..=0xffe6).contains(&cp)
    {
        2
    } else {
        1
    }
}

fn write_clipped_line<W: Write>(
    w: &mut W,
    line: &[Span],
    width: usize,
    fill_bg: Color,
) -> io::Result<()> {
    let mut used = 0usize;
    let mut trailing_bg = fill_bg;

    for span in line {
        if used >= width {
            break;
        }
        let mut out = String::new();
        for ch in span.text.chars() {
            let cw = char_width(ch);
            if used + cw > width {
                break;
            }
            out.push(ch);
            used += cw;
        }
        if !out.is_empty() {
            queue!(
                w,
                SetAttribute(Attribute::Reset),
                SetForegroundColor(span.fg),
                SetBackgroundColor(span.bg)
            )?;
            if span.bold {
                queue!(w, SetAttribute(Attribute::Bold))?;
            }
            if span.italic {
                queue!(w, SetAttribute(Attribute::Italic))?;
            }
            if span.strike {
                queue!(w, SetAttribute(Attribute::CrossedOut))?;
            }
            queue!(w, Print(&out))?;
            trailing_bg = span.bg;
        }
    }

    if used < width {
        let pad_bg = if line.is_empty() {
            fill_bg
        } else {
            trailing_bg
        };
        // Only extend non-default background for diff lines; normal text pads with theme bg.
        let effective_bg = if pad_bg != fill_bg { pad_bg } else { fill_bg };
        queue!(
            w,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(effective_bg),
            Print(" ".repeat(width - used))
        )?;
    }
    queue!(w, SetAttribute(Attribute::Reset))?;
    Ok(())
}

fn default_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("VOLVOXCODE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
    {
        return PathBuf::from(home).join(".volvoxcode");
    }
    PathBuf::from(".volvoxcode")
}

fn load_preview_catalog(extra_paths: &[PathBuf]) -> ThemeCatalog {
    let mut catalog = ThemeCatalog::builtin();
    let repo_json = Path::new(REPO_THEMES_JSON);
    if repo_json.is_file() {
        catalog.load_file(repo_json);
    }
    let runtime = theme::load_catalog(Some(&default_root()));
    if !runtime.loaded_files.is_empty() {
        for path in &runtime.loaded_files {
            catalog.load_file(path);
        }
    }
    catalog.warnings.extend(runtime.warnings);
    for path in extra_paths {
        catalog.load_file(path);
    }
    catalog
}

fn sync_terminal_bg<W: Write>(w: &mut W, bg: Color) -> io::Result<()> {
    match bg {
        Color::Rgb { r, g, b } => write!(w, "\x1b]11;#{r:02x}{g:02x}{b:02x}\x07"),
        _ => write!(w, "\x1b]111\x07"),
    }
}

struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = write!(out, "\x1b]111\x07");
        let _ = execute!(out, ResetColor, cursor::Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

fn print_usage() {
    println!(
        "Usage:
  make theme
  make theme ARGS=\"[themes.json ...] [theme-id]\"
  make theme ARGS=\"--list\"
  make theme ARGS=\"--dump [theme-id]\"
  make theme ARGS=\"--export <path.json>\"

Runtime file loaded automatically (same as `vxc`):
  <VOLVOXCODE_HOME>/themes.json  (and $VOLVOXCODE_THEMES)"
    );
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(());
    }

    if let Some(pos) = args.iter().position(|a| a == "--export") {
        let Some(target) = args.get(pos + 1) else {
            eprintln!("--export requires a target path (e.g. ~/.volvoxcode/themes.json)");
            std::process::exit(1);
        };
        let path = Path::new(target);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, theme::BUILTIN_THEMES_JSON)?;
        println!(
            "Exported built-in themes to {}. Edit it and press `r` in `make theme` or run `/theme reload` in `vxc`.",
            path.display()
        );
        return Ok(());
    }

    let mut list_mode = false;
    let mut dump_id: Option<String> = None;
    let mut initial_id: Option<String> = None;
    let mut extra_paths: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--list" => list_mode = true,
            "--dump" => {
                if let Some(next) = args.get(i + 1).filter(|s| !s.starts_with('-')) {
                    dump_id = Some(next.clone());
                    i += 1;
                } else {
                    dump_id = Some("volvox".into());
                }
            }
            arg => {
                let p = PathBuf::from(arg);
                if p.exists() || p.extension().and_then(|e| e.to_str()) == Some("json") {
                    extra_paths.push(p);
                } else if initial_id.is_none() {
                    initial_id = Some(arg.to_owned());
                }
            }
        }
        i += 1;
    }

    let mut catalog = load_preview_catalog(&extra_paths);

    if list_mode {
        for (idx, t) in catalog.themes.iter().enumerate() {
            println!(
                "{:>2}. {:<16}  {:<20}  bg={:<7} accent={}",
                idx + 1,
                t.id,
                t.name,
                theme::format_color(t.background),
                theme::format_color(t.accent)
            );
        }
        if !catalog.loaded_files.is_empty() {
            println!("Loaded files:");
            for f in &catalog.loaded_files {
                println!("  - {}", f.display());
            }
        }
        for w in &catalog.warnings {
            eprintln!("warning: {w}");
        }
        return Ok(());
    }

    if let Some(target_id) = dump_id {
        let idx = catalog
            .themes
            .iter()
            .position(|t| t.id == target_id)
            .unwrap_or_else(|| {
                eprintln!("Unknown theme id: {target_id}. Use --list to see available themes.");
                std::process::exit(1);
            });
        let mut out = io::stdout();
        render_fullscreen(&mut out, &catalog, idx, 128, 42, false, None, 0)?;
        queue!(out, ResetColor, Print("\n"))?;
        out.flush()?;
        return Ok(());
    }

    if !io::stdout().is_terminal() {
        let mut out = io::stdout();
        let idx = catalog
            .themes
            .iter()
            .position(|t| t.id == "volvox")
            .unwrap_or(0);
        render_fullscreen(&mut out, &catalog, idx, 128, 42, false, None, 0)?;
        queue!(out, ResetColor, Print("\n"))?;
        out.flush()?;
        return Ok(());
    }

    let mut selected = initial_id
        .as_deref()
        .and_then(|id| catalog.themes.iter().position(|t| t.id == id))
        .or_else(|| catalog.themes.iter().position(|t| t.id == "volvox"))
        .unwrap_or(0);
    let mut status_notice: Option<String> = None;
    let anim_started = Instant::now();
    let mut last_tick: Option<u128> = None;
    let mut needs_redraw = true;
    let mut last_size = (0usize, 0usize);

    terminal::enable_raw_mode()?;
    let _guard = TermGuard;
    let mut out = io::stdout();
    let mut frame_buf: Vec<u8> = Vec::with_capacity(32 * 1024);
    execute!(out, EnterAlternateScreen, cursor::Hide)?;
    let mut last_osc_bg: Option<Color> = None;

    loop {
        let elapsed_ms = anim_started.elapsed().as_millis();
        let tick = elapsed_ms / logo::LOGO_FRAME_MS;
        if needs_redraw {
            let (cols, rows) = terminal::size().unwrap_or((120, 40));
            last_size = (cols as usize, rows as usize);
            let cur_bg = catalog.themes[selected].background;
            if last_osc_bg != Some(cur_bg) {
                sync_terminal_bg(&mut out, cur_bg)?;
                last_osc_bg = Some(cur_bg);
            }
            frame_buf.clear();
            render_fullscreen(
                &mut frame_buf,
                &catalog,
                selected,
                last_size.0,
                last_size.1,
                true,
                status_notice.as_deref(),
                elapsed_ms,
            )?;
            out.write_all(&frame_buf)?;
            out.flush()?;
            last_tick = Some(tick);
            needs_redraw = false;
        } else if last_tick != Some(tick) {
            // Fast path: repaint only the bottom Volvox Animation Gallery rows in-place.
            frame_buf.clear();
            render_gallery_patch(
                &mut frame_buf,
                &catalog.themes[selected],
                last_size.0,
                last_size.1,
                elapsed_ms,
            )?;
            if !frame_buf.is_empty() {
                out.write_all(&frame_buf)?;
                out.flush()?;
            }
            last_tick = Some(tick);
        }

        if !event::poll(Duration::from_millis(40))? {
            continue;
        }

        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                needs_redraw = true;
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                    KeyCode::Char('r') => {
                        let current_id = catalog.themes[selected].id.clone();
                        catalog = load_preview_catalog(&extra_paths);
                        selected = catalog
                            .themes
                            .iter()
                            .position(|t| t.id == current_id)
                            .unwrap_or(0);
                        status_notice = Some(if let Some(w) = catalog.warnings.first() {
                            format!("Reload warning: {w}")
                        } else if catalog.loaded_files.is_empty() {
                            "Reloaded (embedded themes.json)".into()
                        } else {
                            format!("Reloaded {} file(s)", catalog.loaded_files.len())
                        });
                    }
                    KeyCode::Up | KeyCode::Char('k') | KeyCode::Left | KeyCode::Char('h') => {
                        status_notice = None;
                        selected = if selected == 0 {
                            catalog.themes.len() - 1
                        } else {
                            selected - 1
                        };
                    }
                    KeyCode::Down
                    | KeyCode::Char('j')
                    | KeyCode::Right
                    | KeyCode::Char('l')
                    | KeyCode::Tab => {
                        status_notice = None;
                        selected = (selected + 1) % catalog.themes.len();
                    }
                    KeyCode::Char(c @ '1'..='9') => {
                        status_notice = None;
                        let idx = (c as usize) - ('1' as usize);
                        if idx < catalog.themes.len() {
                            selected = idx;
                        }
                    }
                    _ => {}
                }
            }
            Event::Resize(_, _) => {
                needs_redraw = true;
            }
            _ => {}
        }
    }

    Ok(())
}

fn build_left_pane(t: &Theme) -> Vec<Line> {
    let bg = t.background;
    let s = &t.syntax;

    let info_rows: [Vec<Span>; 4] = [
        vec![
            Span::new("volvoxcode X.Y.Z", t.text, bg).bold(),
            Span::new(" (ui)", t.muted, bg),
        ],
        vec![Span::new("provider · default", t.muted, bg)],
        vec![Span::new("volvox-coder (high)", t.text, bg)],
        vec![Span::new("~/workspace/volvox-demo", t.muted, bg)],
    ];
    let total_banner_rows = logo::LOGO_ROWS.len().max(info_rows.len());
    let empty_logo_pad = " ".repeat(logo::LOGO_WIDTH);

    let mut lines: Vec<Line> = Vec::with_capacity(total_banner_rows + 36);
    for idx in 0..total_banner_rows {
        let mut line = vec![Span::new("  ", t.text, bg)];
        if let Some(logo_row) = logo::LOGO_ROWS.get(idx) {
            for seg in *logo_row {
                let fg = match seg.style.rgb {
                    Some((r, g, b)) => Color::Rgb { r, g, b },
                    None => t.text,
                };
                let span = Span::new(seg.text, fg, bg);
                line.push(if seg.style.bold { span.bold() } else { span });
            }
        } else {
            line.push(Span::new(empty_logo_pad.clone(), t.text, bg));
        }
        if let Some(info_spans) = info_rows.get(idx) {
            line.push(Span::new("     ", t.text, bg));
            line.extend(info_spans.iter().cloned());
        }
        lines.push(line);
    }

    lines.extend([
        vec![],
        // User prompt (English default)
        vec![
            Span::new(" › ", t.accent, bg).bold(),
            Span::new(
                "Review the color palette and verify Rust, JSON, and Diff readability",
                t.text,
                bg,
            ),
        ],
        vec![],
        // Markdown headings, emphasis, inline code, badges, blockquote
        vec![
            Span::new(" # ", t.heading, bg).bold(),
            Span::new("Palette & Readability Check", t.heading, bg).bold(),
            Span::new("  ", t.text, bg),
            Span::new(" MATCH ", s.match_fg, s.match_bg).bold(),
        ],
        vec![
            Span::new(" Regular prose with ", t.text, bg),
            Span::new("bold text", t.text, bg).bold(),
            Span::new(", ", t.text, bg),
            Span::new("italic", t.text, bg).italic(),
            Span::new(", ", t.text, bg),
            Span::new("strikethrough", t.muted, bg).strike(),
            Span::new(", and ", t.text, bg),
            Span::new("`src/tui/themes.json`", t.code, bg),
            Span::new(".", t.text, bg),
        ],
        vec![
            Span::new(" ▎ ", t.subtle, bg),
            Span::new("i18n: ", t.accent, bg).bold(),
            Span::new(
                "한국어 · 日本語 · 中文 · Café · naïve · Привет · λx.x",
                t.muted,
                bg,
            ),
        ],
        vec![
            Span::new(" ▎ ", t.subtle, bg),
            Span::new("Tip: ", t.accent, bg).bold(),
            Span::new("Save ", t.muted, bg),
            Span::new("themes.json", t.code, bg),
            Span::new(" and press ", t.muted, bg),
            Span::new("r", t.code, bg).bold(),
            Span::new(" to hot-reload without rebuilding.", t.muted, bg),
        ],
        vec![
            Span::new("  • ", t.accent, bg),
            Span::new("✓ cargo test --lib tui::theme ", t.highlight, bg).bold(),
            Span::new("(3 passed in 0.00s)", t.muted, bg),
        ],
        vec![
            Span::new("  • ", t.accent, bg),
            Span::new("✗ error[E0308]: ", t.danger, bg).bold(),
            Span::new("mismatched types: expected ", t.text, bg),
            Span::new("Theme", s.ty, bg),
            Span::new(", found ", t.text, bg),
            Span::new("&str", s.ty, bg),
        ],
        vec![],
        // Markdown table
        vec![Span::new(
            " ┌────────────┬───────────┬──────────────────────────┐",
            t.subtle,
            bg,
        )],
        vec![
            Span::new(" │ ", t.subtle, bg),
            Span::new("Component ", t.heading, bg).bold(),
            Span::new(" │ ", t.subtle, bg),
            Span::new("Status   ", t.heading, bg).bold(),
            Span::new(" │ ", t.subtle, bg),
            Span::new("Notes                   ", t.heading, bg).bold(),
            Span::new(" │", t.subtle, bg),
        ],
        vec![Span::new(
            " ├────────────┼───────────┼──────────────────────────┤",
            t.subtle,
            bg,
        )],
        vec![
            Span::new(" │ ", t.subtle, bg),
            Span::new("themes.json", t.code, bg),
            Span::new("│ ", t.subtle, bg),
            Span::new("✓ embedded", t.highlight, bg),
            Span::new("│ ", t.subtle, bg),
            Span::new("Single JSON source      ", t.text, bg),
            Span::new(" │", t.subtle, bg),
        ],
        vec![
            Span::new(" │ ", t.subtle, bg),
            Span::new("/theme     ", t.code, bg),
            Span::new("│ ", t.subtle, bg),
            Span::new("● live    ", t.accent, bg),
            Span::new("│ ", t.subtle, bg),
            Span::new("Hot reload via /reload  ", t.muted, bg),
            Span::new(" │", t.subtle, bg),
        ],
        vec![Span::new(
            " └────────────┴───────────┴──────────────────────────┘",
            t.subtle,
            bg,
        )],
        vec![],
        // Rust code block
        vec![
            Span::new(" ## ", t.heading, bg).bold(),
            Span::new("Rust Syntax Sample", t.heading, bg).bold(),
            Span::new("  ", t.text, bg),
            Span::new("src/tui/theme.rs", t.muted, bg),
        ],
        vec![
            Span::new("  1 │ ", t.subtle, bg),
            Span::new(
                "// Volvox colony loader — checks every syntax token",
                s.comment,
                bg,
            )
            .italic(),
        ],
        vec![
            Span::new("  2 │ ", t.subtle, bg),
            Span::new("#[derive(", s.macro_call, bg),
            Span::new("Clone", s.ty, bg),
            Span::new(", ", t.text, bg),
            Span::new("Debug", s.ty, bg),
            Span::new(", ", t.text, bg),
            Span::new("PartialEq", s.ty, bg),
            Span::new(")]", s.macro_call, bg),
        ],
        vec![
            Span::new("  3 │ ", t.subtle, bg),
            Span::new("pub struct ", s.keyword, bg),
            Span::new("ThemeCatalog", s.ty, bg),
            Span::new(" { ", t.text, bg),
            Span::new("pub ", s.keyword, bg),
            Span::new("themes", s.property, bg),
            Span::new(": ", s.operator, bg),
            Span::new("Vec", s.ty, bg),
            Span::new("<", s.operator, bg),
            Span::new("Theme", s.ty, bg),
            Span::new("> }", t.text, bg),
        ],
        vec![
            Span::new("  4 │ ", t.subtle, bg),
            Span::new("pub fn ", s.keyword, bg),
            Span::new("resolve_theme", s.function, bg),
            Span::new("(", t.text, bg),
            Span::new("id", s.property, bg),
            Span::new(": &", s.operator, bg),
            Span::new("str", s.ty, bg),
            Span::new(", ", t.text, bg),
            Span::new("limit", s.property, bg),
            Span::new(": ", s.operator, bg),
            Span::new("usize", s.ty, bg),
            Span::new(") -> ", s.operator, bg),
            Span::new("Option", s.ty, bg),
            Span::new("<", s.operator, bg),
            Span::new("Theme", s.ty, bg),
            Span::new("> {", t.text, bg),
        ],
        vec![
            Span::new("  5 │ ", t.subtle, bg),
            Span::new("    let ", s.keyword, bg),
            Span::new("max_retries ", t.text, bg),
            Span::new("= ", s.operator, bg),
            Span::new("3", s.constant, bg),
            Span::new("usize", s.ty, bg),
            Span::new("; ", t.text, bg),
            Span::new("let ", s.keyword, bg),
            Span::new("enabled ", t.text, bg),
            Span::new("= ", s.operator, bg),
            Span::new("true", s.constant, bg),
            Span::new(";", t.text, bg),
        ],
        vec![
            Span::new("  6 │ ", t.subtle, bg),
            Span::new("    if ", s.keyword, bg),
            Span::new("enabled ", t.text, bg),
            Span::new("&& ", s.operator, bg),
            Span::new("limit ", t.text, bg),
            Span::new("> ", s.operator, bg),
            Span::new("0", s.constant, bg),
            Span::new(" {", t.text, bg),
        ],
        vec![
            Span::new("  7 │ ", t.subtle, bg),
            Span::new("        eprintln!", s.macro_call, bg),
            Span::new("(", t.text, bg),
            Span::new(
                "\"loading theme '{id}' (retries={max_retries})\"",
                s.string,
                bg,
            ),
            Span::new(");", t.text, bg),
        ],
        vec![
            Span::new("  8 │ ", t.subtle, bg),
            Span::new("    }", t.text, bg),
        ],
        vec![
            Span::new("  9 │ ", t.subtle, bg),
            Span::new("    THEMES", s.constant, bg),
            Span::new(".", s.operator, bg),
            Span::new("iter", s.function, bg),
            Span::new("().", s.operator, bg),
            Span::new("find", s.function, bg),
            Span::new("(|t| t.", t.text, bg),
            Span::new("id ", s.property, bg),
            Span::new("== ", s.operator, bg),
            Span::new("id", s.property, bg),
            Span::new(").", s.operator, bg),
            Span::new("cloned", s.function, bg),
            Span::new("()", t.text, bg),
        ],
        vec![
            Span::new(" 10 │ ", t.subtle, bg),
            Span::new("}", t.text, bg),
        ],
        vec![],
        // JSON / Shell snippet
        vec![
            Span::new(" ## ", t.heading, bg).bold(),
            Span::new("JSON & Shell Output", t.heading, bg).bold(),
        ],
        vec![
            Span::new("  $ ", t.accent, bg).bold(),
            Span::new("jq ", s.function, bg),
            Span::new("'.[] | {id, bg: .background}' ", s.string, bg),
            Span::new("src/tui/themes.json", t.code, bg),
        ],
        vec![
            Span::new("  { ", t.text, bg),
            Span::new("\"id\"", s.property, bg),
            Span::new(": ", s.operator, bg),
            Span::new(format!("\"{}\"", t.id), s.string, bg),
            Span::new(", ", t.text, bg),
            Span::new("\"bg\"", s.property, bg),
            Span::new(": ", s.operator, bg),
            Span::new(
                format!("\"{}\"", theme::format_color(t.background)),
                s.string,
                bg,
            ),
            Span::new(", ", t.text, bg),
            Span::new("\"ok\"", s.property, bg),
            Span::new(": ", s.operator, bg),
            Span::new("true", s.constant, bg),
            Span::new(" }", t.text, bg),
        ],
        vec![
            Span::new("  [16:38:01 ", t.muted, bg),
            Span::new("INFO", t.highlight, bg).bold(),
            Span::new("] ", t.muted, bg),
            Span::new("daemon ready on ", t.text, bg),
            Span::new("127.0.0.1:8787", t.code, bg),
            Span::new(" (latency ", t.muted, bg),
            Span::new("1.4ms", s.constant, bg),
            Span::new(")", t.muted, bg),
        ],
        vec![
            Span::new("  [16:38:02 ", t.muted, bg),
            Span::new("WARN", t.heading, bg).bold(),
            Span::new("] ", t.muted, bg),
            Span::new("sandbox denied outbound connect to ", t.text, bg),
            Span::new("example.invalid:443", t.danger, bg),
        ],
    ]);
    lines
}

/// Readable foreground for a solid colored pill: prefers the theme background
/// (dark-on-bright look), falling back to black/white when the background is
/// `reset` or lacks WCAG 4.5:1 contrast.
fn pill_fg(t: &Theme, pill: Color) -> Color {
    fn lum(c: Color) -> Option<f64> {
        let Color::Rgb { r, g, b } = c else {
            return None;
        };
        let ch = |v: u8| {
            let x = f64::from(v) / 255.0;
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        };
        Some(0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b))
    }
    let Some(p) = lum(pill) else {
        return Color::Black;
    };
    let ratio = |l: f64| (p.max(l) + 0.05) / (p.min(l) + 0.05);
    if let Some(b) = lum(t.background) {
        if ratio(b) >= 4.5 {
            return t.background;
        }
    }
    if ratio(0.0) >= ratio(1.0) {
        Color::Black
    } else {
        Color::White
    }
}

fn build_right_pane(t: &Theme, catalog: &ThemeCatalog, selected: usize) -> Vec<Line> {
    let bg = t.background;
    let s = &t.syntax;
    let add_bg = s.diff_added_bg;
    let rem_bg = s.diff_removed_bg;

    let mut lines = vec![
        // Section 1: Unified Diff with syntax tokens inside diff backgrounds
        vec![
            Span::new(" ## ", t.heading, bg).bold(),
            Span::new("Unified Diff (Syntax on Diff BG)", t.heading, bg).bold(),
        ],
        vec![
            Span::new(" @@ ", t.accent, bg),
            Span::new("-12,5 +12,6 @@ src/tui/themes.json", t.muted, bg),
        ],
        vec![
            Span::new("  12   ", t.muted, bg),
            Span::new("  {", t.text, bg),
        ],
        vec![
            Span::new("  13 - ", t.danger, rem_bg).bold(),
            Span::new("    \"id\"", s.property, rem_bg),
            Span::new(": ", s.operator, rem_bg),
            Span::new("\"ocean-slate\"", s.string, rem_bg),
            Span::new(",", t.text, rem_bg),
        ],
        vec![
            Span::new("  14 - ", t.danger, rem_bg).bold(),
            Span::new("    \"accent\"", s.property, rem_bg),
            Span::new(": ", s.operator, rem_bg),
            Span::new("\"#62bfff\"", s.string, rem_bg),
            Span::new("  ", t.text, rem_bg),
            Span::new("// previous accent", s.comment, rem_bg),
        ],
        vec![
            Span::new("  13 + ", t.highlight, add_bg).bold(),
            Span::new("    \"id\"", s.property, add_bg),
            Span::new(": ", s.operator, add_bg),
            Span::new("\"volvox\"", s.string, add_bg),
            Span::new(",", t.text, add_bg),
        ],
        vec![
            Span::new("  14 + ", t.highlight, add_bg).bold(),
            Span::new("    \"accent\"", s.property, add_bg),
            Span::new(": ", s.operator, add_bg),
            Span::new("\"#47c983\"", s.string, add_bg),
            Span::new("  ", t.text, add_bg),
            Span::new("// volvox emerald", s.comment, add_bg),
        ],
        vec![
            Span::new("  15 + ", t.highlight, add_bg).bold(),
            Span::new("    \"background\"", s.property, add_bg),
            Span::new(": ", s.operator, add_bg),
            Span::new("\"#141b18\"", s.string, add_bg),
        ],
        vec![
            Span::new("  16   ", t.muted, bg),
            Span::new("  },", t.text, bg),
        ],
        vec![],
        // Section 2: Interactive /theme Menu & Selection preview
        vec![
            Span::new(" ## ", t.heading, bg).bold(),
            Span::new("Menu & Selection Contrast", t.heading, bg).bold(),
        ],
    ];

    for (idx, item) in catalog.themes.iter().enumerate() {
        if idx == selected {
            lines.push(vec![
                Span::new(" ", t.text, bg),
                Span::new(
                    format!(" › {:<16} ({}) ", item.name, item.id),
                    t.selected_text,
                    t.selected_background,
                )
                .bold(),
            ]);
        } else {
            lines.push(vec![
                Span::new("   ", t.text, bg),
                Span::new(format!("{:<16}", item.name), t.text, bg),
                Span::new(format!(" ({})", item.id), t.muted, bg),
            ]);
        }
    }

    lines.push(vec![]);

    // Section 3: Tool Approval / Action Badges
    lines.push(vec![
        Span::new(" ## ", t.heading, bg).bold(),
        Span::new("Tool Approval & Search", t.heading, bg).bold(),
    ]);
    lines.push(vec![
        Span::new(" ⚙ ", t.accent, bg).bold(),
        Span::new("shell_exec ", t.code, bg),
        Span::new("cargo test --lib tui::theme", t.text, bg),
    ]);
    lines.push(vec![
        Span::new("   ", t.text, bg),
        Span::new(" [Y] Approve ", pill_fg(t, t.highlight), t.highlight).bold(),
        Span::new("  ", t.text, bg),
        Span::new(" [A] Always ", pill_fg(t, t.accent), t.accent).bold(),
        Span::new("  ", t.text, bg),
        Span::new(" [N] Reject ", pill_fg(t, t.danger), t.danger).bold(),
    ]);
    lines.push(vec![
        Span::new("   Search: ", t.muted, bg),
        Span::new("volvox", s.match_fg, s.match_bg).bold(),
        Span::new("_colony_theme  ", t.text, bg),
        Span::new("3/12 matches", t.muted, bg),
    ]);
    lines.push(vec![]);

    // Section 4: Complete Palette Swatch Matrix
    lines.push(vec![
        Span::new(" ## ", t.heading, bg).bold(),
        Span::new("Color Tokens", t.heading, bg).bold(),
        Span::new("  (UI + Syntax)", t.muted, bg),
    ]);

    let ui_pairs: [(&str, Color, &str, Color); 6] = [
        ("bg", t.background, "text", t.text),
        ("muted", t.muted, "subtle", t.subtle),
        ("accent", t.accent, "heading", t.heading),
        ("code", t.code, "highlight", t.highlight),
        ("danger", t.danger, "sel_bg", t.selected_background),
        ("sel_fg", t.selected_text, "match_bg", s.match_bg),
    ];
    for (n1, c1, n2, c2) in ui_pairs {
        lines.push(vec![
            Span::new("  ", t.text, bg),
            Span::new("██", c1, bg),
            Span::new(
                format!(" {:<8} {:<7}  ", n1, theme::format_color(c1)),
                t.muted,
                bg,
            ),
            Span::new("██", c2, bg),
            Span::new(
                format!(" {:<8} {:<7}", n2, theme::format_color(c2)),
                t.muted,
                bg,
            ),
        ]);
    }

    lines.push(vec![Span::new(
        "  ──────────────────────────────────────────",
        t.subtle,
        bg,
    )]);

    let syn_pairs: [(&str, Color, &str, Color); 6] = [
        ("keyword", s.keyword, "string", s.string),
        ("comment", s.comment, "ty", s.ty),
        ("function", s.function, "constant", s.constant),
        ("operator", s.operator, "property", s.property),
        ("macro", s.macro_call, "match_fg", s.match_fg),
        ("diff_add", s.diff_added_bg, "diff_rem", s.diff_removed_bg),
    ];
    for (n1, c1, n2, c2) in syn_pairs {
        lines.push(vec![
            Span::new("  ", t.text, bg),
            Span::new("██", c1, bg),
            Span::new(
                format!(" {:<8} {:<7}  ", n1, theme::format_color(c1)),
                t.muted,
                bg,
            ),
            Span::new("██", c2, bg),
            Span::new(
                format!(" {:<8} {:<7}", n2, theme::format_color(c2)),
                t.muted,
                bg,
            ),
        ]);
    }

    lines
}

const GALLERY_HEIGHT: usize = 7; // 1 divider + 1 label row + 5 logo rows

/// Returns the starting screen row of the Volvox Animation Gallery if the terminal
/// is tall enough to show it above the pinned 3-row footer.
fn gallery_start_row(height: usize) -> Option<usize> {
    if height < 26 {
        None
    } else {
        Some(height - 3 - GALLERY_HEIGHT)
    }
}

/// Builds the 6 dynamic rows of the gallery: 1 label row + 5 logo rows showing
/// 1 auto-transitioning Volvox + all individual Volvox behaviors side-by-side.
fn build_gallery_dynamic_rows(t: &Theme, elapsed_ms: u128) -> Vec<Line> {
    let bg = t.background;
    let auto_mode = logo::current_auto_behavior(elapsed_ms);
    let mut frames: Vec<Vec<Vec<logo::OwnedLogoSpan>>> =
        Vec::with_capacity(1 + logo::ALL_BEHAVIORS.len());
    frames.push(logo::render_animated_logo(elapsed_ms));
    for &b in &logo::ALL_BEHAVIORS {
        frames.push(logo::render_behavior_logo(b, elapsed_ms));
    }

    let mut label_line = vec![
        Span::new("  ", t.text, bg),
        Span::new(
            format!("{:<12}", format!("Auto·{}", auto_mode.label())),
            t.accent,
            bg,
        )
        .bold(),
        Span::new(" │  ", t.subtle, bg),
    ];
    for (idx, &b) in logo::ALL_BEHAVIORS.iter().enumerate() {
        let is_active = b == auto_mode;
        let lbl = format!("{:<10}", b.label());
        label_line.push(if is_active {
            Span::new(lbl, t.highlight, bg).bold()
        } else {
            Span::new(lbl, t.muted, bg)
        });
        if idx + 1 < logo::ALL_BEHAVIORS.len() {
            label_line.push(Span::new("  ", t.text, bg));
        }
    }

    let mut rows = Vec::with_capacity(1 + logo::LOGO_HEIGHT);
    rows.push(label_line);
    for r in 0..logo::LOGO_HEIGHT {
        let mut line = vec![Span::new("  ", t.text, bg)];
        for (slot, frame) in frames.iter().enumerate() {
            if let Some(logo_row) = frame.get(r) {
                for seg in logo_row {
                    let fg = match seg.style.rgb {
                        Some((cr, cg, cb)) => Color::Rgb {
                            r: cr,
                            g: cg,
                            b: cb,
                        },
                        None => t.text,
                    };
                    let span = Span::new(seg.text.as_str(), fg, bg);
                    line.push(if seg.style.bold { span.bold() } else { span });
                }
            }
            if slot == 0 {
                line.push(Span::new("   │  ", t.subtle, bg));
            } else if slot < frames.len() - 1 {
                line.push(Span::new("  ", t.text, bg));
            }
        }
        rows.push(line);
    }
    rows
}

/// Fast partial repaint of only the 6 dynamic gallery rows (labels + 5 logo rows).
fn render_gallery_patch<W: Write>(
    w: &mut W,
    t: &Theme,
    width: usize,
    height: usize,
    elapsed_ms: u128,
) -> io::Result<()> {
    let Some(start_y) = gallery_start_row(height) else {
        return Ok(());
    };
    let width = width.max(40);
    let bg = t.background;
    let dyn_rows = build_gallery_dynamic_rows(t, elapsed_ms);
    for (offset, line) in dyn_rows.iter().enumerate() {
        queue!(w, cursor::MoveTo(0, (start_y + 1 + offset) as u16))?;
        write_clipped_line(w, line, width, bg)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_fullscreen<W: Write>(
    w: &mut W,
    catalog: &ThemeCatalog,
    selected: usize,
    width: usize,
    height: usize,
    interactive: bool,
    status_notice: Option<&str>,
    elapsed_ms: u128,
) -> io::Result<()> {
    let t = &catalog.themes[selected];
    let bg = t.background;
    let width = width.max(40);
    let height = height.max(12);
    let divider = "─".repeat(width);

    if interactive {
        queue!(
            w,
            SetBackgroundColor(bg),
            SetForegroundColor(t.text),
            cursor::MoveTo(0, 0),
            Clear(ClearType::FromCursorDown)
        )?;
    }

    let mut frame: Vec<Line> = Vec::with_capacity(height);

    // Row 0: Title bar
    let mut header = vec![
        Span::new(" /theme preview  ", t.accent, bg).bold(),
        Span::new(&t.name, t.heading, bg).bold(),
        Span::new(format!(" ({})", t.id), t.muted, bg),
    ];
    header.push(Span::new(
        if interactive {
            "   [↑/↓ j/k 1-9: switch · r: reload · q: quit]"
        } else {
            "   [static dump]"
        },
        t.subtle,
        bg,
    ));
    frame.push(header);

    // Row 1: Theme switcher pills
    let mut pills = vec![Span::new(" ", t.text, bg)];
    for (i, item) in catalog.themes.iter().enumerate() {
        let label = format!(" {}:{} ", i + 1, item.id);
        if i == selected {
            pills.push(Span::new(label, t.selected_text, t.selected_background).bold());
        } else {
            pills.push(Span::new(label, t.muted, bg));
        }
        pills.push(Span::new(" ", t.text, bg));
    }
    frame.push(pills);

    // Row 2: Top divider
    frame.push(vec![Span::new(&divider, t.subtle, bg)]);

    // Body rows (fills exact available height between header and optional gallery + pinned footer)
    let show_gallery = gallery_start_row(height).is_some();
    let gallery_h = if show_gallery { GALLERY_HEIGHT } else { 0 };
    let body_rows = height.saturating_sub(6 + gallery_h);
    let left_lines = build_left_pane(t);
    let right_lines = build_right_pane(t, catalog, selected);
    let split = width >= 96;

    if split {
        let left_w = (width * 54 / 100).max(48);
        let right_w = width.saturating_sub(left_w + 1);

        for r in 0..body_rows {
            let mut combined: Line = Vec::new();
            let l_spans = left_lines.get(r).map(Vec::as_slice).unwrap_or(&[]);
            let r_spans = right_lines.get(r).map(Vec::as_slice).unwrap_or(&[]);

            // Clip & pad left pane to exact `left_w`
            let mut l_used = 0usize;
            for sp in l_spans {
                if l_used >= left_w {
                    break;
                }
                let mut text = String::new();
                for ch in sp.text.chars() {
                    let cw = char_width(ch);
                    if l_used + cw > left_w {
                        break;
                    }
                    text.push(ch);
                    l_used += cw;
                }
                if !text.is_empty() {
                    let mut copy = sp.clone();
                    copy.text = text;
                    combined.push(copy);
                }
            }
            if l_used < left_w {
                combined.push(Span::new(" ".repeat(left_w - l_used), t.text, bg));
            }

            // Center vertical divider
            combined.push(Span::new("│", t.subtle, bg));

            // Clip & pad right pane to exact `right_w`
            let mut r_used = 0usize;
            let mut r_trail_bg = bg;
            for sp in r_spans {
                if r_used >= right_w {
                    break;
                }
                let mut text = String::new();
                for ch in sp.text.chars() {
                    let cw = char_width(ch);
                    if r_used + cw > right_w {
                        break;
                    }
                    text.push(ch);
                    r_used += cw;
                }
                if !text.is_empty() {
                    let mut copy = sp.clone();
                    copy.text = text;
                    r_trail_bg = copy.bg;
                    combined.push(copy);
                }
            }
            if r_used < right_w {
                combined.push(Span::new(" ".repeat(right_w - r_used), t.text, r_trail_bg));
            }

            frame.push(combined);
        }
    } else {
        let mut stacked = left_lines;
        stacked.push(vec![Span::new(&divider, t.subtle, bg)]);
        stacked.extend(right_lines);
        for r in 0..body_rows {
            frame.push(stacked.get(r).cloned().unwrap_or_default());
        }
    }

    if show_gallery {
        frame.push(vec![Span::new(&divider, t.subtle, bg)]);
        frame.extend(build_gallery_dynamic_rows(t, elapsed_ms));
    }

    // Bottom 3 pinned rows: divider + composer + status footer
    frame.push(vec![Span::new(&divider, t.subtle, bg)]);
    frame.push(vec![
        Span::new(" > ", t.accent, bg).bold(),
        Span::new("/theme ", t.text, bg),
        Span::new(&t.id, t.code, bg),
        Span::new(
            "   # Edit src/tui/themes.json and press r to hot-reload",
            t.syntax.comment,
            bg,
        ),
    ]);

    let footer_text = if let Some(note) = status_notice {
        format!(" {note}")
    } else {
        format!(
            " READY · theme={} ({}) · {}x{} · bg={} · accent={} · files={}",
            t.name,
            t.id,
            width,
            height,
            theme::format_color(t.background),
            theme::format_color(t.accent),
            catalog.loaded_files.len()
        )
    };
    frame.push(vec![Span::new(footer_text, t.muted, bg)]);

    for (row_idx, line) in frame.iter().enumerate().take(height) {
        let is_last_row = row_idx + 1 == height;
        let row_width = if interactive && is_last_row {
            // Avoid writing into the bottom-right corner cell, which triggers a 1-row
            // auto-wrap scroll in VTE/GNOME Terminal and exposes a default-colored line.
            width.saturating_sub(1)
        } else {
            width
        };
        if interactive {
            queue!(w, cursor::MoveTo(0, row_idx as u16))?;
        }
        write_clipped_line(w, line, row_width, bg)?;
        if interactive && is_last_row {
            queue!(w, SetBackgroundColor(bg), Clear(ClearType::UntilNewLine))?;
        }
        if !interactive && !is_last_row {
            queue!(w, Print("\n"))?;
        }
    }

    Ok(())
}
