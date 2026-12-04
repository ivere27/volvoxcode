# Terminal Themes

Use `/theme` to pick a palette: Up/Down selects, Enter saves, Esc cancels. `/theme ID` selects directly, and `/theme reload` reloads runtime overrides without restarting. The choice persists across launches; RGB-capable terminals give the best results.

| ID | Palette |
|---|---|
| `terminal` | Terminal defaults |
| `volvox` | Near-neutral charcoal with a faint pond tint, Volvox emerald accent, and an OKLCH lightness-balanced syntax palette tuned for long sessions |
| `monokai` | [Monokai Pro](https://monokai.pro/) |
| `nord` | [Nord colors](https://www.nordtheme.com/docs/colors-and-palettes/) |
| `catppuccin-latte` | [Catppuccin Latte](https://github.com/catppuccin/palette/blob/main/palette.json), light |

## Runtime Overrides

Built-in themes are embedded from [themes.json](../src/tui/themes.json). To customize or add palettes at runtime without rebuilding, place a JSON file at `<VOLVOXCODE_HOME>/themes.json` (or set `VOLVOXCODE_THEMES=/path/to/themes.json`). Matching `id` entries override built-ins; new `id` entries are appended.

Loader implementation: [theme.rs](../src/tui/theme.rs).
