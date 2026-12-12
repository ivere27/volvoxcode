//! Terminal palettes backed by a single JSON schema.
//!
//! Built-in palettes are embedded from `src/tui/themes.json` via `include_str!`.
//! At runtime, `<VOLVOXCODE_HOME>/themes.json` (and optionally `$VOLVOXCODE_THEMES`)
//! can override built-in IDs or add custom palettes without rebuilding.
//! Descriptions and upstream references are in `docs/themes.md`.
use crossterm::style::Color;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub const BUILTIN_THEMES_JSON: &str = include_str!("themes.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxPalette {
    pub keyword: Color,
    pub string: Color,
    pub comment: Color,
    pub ty: Color,
    pub function: Color,
    pub constant: Color,
    pub operator: Color,
    pub property: Color,
    pub macro_call: Color,
    pub diff_added_bg: Color,
    pub diff_removed_bg: Color,
    pub match_fg: Color,
    pub match_bg: Color,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    pub id: String,
    pub name: String,
    pub background: Color,
    pub text: Color,
    pub muted: Color,
    pub subtle: Color,
    pub accent: Color,
    pub prompt: Color,
    pub heading: Color,
    pub code: Color,
    pub highlight: Color,
    pub danger: Color,
    pub selected_text: Color,
    pub selected_background: Color,
    pub syntax: SyntaxPalette,
}

