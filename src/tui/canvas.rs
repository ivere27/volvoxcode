//! Zero-dependency cell buffer, clipped `Canvas` view, shared `GraphemePool`,
//! and unidirectional `curr -> prev` diff flusher.
//!
//! Design invariants:
//! - `Cell` is `Copy`, 20 bytes, with zero heap allocation for ASCII/CJK/combining
//!   graphemes up to 8 UTF-8 bytes (`InlineGrapheme`). Rare >8B graphemes (such as
//!   ZWJ emoji sequences) are interned in a single shared `GraphemePool` so `Cell`
//!   equality across `prev` and `curr` grids is exact.
//! - `Canvas` strips all untrusted control/ANSI escape sequences before writing to
//!   cells, enforces `clip` bounds automatically, and guarantees no orphaned wide
//!   character continuation cells can ever exist in `Grid`.
//! - `flush_diff_dirty` never swaps `prev` and `curr`; it performs a unidirectional
//!   diff & copy (`curr -> prev`), protects bottom-right `(width - 1, height - 1)`
//!   against Windows ConPTY autowrap while synchronizing its background color via
//!   `Clear(UntilNewLine)`, and invalidates the virtual cursor after writing to the
//!   rightmost column.

use super::{
    layout::Rect,
    markdown::{self, DiffBg, Face, Span},
    theme::Theme,
};
use crossterm::style::Color;
use std::collections::HashMap;
use unicode_width::UnicodeWidthChar;

/// Maximum UTF-8 byte length allowed for a single cell grapheme (prevents
/// pathological combining-mark floods from exhausting `GraphemePool`).
const MAX_GRAPHEME_BYTES: usize = 64;

/// Number of live interned graphemes before triggering mark-and-sweep GC.
const GRAPHEME_POOL_GC_THRESHOLD: usize = 1024;

/// 4-byte lossless encoding of `crossterm::style::Color`:
/// - `0x00_000000`: `Color::Reset`
/// - `0x01_0000NN`: Named ANSI 16-color (`0..=15`)
/// - `0x02_0000NN`: `Color::AnsiValue(n)`
/// - `0x03_RRGGBB`: `Color::Rgb { r, g, b }`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) struct PackedColor(pub u32);

impl PackedColor {
    pub const RESET: Self = Self(0);

    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self(0x0300_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    #[inline]
    pub const fn ansi_value(n: u8) -> Self {
        Self(0x0200_0000 | (n as u32))
    }

    #[inline]
    pub const fn from_color(color: Color) -> Self {
        match color {
            Color::Reset => Self::RESET,
            Color::Black => Self(0x0100_0000),
            Color::DarkGrey => Self(0x0100_0001),
            Color::Red => Self(0x0100_0002),
            Color::DarkRed => Self(0x0100_0003),
            Color::Green => Self(0x0100_0004),
            Color::DarkGreen => Self(0x0100_0005),
            Color::Yellow => Self(0x0100_0006),
            Color::DarkYellow => Self(0x0100_0007),
            Color::Blue => Self(0x0100_0008),
            Color::DarkBlue => Self(0x0100_0009),
            Color::Magenta => Self(0x0100_000A),
            Color::DarkMagenta => Self(0x0100_000B),
            Color::Cyan => Self(0x0100_000C),
            Color::DarkCyan => Self(0x0100_000D),
            Color::White => Self(0x0100_000E),
            Color::Grey => Self(0x0100_000F),
            Color::AnsiValue(n) => Self::ansi_value(n),
            Color::Rgb { r, g, b } => Self::rgb(r, g, b),
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn to_color(self) -> Color {
        match self.0 >> 24 {
            0x01 => match self.0 & 0xFF {
                0 => Color::Black,
                1 => Color::DarkGrey,
                2 => Color::Red,
                3 => Color::DarkRed,
                4 => Color::Green,
                5 => Color::DarkGreen,
                6 => Color::Yellow,
                7 => Color::DarkYellow,
                8 => Color::Blue,
                9 => Color::DarkBlue,
                10 => Color::Magenta,
                11 => Color::DarkMagenta,
                12 => Color::Cyan,
                13 => Color::DarkCyan,
                14 => Color::White,
                15 => Color::Grey,
                _ => Color::Reset,
            },
            0x02 => Color::AnsiValue((self.0 & 0xFF) as u8),
            0x03 => Color::Rgb {
                r: ((self.0 >> 16) & 0xFF) as u8,
                g: ((self.0 >> 8) & 0xFF) as u8,
                b: (self.0 & 0xFF) as u8,
            },
            _ => Color::Reset,
        }
    }

    /// Write ANSI SGR foreground sequence directly into `out` with zero allocations.
    #[inline]
    pub fn write_fg(self, out: &mut Vec<u8>) {
        match self.0 >> 24 {
            0x00 => out.extend_from_slice(b"\x1b[39m"),
            0x01 => {
                let code: &[u8] = match self.0 & 0xFF {
                    0 => b"\x1b[38;5;0m",
                    1 => b"\x1b[38;5;8m",
                    2 => b"\x1b[38;5;9m",
                    3 => b"\x1b[38;5;1m",
                    4 => b"\x1b[38;5;10m",
                    5 => b"\x1b[38;5;2m",
                    6 => b"\x1b[38;5;11m",
                    7 => b"\x1b[38;5;3m",
                    8 => b"\x1b[38;5;12m",
                    9 => b"\x1b[38;5;4m",
                    10 => b"\x1b[38;5;13m",
                    11 => b"\x1b[38;5;5m",
                    12 => b"\x1b[38;5;14m",
                    13 => b"\x1b[38;5;6m",
                    14 => b"\x1b[38;5;15m",
                    15 => b"\x1b[38;5;7m",
                    _ => b"\x1b[39m",
                };
                out.extend_from_slice(code);
            }
            0x02 => {
                out.extend_from_slice(b"\x1b[38;5;");
                push_u8_ascii(out, (self.0 & 0xFF) as u8);
                out.push(b'm');
            }
            0x03 => {
                out.extend_from_slice(b"\x1b[38;2;");
                push_u8_ascii(out, ((self.0 >> 16) & 0xFF) as u8);
                out.push(b';');
                push_u8_ascii(out, ((self.0 >> 8) & 0xFF) as u8);
                out.push(b';');
                push_u8_ascii(out, (self.0 & 0xFF) as u8);
                out.push(b'm');
            }
            _ => out.extend_from_slice(b"\x1b[39m"),
        }
    }

    /// Write ANSI SGR background sequence directly into `out` with zero allocations.
    #[inline]
    pub fn write_bg(self, out: &mut Vec<u8>) {
        match self.0 >> 24 {
            0x00 => out.extend_from_slice(b"\x1b[49m"),
            0x01 => {
                let code: &[u8] = match self.0 & 0xFF {
                    0 => b"\x1b[48;5;0m",
                    1 => b"\x1b[48;5;8m",
                    2 => b"\x1b[48;5;9m",
                    3 => b"\x1b[48;5;1m",
                    4 => b"\x1b[48;5;10m",
                    5 => b"\x1b[48;5;2m",
                    6 => b"\x1b[48;5;11m",
                    7 => b"\x1b[48;5;3m",
                    8 => b"\x1b[48;5;12m",
                    9 => b"\x1b[48;5;4m",
                    10 => b"\x1b[48;5;13m",
                    11 => b"\x1b[48;5;5m",
                    12 => b"\x1b[48;5;14m",
                    13 => b"\x1b[48;5;6m",
                    14 => b"\x1b[48;5;15m",
                    15 => b"\x1b[48;5;7m",
                    _ => b"\x1b[49m",
                };
                out.extend_from_slice(code);
            }
            0x02 => {
                out.extend_from_slice(b"\x1b[48;5;");
                push_u8_ascii(out, (self.0 & 0xFF) as u8);
                out.push(b'm');
            }
            0x03 => {
                out.extend_from_slice(b"\x1b[48;2;");
                push_u8_ascii(out, ((self.0 >> 16) & 0xFF) as u8);
                out.push(b';');
                push_u8_ascii(out, ((self.0 >> 8) & 0xFF) as u8);
                out.push(b';');
                push_u8_ascii(out, (self.0 & 0xFF) as u8);
                out.push(b'm');
            }
            _ => out.extend_from_slice(b"\x1b[49m"),
        }
    }
}

impl From<Color> for PackedColor {
    #[inline]
    fn from(color: Color) -> Self {
        Self::from_color(color)
    }
}

/// Zero-dependency 1-byte terminal style bitmask.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) struct StyleBits(pub u8);

impl StyleBits {
    pub const NONE: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const ITALIC: Self = Self(1 << 1);
    pub const STRIKE: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);
    pub const DIM: Self = Self(1 << 4);

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[allow(dead_code)]
    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    #[inline]
    pub const fn from_face(face: Face) -> Self {
        let mut bits = 0u8;
        if face.bold {
            bits |= Self::BOLD.0;
        }
        if face.italic {
            bits |= Self::ITALIC.0;
        }
        if face.strike {
            bits |= Self::STRIKE.0;
        }
        Self(bits)
    }
}

impl std::ops::BitOr for StyleBits {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for StyleBits {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// 9-byte compact grapheme storage:
/// - `len_or_tag` in `0..=8`: inline UTF-8 bytes in `buf[..len]` (tail always zeroed).
/// - `len_or_tag == 0xFF`: `buf[0..4]` stores little-endian `u32` intern ID in
///   the shared `GraphemePool` (`buf[4..8]` always zeroed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct InlineGrapheme {
    buf: [u8; 8],
    len_or_tag: u8,
}

impl InlineGrapheme {
    const POOLED_TAG: u8 = 0xFF;

    pub const EMPTY: Self = Self {
        buf: [0; 8],
        len_or_tag: 0,
    };

    pub const SPACE: Self = Self {
        buf: [b' ', 0, 0, 0, 0, 0, 0, 0],
        len_or_tag: 1,
    };

    #[inline]
    pub fn from_char(ch: char) -> Self {
        let mut buf = [0u8; 8];
        let len = ch.encode_utf8(&mut buf[..4]).len() as u8;
        Self {
            buf,
            len_or_tag: len,
        }
    }

    #[inline]
    pub fn from_str(s: &str, pool: &mut GraphemePool) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= 8 {
            let mut buf = [0u8; 8];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self {
                buf,
                len_or_tag: bytes.len() as u8,
            }
        } else {
            let id = pool.intern(s);
            Self::pooled(id)
        }
    }

    #[inline]
    pub const fn pooled(id: u32) -> Self {
        let id_bytes = id.to_le_bytes();
        Self {
            buf: [
                id_bytes[0],
                id_bytes[1],
                id_bytes[2],
                id_bytes[3],
                0,
                0,
                0,
                0,
            ],
            len_or_tag: Self::POOLED_TAG,
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn is_pooled(self) -> bool {
        self.len_or_tag == Self::POOLED_TAG
    }

    #[inline]
    pub const fn pool_id(self) -> Option<u32> {
        if self.len_or_tag == Self::POOLED_TAG {
            Some(u32::from_le_bytes([
                self.buf[0],
                self.buf[1],
                self.buf[2],
                self.buf[3],
            ]))
        } else {
            None
        }
    }

    #[inline]
    pub const fn is_space(self) -> bool {
        self.len_or_tag == 1 && self.buf[0] == b' '
    }

    #[inline]
    pub fn as_str<'a>(&'a self, pool: &'a GraphemePool) -> &'a str {
        if self.len_or_tag == Self::POOLED_TAG {
            let id = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            pool.get(id)
        } else {
            let len = (self.len_or_tag as usize).min(8);
            std::str::from_utf8(&self.buf[..len]).unwrap_or(" ")
        }
    }
}

/// Shared interning pool for rare `> 8`-byte graphemes (such as ZWJ emoji).
///
/// Both `prev` and `curr` grids share one `GraphemePool` inside `FrameRenderer`,
/// guaranteeing that equal strings receive identical `u32` IDs and `Cell`'s
/// derived `PartialEq` is 100% exact.
#[derive(Clone, Debug, Default)]
pub(in crate::tui) struct GraphemePool {
    entries: Vec<Option<String>>,
    by_str: HashMap<String, u32>,
    free_list: Vec<u32>,
    live_count: usize,
}

impl GraphemePool {
    pub fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.by_str.get(s) {
            return id;
        }
        let owned = s.to_owned();
        let id = if let Some(slot) = self.free_list.pop() {
            self.entries[slot as usize] = Some(owned.clone());
            slot
        } else {
            let id = self.entries.len() as u32;
            self.entries.push(Some(owned.clone()));
            id
        };
        self.by_str.insert(owned, id);
        self.live_count += 1;
        id
    }

    #[inline]
    pub fn get(&self, id: u32) -> &str {
        self.entries
            .get(id as usize)
            .and_then(|slot| slot.as_deref())
            .unwrap_or(" ")
    }

    #[inline]
    #[allow(dead_code)]
    pub fn live_count(&self) -> usize {
        self.live_count
    }

    #[inline]
    pub fn should_gc(&self) -> bool {
        self.live_count >= GRAPHEME_POOL_GC_THRESHOLD
    }

    /// Reclaim every interned grapheme not referenced by any cell in `grids`.
    pub fn gc(&mut self, grids: &[&Grid]) {
        if self.live_count == 0 {
            return;
        }
        let mut live = vec![false; self.entries.len()];
        for grid in grids {
            for cell in &grid.cells {
                if let Some(id) = cell.grapheme.pool_id() {
                    if let Some(slot) = live.get_mut(id as usize) {
                        *slot = true;
                    }
                }
            }
        }
        self.free_list.clear();
        self.live_count = 0;
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            if !live[idx] {
                if let Some(old) = entry.take() {
                    self.by_str.remove(&old);
                }
            } else if entry.is_some() {
                self.live_count += 1;
            }
        }
        while self.entries.last().is_some_and(Option::is_none) {
            self.entries.pop();
        }
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.is_none() {
                self.free_list.push(idx as u32);
            }
        }
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.entries.clear();
        self.by_str.clear();
        self.free_list.clear();
        self.live_count = 0;
    }
}

/// Single terminal cell (20 bytes, `Copy`, zero heap allocation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct Cell {
    pub grapheme: InlineGrapheme,
    /// `0` = wide-char continuation cell, `1` = narrow cell, `2` = wide lead cell,
    /// `0xFF` = uninitialized sentinel (only used in `prev` on `FULL_CLEAR`).
    pub width: u8,
    pub fg: PackedColor,
    pub bg: PackedColor,
    pub attrs: StyleBits,
}