#[derive(Clone, Debug, Default)]
pub struct ThemeCatalog {
    pub themes: Vec<Theme>,
    pub loaded_files: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl ThemeCatalog {
    pub fn builtin() -> Self {
        Self {
            themes: builtin_themes(),
            loaded_files: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn find(&self, id: &str) -> Option<Theme> {
        self.themes.iter().find(|t| t.id == id).cloned()
    }

    pub fn default_theme(&self) -> Theme {
        self.themes.first().cloned().unwrap_or_else(default_theme)
    }

    pub fn merge_theme(&mut self, theme: Theme) {
        if let Some(existing) = self.themes.iter_mut().find(|t| t.id == theme.id) {
            *existing = theme;
        } else {
            self.themes.push(theme);
        }
    }

    pub fn load_file(&mut self, path: &Path) {
        if !path.is_file() {
            return;
        }
        match load_themes_from_file(path) {
            Ok(loaded) => {
                if !loaded.is_empty() {
                    self.loaded_files.push(path.to_path_buf());
                    for theme in loaded {
                        self.merge_theme(theme);
                    }
                }
            }
            Err(err) => {
                self.warnings.push(format!("{}: {err}", path.display()));
            }
        }
    }
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb {
        r: (hex >> 16) as u8,
        g: (hex >> 8) as u8,
        b: hex as u8,
    }
}

fn fallback_base_theme() -> Theme {
    Theme {
        id: "terminal".into(),
        name: "Terminal default".into(),
        background: Color::Reset,
        text: Color::Reset,
        muted: rgb(0x9ca3af),
        subtle: rgb(0x52525b),
        accent: rgb(0x60a5fa),
        prompt: rgb(0x8ab4f8),
        heading: rgb(0x60a5fa),
        code: rgb(0x67e8f9),
        highlight: rgb(0x4ade80),
        danger: rgb(0xf87171),
        selected_text: Color::Black,
        selected_background: rgb(0x60a5fa),
        syntax: SyntaxPalette {
            keyword: rgb(0xc084fc),
            string: rgb(0x86efac),
            comment: rgb(0x6b7280),
            ty: rgb(0xfbbf24),
            function: rgb(0x60a5fa),
            constant: rgb(0xfb923c),
            operator: rgb(0x94a3b8),
            property: rgb(0x67e8f9),
            macro_call: rgb(0xf472b6),
            diff_added_bg: rgb(0x132a1e),
            diff_removed_bg: rgb(0x32181d),
            match_fg: rgb(0x0b0f17),
            match_bg: rgb(0xfacc15),
        },
    }
}

fn cached_builtins() -> &'static [Theme] {
    static BUILTINS: OnceLock<Vec<Theme>> = OnceLock::new();
    BUILTINS.get_or_init(|| {
        parse_themes_json(BUILTIN_THEMES_JSON).expect("embedded src/tui/themes.json must be valid")
    })
}

pub fn builtin_themes() -> Vec<Theme> {
    cached_builtins().to_vec()
}

pub fn default_theme() -> Theme {
    cached_builtins()
        .first()
        .cloned()
        .unwrap_or_else(fallback_base_theme)
}

#[allow(dead_code)]
pub fn find(id: &str) -> Option<Theme> {
    cached_builtins().iter().find(|t| t.id == id).cloned()
}

/// Load embedded built-in themes merged with optional runtime overrides from
/// `<root>/themes.json` and `$VOLVOXCODE_THEMES`.
///
/// Passing `None` returns only built-in themes (useful for hermetic tests).
pub fn load_catalog(root: Option<&Path>) -> ThemeCatalog {
    let mut catalog = ThemeCatalog::builtin();
    let Some(root) = root else {
        return catalog;
    };
    let runtime_file = root.join("themes.json");
    if runtime_file.is_file() {
        catalog.load_file(&runtime_file);
    }
    if let Some(env_path) = std::env::var_os("VOLVOXCODE_THEMES").filter(|v| !v.is_empty()) {
        catalog.load_file(Path::new(&env_path));
    }
    catalog
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SyntaxSpec {
    keyword: Option<String>,
    string: Option<String>,
    comment: Option<String>,
    #[serde(alias = "type")]
    ty: Option<String>,
    function: Option<String>,
    constant: Option<String>,
    operator: Option<String>,
    property: Option<String>,
    macro_call: Option<String>,
    diff_added_bg: Option<String>,
    diff_removed_bg: Option<String>,
    match_fg: Option<String>,
    match_bg: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ThemeSpec {
    id: String,
    name: Option<String>,
    background: Option<String>,
    text: Option<String>,
    muted: Option<String>,
    subtle: Option<String>,
    accent: Option<String>,
    prompt: Option<String>,
    heading: Option<String>,
    code: Option<String>,
    highlight: Option<String>,
    danger: Option<String>,
    selected_text: Option<String>,
    selected_background: Option<String>,
    syntax: Option<SyntaxSpec>,
}

#[allow(dead_code)]
pub fn format_color(c: Color) -> String {
    match c {
        Color::Rgb { r, g, b } => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Reset => "reset".into(),
        Color::Black => "black".into(),
        Color::DarkGrey => "dark-grey".into(),
        Color::Red => "red".into(),
        Color::DarkRed => "dark-red".into(),
        Color::Green => "green".into(),
        Color::DarkGreen => "dark-green".into(),
        Color::Yellow => "yellow".into(),
        Color::DarkYellow => "dark-yellow".into(),
        Color::Blue => "blue".into(),
        Color::DarkBlue => "dark-blue".into(),
        Color::Magenta => "magenta".into(),
        Color::DarkMagenta => "dark-magenta".into(),
        Color::Cyan => "cyan".into(),
        Color::DarkCyan => "dark-cyan".into(),
        Color::White => "white".into(),
        Color::Grey => "grey".into(),
        Color::AnsiValue(n) => format!("ansi({n})"),
    }
}

pub fn parse_color(raw: &str) -> Result<Color, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty color".into());
    }
    let lower = s.to_ascii_lowercase();
    match lower.as_str() {
        "reset" | "default" | "none" | "transparent" => return Ok(Color::Reset),
        "black" => return Ok(Color::Black),
        "white" => return Ok(Color::White),
        "grey" | "gray" => return Ok(Color::Grey),
        "dark-grey" | "dark-gray" | "dark_grey" | "dark_gray" => return Ok(Color::DarkGrey),
        "red" => return Ok(Color::Red),
        "dark-red" | "dark_red" => return Ok(Color::DarkRed),
        "green" => return Ok(Color::Green),
        "dark-green" | "dark_green" => return Ok(Color::DarkGreen),
        "yellow" => return Ok(Color::Yellow),
        "dark-yellow" | "dark_yellow" => return Ok(Color::DarkYellow),
        "blue" => return Ok(Color::Blue),
        "dark-blue" | "dark_blue" => return Ok(Color::DarkBlue),
        "magenta" => return Ok(Color::Magenta),
        "dark-magenta" | "dark_magenta" => return Ok(Color::DarkMagenta),
        "cyan" => return Ok(Color::Cyan),
        "dark-cyan" | "dark_cyan" => return Ok(Color::DarkCyan),
        _ => {}
    }
    let hex = lower
        .strip_prefix('#')
        .or_else(|| lower.strip_prefix("0x"))
        .unwrap_or(&lower);
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let value =
            u32::from_str_radix(hex, 16).map_err(|_| format!("invalid hex color '{raw}'"))?;
        return Ok(rgb(value));
    }
    Err(format!(
        "invalid color '{raw}' (expected '#rrggbb', 'reset', or a named color)"
    ))
}

fn color_opt(field: &str, raw: Option<&str>, fallback: Color) -> Result<Color, String> {
    match raw {
        Some(v) => parse_color(v).map_err(|e| format!("{field}: {e}")),
        None => Ok(fallback),
    }
}

fn theme_from_spec(spec: ThemeSpec) -> Result<Theme, String> {
    let id = spec.id.trim().to_owned();
    if id.is_empty() {
        return Err("theme 'id' must not be empty".into());
    }
    let base = fallback_base_theme();
    let name = spec
        .name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.clone());
    let background = color_opt("background", spec.background.as_deref(), base.background)?;
    let text = color_opt("text", spec.text.as_deref(), base.text)?;
    let muted = color_opt("muted", spec.muted.as_deref(), base.muted)?;
    let subtle = color_opt("subtle", spec.subtle.as_deref(), base.subtle)?;
    let accent = color_opt("accent", spec.accent.as_deref(), base.accent)?;
    let default_prompt = if spec.accent.is_some() {
        accent
    } else {
        base.prompt
    };
    let prompt = color_opt("prompt", spec.prompt.as_deref(), default_prompt)?;
    let heading = color_opt("heading", spec.heading.as_deref(), accent)?;
    let code = color_opt("code", spec.code.as_deref(), base.code)?;
    let highlight = color_opt("highlight", spec.highlight.as_deref(), base.highlight)?;
    let danger = color_opt("danger", spec.danger.as_deref(), base.danger)?;
    let default_selected_text = match background {
        Color::Reset => Color::Black,
        other => other,
    };
    let selected_text = color_opt(
        "selected_text",
        spec.selected_text.as_deref(),
        default_selected_text,
    )?;
    let selected_background = color_opt(
        "selected_background",
        spec.selected_background.as_deref(),
        accent,
    )?;