impl Cell {
    pub const UNINIT: Self = Self {
        grapheme: InlineGrapheme::EMPTY,
        width: 0xFF,
        fg: PackedColor::RESET,
        bg: PackedColor::RESET,
        attrs: StyleBits::NONE,
    };

    #[inline]
    pub const fn blank(fg: PackedColor, bg: PackedColor) -> Self {
        Self {
            grapheme: InlineGrapheme::SPACE,
            width: 1,
            fg,
            bg,
            attrs: StyleBits::NONE,
        }
    }

    #[inline]
    pub const fn continuation(fg: PackedColor, bg: PackedColor, attrs: StyleBits) -> Self {
        Self {
            grapheme: InlineGrapheme::EMPTY,
            width: 0,
            fg,
            bg,
            attrs,
        }
    }

    #[inline]
    pub const fn is_uninit(self) -> bool {
        self.width == 0xFF
    }

    #[inline]
    pub const fn is_plain_space_with_bg(self, bg: PackedColor) -> bool {
        self.width == 1 && self.grapheme.is_space() && self.bg.0 == bg.0 && self.attrs.is_empty()
    }
}

impl Default for Cell {
    #[inline]
    fn default() -> Self {
        Self::blank(PackedColor::RESET, PackedColor::RESET)
    }
}

/// Flat row-major terminal cell buffer (`len == width * height`).
#[derive(Clone, Debug, Default)]
pub(in crate::tui) struct Grid {
    pub width: u16,
    pub height: u16,
    pub cells: Vec<Cell>,
}

impl Grid {
    #[allow(dead_code)]
    pub fn new(width: u16, height: u16) -> Self {
        let len = usize::from(width) * usize::from(height);
        Self {
            width,
            height,
            cells: vec![Cell::default(); len],
        }
    }

    pub fn resize(&mut self, width: u16, height: u16, fill: Cell) {
        self.width = width;
        self.height = height;
        let len = usize::from(width) * usize::from(height);
        self.cells.clear();
        self.cells.resize(len, fill);
    }

    pub fn fill(&mut self, fill: Cell) {
        self.cells.fill(fill);
    }