    let syn = spec.syntax.unwrap_or_default();
    let base_syn = base.syntax;
    let syntax = SyntaxPalette {
        keyword: color_opt("syntax.keyword", syn.keyword.as_deref(), base_syn.keyword)?,
        string: color_opt("syntax.string", syn.string.as_deref(), base_syn.string)?,
        comment: color_opt("syntax.comment", syn.comment.as_deref(), base_syn.comment)?,
        ty: color_opt("syntax.ty", syn.ty.as_deref(), base_syn.ty)?,
        function: color_opt(
            "syntax.function",
            syn.function.as_deref(),
            base_syn.function,
        )?,
        constant: color_opt(
            "syntax.constant",
            syn.constant.as_deref(),
            base_syn.constant,
        )?,
        operator: color_opt(
            "syntax.operator",
            syn.operator.as_deref(),
            base_syn.operator,
        )?,
        property: color_opt(
            "syntax.property",
            syn.property.as_deref(),
            base_syn.property,
        )?,
        macro_call: color_opt(
            "syntax.macro_call",
            syn.macro_call.as_deref(),
            base_syn.macro_call,
        )?,
        diff_added_bg: color_opt(
            "syntax.diff_added_bg",
            syn.diff_added_bg.as_deref(),
            base_syn.diff_added_bg,
        )?,
        diff_removed_bg: color_opt(
            "syntax.diff_removed_bg",
            syn.diff_removed_bg.as_deref(),
            base_syn.diff_removed_bg,
        )?,
        match_fg: color_opt(
            "syntax.match_fg",
            syn.match_fg.as_deref(),
            base_syn.match_fg,
        )?,
        match_bg: color_opt(
            "syntax.match_bg",
            syn.match_bg.as_deref(),
            base_syn.match_bg,
        )?,
    };

    Ok(Theme {
        id,
        name,
        background,
        text,
        muted,
        subtle,
        accent,
        prompt,
        heading,
        code,
        highlight,
        danger,
        selected_text,
        selected_background,
        syntax,
    })
}

#[allow(dead_code)]
fn spec_from_theme(t: &Theme) -> ThemeSpec {
    ThemeSpec {
        id: t.id.clone(),
        name: Some(t.name.clone()),
        background: Some(format_color(t.background)),
        text: Some(format_color(t.text)),
        muted: Some(format_color(t.muted)),
        subtle: Some(format_color(t.subtle)),
        accent: Some(format_color(t.accent)),
        prompt: Some(format_color(t.prompt)),
        heading: Some(format_color(t.heading)),
        code: Some(format_color(t.code)),
        highlight: Some(format_color(t.highlight)),
        danger: Some(format_color(t.danger)),
        selected_text: Some(format_color(t.selected_text)),
        selected_background: Some(format_color(t.selected_background)),
        syntax: Some(SyntaxSpec {
            keyword: Some(format_color(t.syntax.keyword)),
            string: Some(format_color(t.syntax.string)),
            comment: Some(format_color(t.syntax.comment)),
            ty: Some(format_color(t.syntax.ty)),
            function: Some(format_color(t.syntax.function)),
            constant: Some(format_color(t.syntax.constant)),
            operator: Some(format_color(t.syntax.operator)),
            property: Some(format_color(t.syntax.property)),
            macro_call: Some(format_color(t.syntax.macro_call)),
            diff_added_bg: Some(format_color(t.syntax.diff_added_bg)),
            diff_removed_bg: Some(format_color(t.syntax.diff_removed_bg)),
            match_fg: Some(format_color(t.syntax.match_fg)),
            match_bg: Some(format_color(t.syntax.match_bg)),
        }),
    }
}