    #[inline]
    fn index(&self, x: u16, y: u16) -> Option<usize> {
        if x < self.width && y < self.height {
            Some(usize::from(y) * usize::from(self.width) + usize::from(x))
        } else {
            None
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub fn get(&self, x: u16, y: u16) -> Option<&Cell> {
        self.index(x, y).map(|i| &self.cells[i])
    }

    #[inline]
    fn get_mut(&mut self, x: u16, y: u16) -> Option<&mut Cell> {
        self.index(x, y).map(|i| &mut self.cells[i])
    }

    /// Repair any wide character split when `(x, y)` is about to be overwritten.
    fn repair_wide_overlap(&mut self, x: u16, y: u16) {
        let Some(idx) = self.index(x, y) else {
            return;
        };
        let existing_width = self.cells[idx].width;
        if existing_width == 0 && x > 0 {
            let left = idx - 1;
            let bg = self.cells[left].bg;
            let fg = self.cells[left].fg;
            self.cells[left] = Cell::blank(fg, bg);
        } else if existing_width == 2 && x + 1 < self.width {
            let right = idx + 1;
            let bg = self.cells[right].bg;
            let fg = self.cells[right].fg;
            self.cells[right] = Cell::blank(fg, bg);
        }
    }

    pub fn canvas<'a>(&'a mut self, pool: &'a mut GraphemePool) -> Canvas<'a> {
        let clip = Rect::new(0, 0, self.width, self.height);
        Canvas {
            grid: self,
            pool,
            clip,
        }
    }

    /// Plain-text extraction of row `y` (useful for tests and diagnostics).
    #[allow(dead_code)]
    pub fn row_text(&self, y: u16, pool: &GraphemePool) -> String {
        if y >= self.height {
            return String::new();
        }
        let start = usize::from(y) * usize::from(self.width);
        let row = &self.cells[start..start + usize::from(self.width)];
        let mut out = String::with_capacity(usize::from(self.width));
        for cell in row {
            if cell.width == 0 || cell.is_uninit() {
                continue;
            }
            out.push_str(cell.grapheme.as_str(pool));
        }
        out
    }

    /// Plain-text extraction of columns `[x, x + w)` on row `y` (trailing spaces trimmed).
    pub fn rect_row_text(&self, y: u16, x: u16, w: u16, pool: &GraphemePool) -> String {
        if y >= self.height || x >= self.width || w == 0 {
            return String::new();
        }
        let x0 = usize::from(x);
        let x1 = x0
            .saturating_add(usize::from(w))
            .min(usize::from(self.width));
        let row_start = usize::from(y) * usize::from(self.width);
        let slice = &self.cells[row_start + x0..row_start + x1];
        let mut out = String::with_capacity(x1 - x0);
        for cell in slice {
            if cell.width == 0 {
                continue;
            }
            if cell.is_uninit() {
                out.push(' ');
            } else {
                out.push_str(cell.grapheme.as_str(pool));
            }
        }
        out.trim_end().to_owned()
    }
}

/// Clipped mutable drawing view into a `Grid` + shared `GraphemePool`.
pub(in crate::tui) struct Canvas<'a> {
    grid: &'a mut Grid,
    pool: &'a mut GraphemePool,
    clip: Rect,
}

impl<'a> Canvas<'a> {
    #[allow(dead_code)]
    #[inline]
    pub const fn clip(&self) -> Rect {
        self.clip
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn width(&self) -> u16 {
        self.clip.w
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn height(&self) -> u16 {
        self.clip.h
    }

    /// Create a sub-canvas using coordinates relative to `self.clip`.
    pub fn sub(&mut self, local: Rect) -> Canvas<'_> {
        let abs = Rect::new(
            self.clip.x.saturating_add(local.x),
            self.clip.y.saturating_add(local.y),
            local.w,
            local.h,
        );
        self.sub_abs(abs)
    }

    /// Create a sub-canvas using absolute screen coordinates intersected with `self.clip`.
    pub fn sub_abs(&mut self, abs: Rect) -> Canvas<'_> {
        Canvas {
            grid: self.grid,
            pool: self.pool,
            clip: self.clip.intersect(abs),
        }
    }

    /// Clear the entire clipped region with spaces styled in `(fg, bg)`.
    pub fn clear(&mut self, fg: PackedColor, bg: PackedColor) {
        let full = Rect::new(0, 0, self.clip.w, self.clip.h);
        self.fill_rect(full, ' ', fg, bg, StyleBits::NONE);
    }

    /// Fill a local rectangle with a single narrow character (repairs wide
    /// character halves cleanly at both left and right edges).
    pub fn fill_rect(
        &mut self,
        local: Rect,
        ch: char,
        fg: PackedColor,
        bg: PackedColor,
        attrs: StyleBits,
    ) {
        if ch.is_control() {
            return;
        }
        let abs = Rect::new(
            self.clip.x.saturating_add(local.x),
            self.clip.y.saturating_add(local.y),
            local.w,
            local.h,
        );
        let target = self.clip.intersect(abs);
        if target.is_empty() {
            return;
        }
        let cw = ch.width().unwrap_or(1);
        let fill_cell = if cw == 1 {
            Cell {
                grapheme: InlineGrapheme::from_char(ch),
                width: 1,
                fg,
                bg,
                attrs,
            }
        } else {
            Cell {
                grapheme: InlineGrapheme::SPACE,
                width: 1,
                fg,
                bg,
                attrs,
            }
        };
        let x0 = target.x;
        let x1 = target.right();
        let w = usize::from(self.grid.width);
        for y in target.y..target.bottom() {
            self.grid.repair_wide_overlap(x0, y);
            self.grid.repair_wide_overlap(x1 - 1, y);
            let row_start = usize::from(y) * w;
            self.grid.cells[row_start + usize::from(x0)..row_start + usize::from(x1)]
                .fill(fill_cell);
        }
    }

    /// Write a single printable character at local `(x, y)`.
    /// Returns display columns consumed (`0`, `1`, or `2`).
    #[allow(dead_code)]
    pub fn set_cell(
        &mut self,
        x: u16,
        y: u16,
        ch: char,
        fg: PackedColor,
        bg: PackedColor,
        attrs: StyleBits,
    ) -> u16 {
        if ch.is_control() || x >= self.clip.w || y >= self.clip.h {
            return 0;
        }
        let cw = ch.width().unwrap_or(0) as u8;
        if cw == 0 {
            return 0;
        }
        let ax = self.clip.x + x;
        let ay = self.clip.y + y;
        if cw == 2 {
            if x + 1 >= self.clip.w {
                // Never write a truncated 2-cell glyph at the right clip edge.
                self.grid.repair_wide_overlap(ax, ay);
                if let Some(cell) = self.grid.get_mut(ax, ay) {
                    *cell = Cell {
                        grapheme: InlineGrapheme::SPACE,
                        width: 1,
                        fg,
                        bg,
                        attrs,
                    };
                }
                return 0;
            }
            self.grid.repair_wide_overlap(ax, ay);
            self.grid.repair_wide_overlap(ax + 1, ay);
            if let Some(lead) = self.grid.get_mut(ax, ay) {
                *lead = Cell {
                    grapheme: InlineGrapheme::from_char(ch),
                    width: 2,
                    fg,
                    bg,
                    attrs,
                };
            }
            if let Some(cont) = self.grid.get_mut(ax + 1, ay) {
                *cont = Cell::continuation(fg, bg, attrs);
            }
            2
        } else {
            self.grid.repair_wide_overlap(ax, ay);
            if let Some(cell) = self.grid.get_mut(ax, ay) {
                *cell = Cell {
                    grapheme: InlineGrapheme::from_char(ch),
                    width: 1,
                    fg,
                    bg,
                    attrs,
                };
            }
            1
        }
    }

    /// Write a pre-sanitized grapheme cluster of explicit display `width` (1 or 2).
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn set_grapheme(
        &mut self,
        x: u16,
        y: u16,
        grapheme: &str,
        width: u8,
        fg: PackedColor,
        bg: PackedColor,
        attrs: StyleBits,
    ) -> u16 {
        if width == 0 || width > 2 || x >= self.clip.w || y >= self.clip.h {
            return 0;
        }
        let cleaned = sanitize_grapheme(grapheme);
        if cleaned.is_empty() {
            return 0;
        }
        let ax = self.clip.x + x;
        let ay = self.clip.y + y;
        if width == 2 {
            if x + 1 >= self.clip.w {
                self.grid.repair_wide_overlap(ax, ay);
                if let Some(cell) = self.grid.get_mut(ax, ay) {
                    *cell = Cell {
                        grapheme: InlineGrapheme::SPACE,
                        width: 1,
                        fg,
                        bg,
                        attrs,
                    };
                }
                return 0;
            }
            self.grid.repair_wide_overlap(ax, ay);
            self.grid.repair_wide_overlap(ax + 1, ay);
            let inline = InlineGrapheme::from_str(&cleaned, self.pool);
            if let Some(lead) = self.grid.get_mut(ax, ay) {
                *lead = Cell {
                    grapheme: inline,
                    width: 2,
                    fg,
                    bg,
                    attrs,
                };
            }
            if let Some(cont) = self.grid.get_mut(ax + 1, ay) {
                *cont = Cell::continuation(fg, bg, attrs);
            }
            2
        } else {
            self.grid.repair_wide_overlap(ax, ay);
            let inline = InlineGrapheme::from_str(&cleaned, self.pool);
            if let Some(cell) = self.grid.get_mut(ax, ay) {
                *cell = Cell {
                    grapheme: inline,
                    width: 1,
                    fg,
                    bg,
                    attrs,
                };
            }
            1
        }
    }