fn themes_from_value(value: Value) -> Result<Vec<Theme>, String> {
    match value {
        Value::Array(items) => items
            .into_iter()
            .map(|v| {
                let spec: ThemeSpec =
                    serde_json::from_value(v).map_err(|e| format!("invalid theme entry: {e}"))?;
                theme_from_spec(spec)
            })
            .collect(),
        Value::Object(mut map) => {
            if let Some(themes) = map.remove("themes") {
                return themes_from_value(themes);
            }
            let spec: ThemeSpec = serde_json::from_value(Value::Object(map))
                .map_err(|e| format!("invalid theme object: {e}"))?;
            Ok(vec![theme_from_spec(spec)?])
        }
        _ => Err("expected a theme object or array of theme objects".into()),
    }
}

pub fn load_themes_from_file(path: &Path) -> Result<Vec<Theme>, String> {
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
    parse_themes_json(&raw)
}

pub fn parse_themes_json(raw: &str) -> Result<Vec<Theme>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    themes_from_value(value)
}

#[allow(dead_code)]
pub fn export_themes_json(themes: &[Theme]) -> Result<String, String> {
    let specs: Vec<ThemeSpec> = themes.iter().map(spec_from_theme).collect();
    let mut body = serde_json::to_string_pretty(&specs).map_err(|e| e.to_string())?;
    body.push('\n');
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curated_themes_have_unique_ids_and_volvox_monokai_pro_palettes() {
        let themes = builtin_themes();
        let ids: Vec<&str> = themes.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            ["terminal", "volvox", "monokai", "nord", "catppuccin-latte"]
        );
        let terminal = find("terminal").unwrap();
        assert_eq!(terminal.prompt, rgb(0x8ab4f8));

        let volvox = find("volvox").unwrap();
        assert_eq!(volvox.name, "Volvox");
        assert_eq!(volvox.background, rgb(0x232825));
        assert_eq!(volvox.accent, rgb(0x58d9a8));
        assert_eq!(volvox.prompt, rgb(0x8ce3c3));
        assert_eq!(volvox.code, rgb(0x72d6e1));

        let monokai = find("monokai").unwrap();
        assert_eq!(monokai.name, "Monokai Pro");
        assert_eq!(monokai.background, rgb(0x2d2a2e));
        assert_eq!(monokai.text, rgb(0xfcfcfa));
        assert_eq!(monokai.prompt, rgb(0xab9df2));
        assert_eq!(monokai.highlight, rgb(0xa9dc76));
        assert_eq!(monokai.danger, rgb(0xff6188));

        let nord = find("nord").unwrap();
        assert_eq!(nord.prompt, rgb(0x81a1c1));

        let latte = find("catppuccin-latte").unwrap();
        assert_eq!(latte.prompt, rgb(0x1e66f5));
    }

    #[test]
    fn roundtrip_json_preserves_embedded_themes() {
        let builtins = builtin_themes();
        let encoded = export_themes_json(&builtins).unwrap();
        let decoded = parse_themes_json(&encoded).unwrap();
        assert_eq!(decoded, builtins);
    }

    #[test]
    fn catalog_merges_and_overrides_builtin_themes_from_runtime_json() {
        let dir = tempfile::tempdir().unwrap();
        let json = r##"[
  {"id": "monokai", "name": "Monokai Custom", "background": "#101010", "accent": "#00ff00"},
  {"id": "pond", "name": "Volvox Pond", "background": "#111a16", "accent": "#3bb873"},
  {"id": "minimal", "name": "Minimal Custom", "background": "#181818"}
]"##;
        fs::write(dir.path().join("themes.json"), json).unwrap();

        let catalog = load_catalog(Some(dir.path()));
        assert!(catalog.warnings.is_empty(), "{:?}", catalog.warnings);
        assert_eq!(catalog.loaded_files.len(), 1);
        let monokai = catalog.find("monokai").unwrap();
        assert_eq!(monokai.name, "Monokai Custom");
        assert_eq!(monokai.background, rgb(0x101010));
        assert_eq!(monokai.prompt, rgb(0x00ff00));
        let pond = catalog.find("pond").unwrap();
        assert_eq!(pond.accent, rgb(0x3bb873));
        assert_eq!(pond.prompt, rgb(0x3bb873));
        let minimal = catalog.find("minimal").unwrap();
        assert_eq!(minimal.prompt, rgb(0x8ab4f8));
        assert!(catalog.find("nord").is_some());
    }
}