    /// Draw a single-row string at local `(x, y)`, stripping all ANSI escape
    /// sequences and control characters, combining zero-width marks / ZWJ emoji
    /// onto their base cell, and clipping safely at `self.clip.w`.
    ///
    /// Returns the number of display columns advanced.
    pub fn draw_str(
        &mut self,
        x: u16,
        y: u16,
        text: &str,
        fg: PackedColor,
        bg: PackedColor,
        attrs: StyleBits,
    ) -> u16 {
        if x >= self.clip.w || y >= self.clip.h || text.is_empty() {
            return 0;
        }
        let clean = if is_clean_single_line(text) {
            std::borrow::Cow::Borrowed(text)
        } else {
            markdown::clean_cow(text)
        };
        let ay = self.clip.y + y;
        let mut cur_x = x;
        let mut chars = clean.chars().peekable();

        while let Some(raw_ch) = chars.next() {
            let ch = if raw_ch == '\t' { ' ' } else { raw_ch };
            if ch.is_control() {
                continue;
            }
            let cw = ch.width().unwrap_or(0);
            if cw == 0 {
                // Skip orphan leading combining/zero-width character.
                continue;
            }
            if cur_x >= self.clip.w {
                break;
            }

            // Collect this base char plus any immediately following zero-width
            // combining marks or valid emoji ZWJ sequences on the stack so
            // `GraphemePool` only ever interns the final complete cluster once.
            let mut cluster = [0u8; MAX_GRAPHEME_BYTES];
            let mut cluster_len = ch.encode_utf8(&mut cluster[..4]).len();
            let base_is_emoji = is_emoji_zwj_participant(ch);
            let mut emoji_wide_modifier = false;
            while let Some(&next_raw) = chars.peek() {
                if next_raw == '\t' || next_raw.is_control() {
                    break;
                }
                if next_raw == '\u{200D}' {
                    // Only join across ZWJ when both the base cluster and the
                    // following codepoint are emoji/pictogram participants.
                    // Non-emoji ZWJ (e.g. `a\u{200D}b`) is stripped so cell
                    // widths never desync from terminal cursor movement.
                    let mut look = chars.clone();
                    look.next();
                    if base_is_emoji && look.peek().is_some_and(|&c| is_emoji_zwj_participant(c)) {
                        chars.next();
                        let joined = chars.next().unwrap();
                        let zwj_len = '\u{200D}'.len_utf8();
                        let joined_len = joined.len_utf8();
                        if cluster_len + zwj_len + joined_len <= MAX_GRAPHEME_BYTES {
                            '\u{200D}'
                                .encode_utf8(&mut cluster[cluster_len..cluster_len + zwj_len]);
                            cluster_len += zwj_len;
                            joined.encode_utf8(&mut cluster[cluster_len..cluster_len + joined_len]);
                            cluster_len += joined_len;
                        }
                        emoji_wide_modifier = true;
                        continue;
                    }
                    chars.next();
                    break;
                }
                let next_w = next_raw.width().unwrap_or(0);
                if next_w == 0 {
                    chars.next();
                    if base_is_emoji && next_raw == '\u{FE0F}' {
                        emoji_wide_modifier = true;
                    }
                    let needed = next_raw.len_utf8();
                    if cluster_len + needed <= MAX_GRAPHEME_BYTES {
                        next_raw.encode_utf8(&mut cluster[cluster_len..cluster_len + needed]);
                        cluster_len += needed;
                    }
                } else {
                    break;
                }
            }
            let cw = if base_is_emoji && emoji_wide_modifier {
                2
            } else {
                cw
            };

            let ax = self.clip.x + cur_x;
            if cw == 2 {
                if cur_x + 1 >= self.clip.w {
                    self.grid.repair_wide_overlap(ax, ay);
                    if let Some(cell) = self.grid.get_mut(ax, ay) {
                        *cell = Cell {
                            grapheme: InlineGrapheme::SPACE,
                            width: 1,
                            fg,
                            bg,
                            attrs,
                        };
                    }
                    cur_x += 1;
                    break;
                }
                self.grid.repair_wide_overlap(ax, ay);
                self.grid.repair_wide_overlap(ax + 1, ay);
                let grapheme = std::str::from_utf8(&cluster[..cluster_len])
                    .map(|s| InlineGrapheme::from_str(s, self.pool))
                    .unwrap_or(InlineGrapheme::SPACE);
                if let Some(lead) = self.grid.get_mut(ax, ay) {
                    *lead = Cell {
                        grapheme,
                        width: 2,
                        fg,
                        bg,
                        attrs,
                    };
                }
                if let Some(cont) = self.grid.get_mut(ax + 1, ay) {
                    *cont = Cell::continuation(fg, bg, attrs);
                }
                cur_x += 2;
            } else {
                self.grid.repair_wide_overlap(ax, ay);
                let grapheme = std::str::from_utf8(&cluster[..cluster_len])
                    .map(|s| InlineGrapheme::from_str(s, self.pool))
                    .unwrap_or(InlineGrapheme::SPACE);
                if let Some(cell) = self.grid.get_mut(ax, ay) {
                    *cell = Cell {
                        grapheme,
                        width: 1,
                        fg,
                        bg,
                        attrs,
                    };
                }
                cur_x += 1;
            }
        }
        cur_x - x
    }

    /// Render a slice of `markdown::Span`s at local `(x, y)` using semantic
    /// `Face` colors (supports both normal and `selected = true` palettes).
    ///
    /// Returns the number of display columns written.
    pub fn draw_line(
        &mut self,
        x: u16,
        y: u16,
        spans: &[Span],
        theme: &Theme,
        selected: bool,
    ) -> u16 {
        if x >= self.clip.w || y >= self.clip.h {
            return 0;
        }
        let mut cur_x = x;
        for span in spans {
            if cur_x >= self.clip.w {
                break;
            }
            let (fg, bg) = markdown::span_colors(span.face, theme, selected);
            let attrs = StyleBits::from_face(span.face);
            let written = self.draw_str(cur_x, y, &span.text, fg.into(), bg.into(), attrs);
            cur_x = cur_x.saturating_add(written);
        }
        cur_x - x
    }

    /// Render a slice of `markdown::Span`s at local `(x, y)` and right-pad up to
    /// `pad_to` columns (preserving trailing `DiffBg::Added`/`Removed` shading).
    pub fn draw_line_padded(
        &mut self,
        x: u16,
        y: u16,
        spans: &[Span],
        theme: &Theme,
        selected: bool,
        pad_to: u16,
    ) -> u16 {
        if x >= self.clip.w || y >= self.clip.h {
            return 0;
        }
        let written = self.draw_line(x, y, spans, theme, selected);
        let end_x = x.saturating_add(written);
        let target_x = pad_to.min(self.clip.w);
        if end_x < target_x {
            let pad_bg = if selected {
                theme.background
            } else {
                spans
                    .last()
                    .map(|s| s.face.diff_bg)
                    .filter(|bg| *bg != DiffBg::None)
                    .map_or(theme.background, |bg| markdown::diff_bg_color(bg, theme))
            };
            self.fill_rect(
                Rect::new(end_x, y, target_x - end_x, 1),
                ' ',
                theme.text.into(),
                pad_bg.into(),
                StyleBits::NONE,
            );
        }
        written
    }

    pub fn draw_hline(
        &mut self,
        x: u16,
        y: u16,
        len: u16,
        ch: char,
        fg: PackedColor,
        bg: PackedColor,
    ) {
        self.fill_rect(Rect::new(x, y, len, 1), ch, fg, bg, StyleBits::NONE);
    }

    pub fn draw_vline(
        &mut self,
        x: u16,
        y: u16,
        len: u16,
        ch: char,
        fg: PackedColor,
        bg: PackedColor,
    ) {
        self.fill_rect(Rect::new(x, y, 1, len), ch, fg, bg, StyleBits::NONE);
    }
}

#[inline]
fn is_emoji_zwj_participant(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        // Exact official Unicode `Emoji` (non-ASCII) BMP + SMP codepoints so
        // ordinary UI glyphs (`●` U+25CF, `○` U+25CB, `▸` U+25B8, `✓` U+2713,
        // `✗` U+2717, `⌘` U+2318, etc.) never merge across ZWJ or widen on FE0F.
        0x00A9
            | 0x00AE
            | 0x203C
            | 0x2049
            | 0x2122
            | 0x2139
            | 0x2194..=0x2199
            | 0x21A9..=0x21AA
            | 0x231A..=0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23F3
            | 0x23F8..=0x23FA
            | 0x24C2
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2600..=0x2604
            | 0x260E
            | 0x2611
            | 0x2614..=0x2615
            | 0x2618
            | 0x261D
            | 0x2620
            | 0x2622..=0x2623
            | 0x2626
            | 0x262A
            | 0x262E..=0x262F
            | 0x2638..=0x263A
            | 0x2640
            | 0x2642
            | 0x2648..=0x2653
            | 0x265F..=0x2660
            | 0x2663
            | 0x2665..=0x2666
            | 0x2668
            | 0x267B
            | 0x267E..=0x267F
            | 0x2692..=0x2697
            | 0x2699
            | 0x269B..=0x269C
            | 0x26A0..=0x26A1
            | 0x26A7
            | 0x26AA..=0x26AB
            | 0x26B0..=0x26B1
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26C8
            | 0x26CE..=0x26CF
            | 0x26D1
            | 0x26D3..=0x26D4
            | 0x26E9..=0x26EA
            | 0x26F0..=0x26F5
            | 0x26F7..=0x26FA
            | 0x26FD
            | 0x2702
            | 0x2705
            | 0x2708..=0x270D
            | 0x270F
            | 0x2712
            | 0x2714
            | 0x2716
            | 0x271D
            | 0x2721
            | 0x2728
            | 0x2733..=0x2734
            | 0x2744
            | 0x2747
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2763..=0x2764
            | 0x2795..=0x2797
            | 0x27A1
            | 0x27B0
            | 0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0x1F004
            | 0x1F0CF
            | 0x1F170..=0x1F171
            | 0x1F17E..=0x1F17F
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F1E6..=0x1F1FF
            | 0x1F201..=0x1F202
            | 0x1F21A
            | 0x1F22F
            | 0x1F232..=0x1F23A
            | 0x1F250..=0x1F251
            | 0x1F300..=0x1FAFF
    )
}

#[inline]
fn is_clean_single_line(text: &str) -> bool {
    text.bytes().all(|b| b >= 0x20 && b != 0x7f && b != 0xc2)
}

#[allow(dead_code)]
fn sanitize_grapheme(text: &str) -> String {
    let cleaned = markdown::clean_cow(text);
    cleaned
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
}

/// Persistent terminal SGR and cursor state tracked across diff flushes so
/// steady-state single-cell updates avoid redundant SGR and `MoveTo` sequences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) struct TermState {
    pub fg: Option<PackedColor>,
    pub bg: Option<PackedColor>,
    pub attrs: Option<StyleBits>,
    pub cursor: Option<(u16, u16)>,
    pub cursor_visible: bool,
}

impl TermState {
    pub fn invalidate(&mut self) {
        self.fg = None;
        self.bg = None;
        self.attrs = None;
        self.cursor = None;
        self.cursor_visible = false;
    }
}

#[inline]
fn push_u8_ascii(out: &mut Vec<u8>, mut n: u8) {
    if n >= 100 {
        out.push(b'0' + (n / 100));
        n %= 100;
        out.push(b'0' + (n / 10));
        out.push(b'0' + (n % 10));
    } else if n >= 10 {
        out.push(b'0' + (n / 10));
        out.push(b'0' + (n % 10));
    } else {
        out.push(b'0' + n);
    }
}

#[inline]
fn push_u16_ascii(out: &mut Vec<u8>, mut n: u16) {
    let mut buf = [0u8; 5];
    let mut i = 5;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
fn write_move_to(out: &mut Vec<u8>, x: u16, y: u16) {
    out.extend_from_slice(b"\x1b[");
    push_u16_ascii(out, y.saturating_add(1));
    out.push(b';');
    push_u16_ascii(out, x.saturating_add(1));
    out.push(b'H');
}

#[inline]
fn sync_sgr(
    out: &mut Vec<u8>,
    state: &mut TermState,
    fg: PackedColor,
    bg: PackedColor,
    attrs: StyleBits,
) {
    let mut cur_attrs = match state.attrs {
        Some(a) => a,
        None => {
            out.extend_from_slice(b"\x1b[0m");
            state.fg = Some(PackedColor::RESET);
            state.bg = Some(PackedColor::RESET);
            StyleBits::NONE
        }
    };

    // 1. Selective attribute-off transitions (preserves active fg/bg).
    let off = StyleBits(cur_attrs.0 & !attrs.0);
    if off.contains(StyleBits::BOLD) || off.contains(StyleBits::DIM) {
        out.extend_from_slice(b"\x1b[22m");
        cur_attrs.remove(StyleBits::BOLD);
        cur_attrs.remove(StyleBits::DIM);
    }
    if off.contains(StyleBits::ITALIC) {
        out.extend_from_slice(b"\x1b[23m");
        cur_attrs.remove(StyleBits::ITALIC);
    }
    if off.contains(StyleBits::UNDERLINE) {
        out.extend_from_slice(b"\x1b[24m");
        cur_attrs.remove(StyleBits::UNDERLINE);
    }
    if off.contains(StyleBits::STRIKE) {
        out.extend_from_slice(b"\x1b[29m");
        cur_attrs.remove(StyleBits::STRIKE);
    }

    // 2. Background & foreground color transitions.
    if state.bg != Some(bg) {
        bg.write_bg(out);
        state.bg = Some(bg);
    }
    if state.fg != Some(fg) {
        fg.write_fg(out);
        state.fg = Some(fg);
    }

    // 3. Attribute-on transitions (emitted immediately before text).
    let on = StyleBits(attrs.0 & !cur_attrs.0);
    if on.contains(StyleBits::BOLD) {
        out.extend_from_slice(b"\x1b[1m");
    }
    if on.contains(StyleBits::DIM) {
        out.extend_from_slice(b"\x1b[2m");
    }
    if on.contains(StyleBits::ITALIC) {
        out.extend_from_slice(b"\x1b[3m");
    }
    if on.contains(StyleBits::UNDERLINE) {
        out.extend_from_slice(b"\x1b[4m");
    }
    if on.contains(StyleBits::STRIKE) {
        out.extend_from_slice(b"\x1b[9m");
    }
    state.attrs = Some(attrs);
}

/// Unidirectional cell-level diff & copy (`curr -> prev`) for damaged rows.
///
/// Never swaps `prev` and `curr`. Produces zero bytes when no damaged cell
/// changed and cursor position/visibility are unchanged.
#[allow(clippy::too_many_arguments)]
pub(in crate::tui) fn flush_diff_dirty(
    prev: &mut Grid,
    curr: &Grid,
    pool: &GraphemePool,
    damage_rows: &[bool],
    full_clear: bool,
    theme_bg: PackedColor,
    cursor_pos: Option<(u16, u16)>,
    term_state: &mut TermState,
    out: &mut Vec<u8>,
) {
    let w = curr.width;
    let h = curr.height;
    if w == 0 || h == 0 {
        return;
    }

    let resized = prev.width != w || prev.height != h;
    let do_full_clear = full_clear || resized;
    if resized {
        prev.resize(w, h, Cell::UNINIT);
    } else if do_full_clear {
        prev.fill(Cell::UNINIT);
    }

    let damaged_row_count = if do_full_clear {
        usize::from(h)
    } else {
        damage_rows
            .iter()
            .take(usize::from(h))
            .filter(|&&dirty| dirty)
            .count()
    };
    let hide_during_paint = do_full_clear || damaged_row_count > 1;

    let mut frame_started = false;
    let mut hid_cursor = false;

    let ensure_frame_started = |out: &mut Vec<u8>,
                                frame_started: &mut bool,
                                hid_cursor: &mut bool,
                                term_state: &mut TermState| {
        if !*frame_started {
            out.extend_from_slice(b"\x1b[?2026h");
            *frame_started = true;
            if hide_during_paint {
                out.extend_from_slice(b"\x1b[?25l");
                *hid_cursor = true;
                term_state.cursor_visible = false;
            }
        }
    };

    if do_full_clear {
        term_state.invalidate();
        ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
        // Never emit ED2 (\x1b[2J) because VTE accumulates logical rows even on
        // the alternate screen. Clear from home (0, 0) downward instead.
        out.extend_from_slice(b"\x1b[0m");
        theme_bg.write_bg(out);
        out.extend_from_slice(b"\x1b[1;1H\x1b[J");
        term_state.fg = Some(PackedColor::RESET);
        term_state.bg = Some(theme_bg);
        term_state.attrs = Some(StyleBits::NONE);
        term_state.cursor = Some((0, 0));
    }

    let mut cur_x: u16 = term_state.cursor.map_or(u16::MAX, |(x, _)| x);
    let mut cur_y: u16 = term_state.cursor.map_or(u16::MAX, |(_, y)| y);
    let w_usize = usize::from(w);

    for y in 0..h {
        if !do_full_clear && !damage_rows.get(usize::from(y)).copied().unwrap_or(false) {
            continue;
        }
        let row_base = usize::from(y) * w_usize;
        let last_row = y + 1 == h;
        let mut x: u16 = 0;

        while x < w {
            let idx = row_base + usize::from(x);
            let cell = curr.cells[idx];
            let prev_cell = prev.cells[idx];

            // Protect bottom-right corner cell (w - 1, h - 1) against Windows ConPTY
            // autowrap scrolling while synchronizing its background via Clear(UntilNewLine).
            if last_row && x + 1 == w {
                if do_full_clear || prev_cell.is_uninit() || cell.bg != prev_cell.bg {
                    ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
                    if cur_x != x || cur_y != y {
                        write_move_to(out, x, y);
                    }
                    if term_state.bg != Some(cell.bg) {
                        cell.bg.write_bg(out);
                        term_state.bg = Some(cell.bg);
                    }
                    out.extend_from_slice(b"\x1b[K");
                    cur_x = u16::MAX;
                    cur_y = y;
                }
                prev.cells[idx] = cell;
                x += 1;
                continue;
            }

            // Guard against a 2-cell wide glyph starting at (w - 2, h - 1), which
            // would advance into the protected bottom-right cell.
            if last_row && x + 2 == w && cell.width == 2 {
                if do_full_clear || cell != prev_cell {
                    ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
                    if cur_x != x || cur_y != y {
                        write_move_to(out, x, y);
                    }
                    sync_sgr(out, term_state, cell.fg, cell.bg, cell.attrs);
                    out.push(b' ');
                    cur_x = x + 1;
                    cur_y = y;
                    prev.cells[idx] = cell;
                }
                x += 1;
                continue;
            }

            if cell.width == 2 && x + 1 < w {
                let cont = curr.cells[idx + 1];
                let prev_cont = prev.cells[idx + 1];
                if do_full_clear || cell != prev_cell || cont != prev_cont {
                    ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
                    if cur_x != x || cur_y != y {
                        write_move_to(out, x, y);
                    }
                    sync_sgr(out, term_state, cell.fg, cell.bg, cell.attrs);
                    let text = cell.grapheme.as_str(pool);
                    if text.is_empty() {
                        out.extend_from_slice(b"  ");
                    } else {
                        out.extend_from_slice(text.as_bytes());
                    }
                    // Invalidate virtual X after touching the rightmost column to
                    // avoid terminal-specific pending-wrap divergence.
                    cur_x = if x + 2 >= w { u16::MAX } else { x + 2 };
                    cur_y = y;
                    prev.cells[idx] = cell;
                    prev.cells[idx + 1] = cont;
                }
                x += 2;
                continue;
            }

            // Narrow cell (width == 1) or defensive fallback if width == 0.
            if do_full_clear && cell.is_plain_space_with_bg(theme_bg) {
                let limit = if last_row { w.saturating_sub(1) } else { w };
                let mut run_end = x;
                while run_end < limit
                    && curr.cells[row_base + usize::from(run_end)].is_plain_space_with_bg(theme_bg)
                {
                    run_end += 1;
                }
                let run_len = run_end - x;
                // When the cursor is already at (x, y) and another non-blank cell
                // follows within <= 6 columns on this row, emitting inline ASCII
                // spaces is strictly shorter than jumping with CSI `row;colH`.
                if run_len > 0 && run_len <= 6 && run_end < limit && cur_x == x && cur_y == y {
                    ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
                    if let Some(mut attrs) = term_state.attrs {
                        if attrs.contains(StyleBits::UNDERLINE) {
                            out.extend_from_slice(b"\x1b[24m");
                            attrs.remove(StyleBits::UNDERLINE);
                        }
                        if attrs.contains(StyleBits::STRIKE) {
                            out.extend_from_slice(b"\x1b[29m");
                            attrs.remove(StyleBits::STRIKE);
                        }
                        term_state.attrs = Some(attrs);
                    }
                    if term_state.bg != Some(theme_bg) {
                        theme_bg.write_bg(out);
                        term_state.bg = Some(theme_bg);
                    }
                    for k in x..run_end {
                        out.push(b' ');
                        prev.cells[row_base + usize::from(k)] =
                            curr.cells[row_base + usize::from(k)];
                    }
                    cur_x = run_end;
                    x = run_end;
                    continue;
                }
                // Leading/trailing blanks or wide gaps (>6 cols): already erased to
                // space + theme_bg by Clear(FromCursorDown).
                for k in x..run_end {
                    prev.cells[row_base + usize::from(k)] = curr.cells[row_base + usize::from(k)];
                }
                x = run_end.max(x + 1);
                continue;
            }

            if do_full_clear || cell != prev_cell {
                ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
                if cur_x != x || cur_y != y {
                    write_move_to(out, x, y);
                }
                sync_sgr(out, term_state, cell.fg, cell.bg, cell.attrs);
                let text = cell.grapheme.as_str(pool);
                if text.is_empty() || cell.width == 0 {
                    out.push(b' ');
                } else {
                    out.extend_from_slice(text.as_bytes());
                }
                // Invalidate virtual X after writing to x == width - 1.
                cur_x = if x + 1 >= w { u16::MAX } else { x + 1 };
                cur_y = y;
                prev.cells[idx] = cell;
            }
            x += 1;
        }
    }

    // Reconcile final cursor placement and visibility.
    match cursor_pos {
        Some((cx, cy)) => {
            let cx = cx.min(w.saturating_sub(1));
            let cy = cy.min(h.saturating_sub(1));
            let need_move = cur_x != cx || cur_y != cy;
            let need_show = hid_cursor || !term_state.cursor_visible;
            if frame_started || need_move || need_show {
                ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
                if cur_x != cx || cur_y != cy {
                    write_move_to(out, cx, cy);
                }
                if hid_cursor || !term_state.cursor_visible {
                    out.extend_from_slice(b"\x1b[?25h");
                    term_state.cursor_visible = true;
                }
                term_state.cursor = Some((cx, cy));
            }
        }
        None => {
            if frame_started || term_state.cursor_visible {
                ensure_frame_started(out, &mut frame_started, &mut hid_cursor, term_state);
                if term_state.cursor_visible {
                    out.extend_from_slice(b"\x1b[?25l");
                    term_state.cursor_visible = false;
                }
                term_state.cursor = (cur_x != u16::MAX).then_some((cur_x, cur_y));
            }
        }
    }

    if frame_started {
        out.extend_from_slice(b"\x1b[?2026l");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::{queue, style};

    #[test]
    fn cell_size_is_20_bytes_and_packed_color_matches_crossterm_roundtrip() {
        assert_eq!(std::mem::size_of::<PackedColor>(), 4);
        assert_eq!(std::mem::size_of::<StyleBits>(), 1);
        assert_eq!(std::mem::size_of::<InlineGrapheme>(), 9);
        assert_eq!(std::mem::size_of::<Cell>(), 20);

        let all_colors = [
            Color::Reset,
            Color::Black,
            Color::DarkGrey,
            Color::Red,
            Color::DarkRed,
            Color::Green,
            Color::DarkGreen,
            Color::Yellow,
            Color::DarkYellow,
            Color::Blue,
            Color::DarkBlue,
            Color::Magenta,
            Color::DarkMagenta,
            Color::Cyan,
            Color::DarkCyan,
            Color::White,
            Color::Grey,
            Color::AnsiValue(0),
            Color::AnsiValue(196),
            Color::AnsiValue(255),
            Color::Rgb { r: 0, g: 0, b: 0 },
            Color::Rgb {
                r: 45,
                g: 42,
                b: 46,
            },
            Color::Rgb {
                r: 255,
                g: 128,
                b: 64,
            },
        ];
        for c in all_colors {
            let packed = PackedColor::from_color(c);
            assert_eq!(packed.to_color(), c, "roundtrip failed for {c:?}");

            let mut expected_fg = Vec::new();
            queue!(&mut expected_fg, style::SetForegroundColor(c)).unwrap();
            let mut actual_fg = Vec::new();
            packed.write_fg(&mut actual_fg);
            assert_eq!(actual_fg, expected_fg, "fg ANSI mismatch for {c:?}");

            let mut expected_bg = Vec::new();
            queue!(&mut expected_bg, style::SetBackgroundColor(c)).unwrap();
            let mut actual_bg = Vec::new();
            packed.write_bg(&mut actual_bg);
            assert_eq!(actual_bg, expected_bg, "bg ANSI mismatch for {c:?}");
        }
    }

    #[test]
    fn ascii_korean_combining_and_zwj_emoji_interning_preserve_cell_equality() {
        let mut prev = Grid::new(20, 2);
        let mut curr = Grid::new(20, 2);
        let mut pool = GraphemePool::default();
        let fg = PackedColor::RESET;
        let bg = PackedColor::RESET;

        let zwj_family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        assert!(zwj_family.len() > 8);

        {
            let mut canvas = curr.canvas(&mut pool);
            // "A" (1) + "한" (2) + "e\u{301}" (1) + "👨‍👩‍👧‍👦" (2) + "Z" (1) = 7 cols
            let used = canvas.draw_str(
                0,
                0,
                &format!("A한e\u{301}{zwj_family}Z"),
                fg,
                bg,
                StyleBits::NONE,
            );
            assert_eq!(used, 7);
        }

        assert_eq!(curr.get(0, 0).unwrap().grapheme.as_str(&pool), "A");
        assert_eq!(curr.get(0, 0).unwrap().width, 1);
        assert_eq!(curr.get(1, 0).unwrap().grapheme.as_str(&pool), "한");
        assert_eq!(curr.get(1, 0).unwrap().width, 2);
        assert_eq!(curr.get(2, 0).unwrap().width, 0);
        assert_eq!(curr.get(3, 0).unwrap().grapheme.as_str(&pool), "e\u{301}");
        assert_eq!(curr.get(3, 0).unwrap().width, 1);
        assert!(!curr.get(3, 0).unwrap().grapheme.is_pooled());
        assert_eq!(curr.get(4, 0).unwrap().grapheme.as_str(&pool), zwj_family);
        assert_eq!(curr.get(4, 0).unwrap().width, 2);
        assert!(curr.get(4, 0).unwrap().grapheme.is_pooled());
        assert_eq!(curr.get(5, 0).unwrap().width, 0);
        assert_eq!(curr.get(6, 0).unwrap().grapheme.as_str(&pool), "Z");
        assert_eq!(pool.live_count(), 1);

        // Flush once, then re-draw the identical ZWJ emoji in curr -> Cell PartialEq must match prev!
        let mut term = TermState::default();
        let mut out = Vec::new();
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &[true, true],
            true,
            bg,
            Some((7, 0)),
            &mut term,
            &mut out,
        );
        assert!(String::from_utf8_lossy(&out).contains(zwj_family));

        // Re-interning the same ZWJ emoji must yield the exact same Cell value.
        {
            let mut canvas = curr.canvas(&mut pool);
            canvas.draw_str(4, 0, zwj_family, fg, bg, StyleBits::NONE);
        }
        assert_eq!(curr.get(4, 0), prev.get(4, 0));
        out.clear();
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &[true, false],
            false,
            bg,
            Some((7, 0)),
            &mut term,
            &mut out,
        );
        assert!(
            out.is_empty(),
            "identical pooled ZWJ cell must emit 0 bytes"
        );

        // GC reclaims unreferenced entries when neither prev nor curr holds them.
        {
            let mut canvas = curr.canvas(&mut pool);
            canvas.clear(fg, bg);
        }
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &[true, true],
            false,
            bg,
            Some((0, 0)),
            &mut term,
            &mut out,
        );
        pool.gc(&[&prev, &curr]);
        assert_eq!(pool.live_count(), 0);
    }

    #[test]
    fn wide_char_overwrites_and_clipping_never_leave_orphaned_continuation_cells() {
        let mut grid = Grid::new(10, 2);
        let mut pool = GraphemePool::default();
        let fg = PackedColor::RESET;
        let bg = PackedColor::RESET;

        {
            let mut c = grid.canvas(&mut pool);
            c.draw_str(0, 0, "한글AB", fg, bg, StyleBits::NONE);
            // Overwrite left half of '한' (col 0) with 'X' -> col 1 must become space (width 1).
            c.set_cell(0, 0, 'X', fg, bg, StyleBits::NONE);
            // Overwrite right half of '글' (col 3) with 'Y' -> col 2 must become space (width 1).
            c.set_cell(3, 0, 'Y', fg, bg, StyleBits::NONE);
        }
        assert_eq!(grid.get(0, 0).unwrap().grapheme.as_str(&pool), "X");
        assert_eq!(grid.get(0, 0).unwrap().width, 1);
        assert_eq!(grid.get(1, 0).unwrap().grapheme.as_str(&pool), " ");
        assert_eq!(grid.get(1, 0).unwrap().width, 1);
        assert_eq!(grid.get(2, 0).unwrap().grapheme.as_str(&pool), " ");
        assert_eq!(grid.get(2, 0).unwrap().width, 1);
        assert_eq!(grid.get(3, 0).unwrap().grapheme.as_str(&pool), "Y");
        assert_eq!(grid.get(3, 0).unwrap().width, 1);

        // Right-edge clip with 1 col left must fill space instead of splitting wide glyph.
        {
            let mut c = grid.canvas(&mut pool);
            let mut sub = c.sub(Rect::new(0, 1, 3, 1));
            sub.draw_str(0, 0, "ab한", fg, bg, StyleBits::NONE);
        }
        assert_eq!(grid.get(0, 1).unwrap().grapheme.as_str(&pool), "a");
        assert_eq!(grid.get(1, 1).unwrap().grapheme.as_str(&pool), "b");
        assert_eq!(grid.get(2, 1).unwrap().grapheme.as_str(&pool), " ");
        assert_eq!(grid.get(2, 1).unwrap().width, 1);
        // Outside clip must stay untouched.
        assert_eq!(grid.get(3, 1).unwrap().grapheme.as_str(&pool), " ");
        assert_eq!(grid.get(3, 1).unwrap().width, 1);

        // fill_rect slicing across wide characters repairs both boundaries.
        {
            let mut c = grid.canvas(&mut pool);
            c.draw_str(0, 1, "한글가나", fg, bg, StyleBits::NONE);
            // Clear cols 1..5, slicing '한'(0..2) on left and '가'(4..6) on right.
            c.fill_rect(Rect::new(1, 1, 4, 1), '.', fg, bg, StyleBits::NONE);
        }
        for x in 0..10 {
            let cell = grid.get(x, 1).unwrap();
            if cell.width == 0 {
                assert!(x > 0 && grid.get(x - 1, 1).unwrap().width == 2);
            }
            if cell.width == 2 {
                assert!(x + 1 < 10 && grid.get(x + 1, 1).unwrap().width == 0);
            }
        }
        assert_eq!(grid.get(0, 1).unwrap().grapheme.as_str(&pool), " ");
        assert_eq!(grid.get(5, 1).unwrap().grapheme.as_str(&pool), " ");
        assert_eq!(grid.get(6, 1).unwrap().grapheme.as_str(&pool), "나");
    }

    #[test]
    fn canvas_strips_untrusted_ansi_and_control_sequences() {
        let mut grid = Grid::new(40, 2);
        let mut pool = GraphemePool::default();
        let theme = super::super::theme::default_theme();
        {
            let mut c = grid.canvas(&mut pool);
            c.draw_str(
                0,
                0,
                "\x1b[2Jhello\x1b]52;c;secret\x07\x00\u{009b}world\x1b]8;;https://evil\x1b\\!",
                PackedColor::RESET,
                PackedColor::RESET,
                StyleBits::NONE,
            );
            let spans = [Span {
                text: "\x1b[31mred\x1b[0m\r\nok".into(),
                face: Face::TEXT,
            }];
            c.draw_line(0, 1, &spans, &theme, false);
        }
        let row0 = grid.row_text(0, &pool);
        assert!(row0.starts_with("helloworld!"), "got {row0:?}");
        assert!(!row0.contains('\x1b') && !row0.contains("[2J") && !row0.contains("]52;"));
        let row1 = grid.row_text(1, &pool);
        assert!(row1.starts_with("redok"), "got {row1:?}");
        assert!(!row1.contains('\x1b') && !row1.contains('\r') && !row1.contains('\n'));
    }

    #[test]
    fn bottom_right_cell_avoids_autowrap_and_syncs_background_on_theme_change() {
        let mut prev = Grid::new(10, 4);
        let mut curr = Grid::new(10, 4);
        let mut pool = GraphemePool::default();
        let mut term = TermState::default();
        let mut out = Vec::new();

        let bg1 = PackedColor::rgb(45, 42, 46);
        let bg2 = PackedColor::rgb(46, 52, 64);
        {
            let mut c = curr.canvas(&mut pool);
            c.clear(PackedColor::RESET, bg1);
            // Attempt to write all 10 columns on the last row including (9, 3).
            c.draw_str(0, 3, "012345678X", PackedColor::RESET, bg1, StyleBits::NONE);
        }
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &[true; 4],
            true,
            bg1,
            Some((0, 0)),
            &mut term,
            &mut out,
        );
        let s1 = String::from_utf8(out.clone()).unwrap();
        assert!(s1.contains("012345678"));
        assert!(
            !s1.contains("012345678X"),
            "bottom-right character must never be printed: {s1:?}"
        );
        assert!(
            s1.contains("012345678\x1b[K"),
            "bottom-right cell must sync bg via Clear(UntilNewLine) at col 10: {s1:?}"
        );
        assert!(!s1.contains("\x1b[2J"), "ED2 must never be emitted");

        // Switch theme background without full_clear (or with bg change on last cell):
        // bottom-right cell must update its background via Clear(UntilNewLine).
        out.clear();
        {
            let mut c = curr.canvas(&mut pool);
            c.set_cell(9, 3, 'Y', PackedColor::RESET, bg2, StyleBits::NONE);
        }
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &[false, false, false, true],
            false,
            bg2,
            Some((0, 0)),
            &mut term,
            &mut out,
        );
        let s2 = String::from_utf8(out).unwrap();
        assert!(
            !s2.contains('Y'),
            "bottom-right glyph must remain suppressed: {s2:?}"
        );
        assert!(
            s2.contains("\x1b[4;10H\x1b[48;2;46;52;64m\x1b[K"),
            "expected bottom-right bg sync sequence, got {s2:?}"
        );
    }

    #[test]
    fn single_cell_diff_on_200x60_emits_under_40_bytes_with_zero_reallocations() {
        let mut prev = Grid::new(200, 60);
        let mut curr = Grid::new(200, 60);
        let mut pool = GraphemePool::default();
        let mut term = TermState::default();
        let mut out = Vec::with_capacity(4096);
        let bg = PackedColor::rgb(35, 40, 37);
        let fg = PackedColor::rgb(230, 235, 232);

        {
            let mut c = curr.canvas(&mut pool);
            c.clear(fg, bg);
            c.draw_str(0, 58, "> hello", fg, bg, StyleBits::NONE);
        }
        let all_dirty = [true; 60];
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &all_dirty,
            true,
            bg,
            Some((7, 58)),
            &mut term,
            &mut out,
        );

        let prev_ptr = prev.cells.as_ptr();
        let curr_ptr = curr.cells.as_ptr();
        let out_ptr = out.as_ptr();
        let out_cap = out.capacity();

        // Mutate 1 cell at the typing cursor (7, 58) -> '!' and advance cursor to (8, 58).
        out.clear();
        {
            let mut c = curr.canvas(&mut pool);
            c.set_cell(7, 58, '!', fg, bg, StyleBits::NONE);
        }
        let mut one_row = [false; 60];
        one_row[58] = true;
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &one_row,
            false,
            bg,
            Some((8, 58)),
            &mut term,
            &mut out,
        );
        assert!(
            out.len() < 40,
            "1-cell typing diff on 200x60 took {} bytes (>= 40): {:?}",
            out.len(),
            String::from_utf8_lossy(&out)
        );
        // Verify zero buffer reallocations in steady state.
        assert_eq!(prev.cells.as_ptr(), prev_ptr);
        assert_eq!(curr.cells.as_ptr(), curr_ptr);
        assert_eq!(out.as_ptr(), out_ptr);
        assert_eq!(out.capacity(), out_cap);

        // Also test 1-cell change at a remote position (150, 30) while cursor stays at (8, 58).
        out.clear();
        {
            let mut c = curr.canvas(&mut pool);
            c.set_cell(150, 30, '*', fg, bg, StyleBits::NONE);
        }
        let mut remote_row = [false; 60];
        remote_row[30] = true;
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &remote_row,
            false,
            bg,
            Some((8, 58)),
            &mut term,
            &mut out,
        );
        assert!(
            out.len() < 40,
            "1-cell remote diff on 200x60 took {} bytes (>= 40): {:?}",
            out.len(),
            String::from_utf8_lossy(&out)
        );
        assert_eq!(out.as_ptr(), out_ptr);
    }

    #[test]
    fn rightmost_column_write_invalidates_virtual_cursor() {
        let mut prev = Grid::new(6, 2);
        let mut curr = Grid::new(6, 2);
        let mut pool = GraphemePool::default();
        let mut term = TermState::default();
        let mut out = Vec::new();
        let bg = PackedColor::RESET;
        let fg = PackedColor::RESET;

        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &[true, true],
            true,
            bg,
            Some((0, 0)),
            &mut term,
            &mut out,
        );
        out.clear();
        {
            let mut c = curr.canvas(&mut pool);
            c.set_cell(5, 0, 'R', fg, bg, StyleBits::NONE);
            c.set_cell(0, 1, 'L', fg, bg, StyleBits::NONE);
        }
        flush_diff_dirty(
            &mut prev,
            &curr,
            &pool,
            &[true, true],
            false,
            bg,
            Some((1, 1)),
            &mut term,
            &mut out,
        );
        let s = String::from_utf8(out).unwrap();
        // After writing 'R' at (5, 0) (rightmost col), writing 'L' at (0, 1) must issue explicit MoveTo(1, 2).
        assert!(
            s.contains("\x1b[1;6HR\x1b[2;1HL"),
            "expected explicit MoveTo after rightmost col write, got {s:?}"
        );
    }

    #[test]
    fn draw_line_respects_semantic_selection_colors() {
        let nord = super::super::theme::find("nord").unwrap();
        let mut grid = Grid::new(30, 1);
        let mut pool = GraphemePool::default();
        let spans = [
            Span {
                text: "plain ".into(),
                face: Face::TEXT,
            },
            Span {
                text: "err".into(),
                face: Face::DANGER,
            },
        ];
        {
            let mut c = grid.canvas(&mut pool);
            c.draw_line(0, 0, &spans, &nord, true);
        }
        assert_eq!(
            grid.get(0, 0).unwrap().bg,
            PackedColor::from_color(Color::White)
        );
        assert_eq!(
            grid.get(0, 0).unwrap().fg,
            PackedColor::from_color(Color::Black)
        );
        assert_eq!(
            grid.get(6, 0).unwrap().bg,
            PackedColor::from_color(nord.danger)
        );
        assert_eq!(
            grid.get(6, 0).unwrap().fg,
            PackedColor::from_color(Color::Black)
        );
    }

    #[test]
    fn non_emoji_zwj_does_not_merge_or_desync_cursor_while_emoji_zwj_still_joins() {
        let mut grid = Grid::new(24, 6);
        let mut pool = GraphemePool::default();
        let fg = PackedColor::from_color(Color::White);
        let bg = PackedColor::from_color(Color::Black);

        {
            let mut c = grid.canvas(&mut pool);
            // Non-emoji ASCII + ZWJ: must stay 4 distinct 1-col cells (never 1 merged cell).
            assert_eq!(
                c.draw_str(
                    0,
                    0,
                    "a\u{200D}b\u{200D}c\u{200D}d",
                    fg,
                    bg,
                    StyleBits::NONE
                ),
                4
            );
            // Non-emoji CJK + ZWJ: must stay 2 distinct 2-col cells.
            assert_eq!(c.draw_str(0, 1, "한\u{200D}글", fg, bg, StyleBits::NONE), 4);
            // Emoji followed by ZWJ + ASCII: ZWJ stripped, emoji stays width 2, ASCII follows.
            assert_eq!(
                c.draw_str(0, 2, "👨\u{200D}abc", fg, bg, StyleBits::NONE),
                5
            );
            // True emoji ZWJ / VS16 sequences still join/promote into width-2 cells.
            assert_eq!(c.draw_str(0, 3, "👨‍👩‍👧‍👦🏳️‍🌈🐻‍❄️⚠️", fg, bg, StyleBits::NONE), 8);
            // Non-emoji UI glyphs (`●`, `○`, `▸`, `✓`, `⌘`) must NOT merge across ZWJ...
            assert_eq!(
                c.draw_str(
                    0,
                    4,
                    "●\u{200D}●\u{200D}●\u{200D}●",
                    fg,
                    bg,
                    StyleBits::NONE
                ),
                4
            );
            // ...and must NOT promote to width 2 on FE0F.
            assert_eq!(
                c.draw_str(
                    0,
                    5,
                    "●\u{FE0F}○\u{FE0F}▸\u{FE0F}✓\u{FE0F}⌘\u{FE0F}",
                    fg,
                    bg,
                    StyleBits::NONE
                ),
                5
            );
        }

        assert_eq!(grid.row_text(0, &pool).trim_end(), "abcd");
        assert_eq!(grid.get(0, 0).unwrap().grapheme.as_str(&pool), "a");
        assert_eq!(grid.get(1, 0).unwrap().grapheme.as_str(&pool), "b");
        assert_eq!(grid.get(2, 0).unwrap().grapheme.as_str(&pool), "c");
        assert_eq!(grid.get(3, 0).unwrap().grapheme.as_str(&pool), "d");

        assert_eq!(grid.row_text(1, &pool).trim_end(), "한글");
        assert_eq!(grid.get(0, 1).unwrap().width, 2);
        assert_eq!(grid.get(2, 1).unwrap().width, 2);

        assert_eq!(grid.row_text(2, &pool).trim_end(), "👨abc");
        assert_eq!(grid.get(0, 2).unwrap().width, 2);
        assert_eq!(grid.get(2, 2).unwrap().grapheme.as_str(&pool), "a");

        assert_eq!(grid.get(0, 3).unwrap().grapheme.as_str(&pool), "👨‍👩‍👧‍👦");
        assert_eq!(grid.get(0, 3).unwrap().width, 2);
        assert_eq!(grid.get(2, 3).unwrap().grapheme.as_str(&pool), "🏳️‍🌈");
        assert_eq!(grid.get(2, 3).unwrap().width, 2);
        assert_eq!(grid.get(4, 3).unwrap().grapheme.as_str(&pool), "🐻‍❄️");
        assert_eq!(grid.get(4, 3).unwrap().width, 2);
        assert_eq!(grid.get(6, 3).unwrap().grapheme.as_str(&pool), "⚠️");
        assert_eq!(grid.get(6, 3).unwrap().width, 2);

        assert_eq!(grid.row_text(4, &pool).trim_end(), "●●●●");
        for col in 0..4 {
            assert_eq!(grid.get(col, 4).unwrap().width, 1);
            assert_eq!(grid.get(col, 4).unwrap().grapheme.as_str(&pool), "●");
        }
        for col in 0..5 {
            assert_eq!(grid.get(col, 5).unwrap().width, 1);
        }
    }
}
