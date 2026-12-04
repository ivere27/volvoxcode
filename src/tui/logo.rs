//! Volvox algae startup banner logo shared by the TUI (`src/tui/reducer/logging.rs`,
//! `src/tui/render.rs`), the app-icon generator (`xtask/src/icons.rs`),
//! and the theme previewer (`xtask/src/bin/theme_preview.rs`).
//!
//! Edit the palette constants and `LOGO_ROWS` below to update the logo in all places.
//! Keep this module free of external crate dependencies so `xtask` can include it directly.

use std::f64::consts::{FRAC_PI_2, PI, TAU};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Style for a single segment of the startup logo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogoStyle {
    /// Theme-independent RGB foreground color, or `None` for plain text / spacing.
    pub rgb: Option<(u8, u8, u8)>,
    pub bold: bool,
}

impl LogoStyle {
    pub const PLAIN: Self = Self {
        rgb: None,
        bold: false,
    };

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self {
            rgb: Some((r, g, b)),
            bold: false,
        }
    }

    pub const fn rgb_bold(r: u8, g: u8, b: u8) -> Self {
        Self {
            rgb: Some((r, g, b)),
            bold: true,
        }
    }
}

/// Semantic role of a static logo span so rasterization does not rely on style equality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogoRole {
    Plain,
    Membrane,
    Colony,
    Gonidium,
}

/// A styled text segment within a logo row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogoSpan {
    pub text: &'static str,
    pub style: LogoStyle,
    pub role: LogoRole,
}

const fn plain(text: &'static str) -> LogoSpan {
    LogoSpan {
        text,
        style: PLAIN,
        role: LogoRole::Plain,
    }
}

const fn membrane(text: &'static str, style: LogoStyle) -> LogoSpan {
    LogoSpan {
        text,
        style,
        role: LogoRole::Membrane,
    }
}

const fn colony(text: &'static str, style: LogoStyle) -> LogoSpan {
    LogoSpan {
        text,
        style,
        role: LogoRole::Colony,
    }
}

const fn gonidium(text: &'static str, style: LogoStyle) -> LogoSpan {
    LogoSpan {
        text,
        style,
        role: LogoRole::Gonidium,
    }
}

// Theme-independent Volvox algae palette: every color achieves >= 3.0:1 contrast
// against both pure white (#FFFFFF) and dark terminal backgrounds (#1E1E1E / #000000).
pub const MEMBRANE_TOP: LogoStyle = LogoStyle::rgb_bold(0x2F, 0xA3, 0x65);
pub const MEMBRANE: LogoStyle = LogoStyle::rgb(0x27, 0x91, 0x5C);
pub const MEMBRANE_BOTTOM: LogoStyle = LogoStyle::rgb(0x20, 0x7E, 0x52);
pub const COLONY_LIME: LogoStyle = LogoStyle::rgb_bold(0x68, 0xA3, 0x26);
pub const COLONY_EMERALD: LogoStyle = LogoStyle::rgb_bold(0x24, 0x99, 0x54);
pub const COLONY_DEEP: LogoStyle = LogoStyle::rgb_bold(0x1D, 0x7C, 0x5A);
pub const COLONY_GOLD: LogoStyle = LogoStyle::rgb_bold(0xB5, 0x85, 0x1E);
pub const COLONY_ROSE: LogoStyle = LogoStyle::rgb_bold(0xC4, 0x6A, 0x7E);
pub const GONIDIUM: LogoStyle = LogoStyle::rgb(0x5E, 0x9F, 0x3A);
/// Carotenoid-rich resting zygospore (orange-red) used in `Dormancy`.
pub const ZYGOTE: LogoStyle = LogoStyle::rgb_bold(0xD1, 0x6C, 0x1E);
pub const ZYGOTE_DEEP: LogoStyle = LogoStyle::rgb_bold(0xB8, 0x5A, 0x1C);
const PLAIN: LogoStyle = LogoStyle::PLAIN;

/// Display column width of the logo block (used to pad any extra right-hand metadata rows).
pub const LOGO_WIDTH: usize = 10;
/// Row height of the logo block.
pub const LOGO_HEIGHT: usize = 5;

/// Braille dot-grid geometry derived from `LOGO_WIDTH` x `LOGO_HEIGHT`.
const DOT_W: usize = LOGO_WIDTH * 2; // 20 dots wide
const DOT_H: usize = LOGO_HEIGHT * 4; // 20 dots tall
const CX: f64 = (DOT_W as f64 - 1.0) * 0.5; // 9.5
const CY: f64 = (DOT_H as f64 - 1.0) * 0.5; // 9.5
const INTERIOR_MAX_R: f64 = 6.6;
const ESCAPE_MAX_R: f64 = 12.8;

/// Volvox algae startup logo rows (each row is `LOGO_WIDTH` columns wide).
///
/// ```text
///  ⡠⠔⠊⠉⠉⠑⠢⢄
/// ⡰⠁ ⠛ ⠂⠶ ⠈⢆
/// ⡇ ⠄ ⣤⠛ ⠐ ⢸
/// ⠱⡀ ⠶⠐ ⠛ ⢀⠎
///  ⠑⠢⢄⣀⣀⡠⠔⠊
/// ```
pub const LOGO_ROWS: &[&[LogoSpan]] = &[
    &[plain(" "), membrane("⡠⠔⠊⠉⠉⠑⠢⢄", MEMBRANE_TOP), plain(" ")],
    &[
        membrane("⡰⠁", MEMBRANE),
        plain(" "),
        colony("⠛", COLONY_LIME),
        plain(" "),
        gonidium("⠂", GONIDIUM),
        colony("⠶", COLONY_EMERALD),
        plain(" "),
        membrane("⠈⢆", MEMBRANE),
    ],
    &[
        membrane("⡇", MEMBRANE),
        plain(" "),
        gonidium("⠄", GONIDIUM),
        plain(" "),
        colony("⣤", COLONY_EMERALD),
        colony("⠛", COLONY_LIME),
        plain(" "),
        gonidium("⠐", GONIDIUM),
        plain(" "),
        membrane("⢸", MEMBRANE),
    ],
    &[
        membrane("⠱⡀", MEMBRANE_BOTTOM),
        plain(" "),
        colony("⠶", COLONY_DEEP),
        gonidium("⠐", GONIDIUM),
        plain(" "),
        colony("⠛", COLONY_EMERALD),
        plain(" "),
        membrane("⢀⠎", MEMBRANE_BOTTOM),
    ],
    &[
        plain(" "),
        membrane("⠑⠢⢄⣀⣀⡠⠔⠊", MEMBRANE_BOTTOM),
        plain(" "),
    ],
];

/// Counts single-column characters in `s`, returning `None` if any character is outside
/// ASCII space (`0x20`) or Unicode Braille (`U+2800..=U+28FF`, UTF-8 `E2 A0..=A3 80..=BF`).
const fn count_logo_columns(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut n = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 == b' ' {
            i += 1;
            n += 1;
        } else if b0 == 0xE2 && i + 2 < bytes.len() {
            let b1 = bytes[i + 1];
            let b2 = bytes[i + 2];
            if matches!((b1, b2), (0xA0..=0xA3, 0x80..=0xBF)) {
                i += 3;
                n += 1;
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    Some(n)
}

const fn validate_logo_rows() -> bool {
    if LOGO_ROWS.len() != LOGO_HEIGHT {
        return false;
    }
    let mut r = 0;
    while r < LOGO_ROWS.len() {
        let row = LOGO_ROWS[r];
        let mut c = 0;
        let mut width = 0;
        while c < row.len() {
            match count_logo_columns(row[c].text) {
                Some(w) => width += w,
                None => return false,
            }
            c += 1;
        }
        if width != LOGO_WIDTH {
            return false;
        }
        r += 1;
    }
    true
}

const _: () = assert!(
    validate_logo_rows(),
    "LOGO_ROWS must have LOGO_HEIGHT rows each of width LOGO_WIDTH containing only space/Braille"
);

/// Owned styled segment produced by the procedural logo animator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedLogoSpan {
    pub text: String,
    pub style: LogoStyle,
}

/// Frame cadence for the procedural 3D Volvox animation (~12.5 FPS).
#[allow(dead_code)]
pub const LOGO_FRAME_MS: u128 = 80;

/// Duration of each auto-transition behavior segment (ms).
const SEGMENT_MS: u128 = 6_000;
/// Smoothstep blend duration when transitioning between behaviors (ms).
const BLEND_MS: u128 = 1_100;

/// Distinct biological Volvox algae animation behaviors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogoBehavior {
    Rolling,
    Photosynthesis,
    Swimming,
    Phototaxis,
    Birth,
    Fertilization,
    Inversion,
    Cleavage,
    Dormancy,
}

#[allow(dead_code)]
pub const ALL_BEHAVIORS: [LogoBehavior; 9] = [
    LogoBehavior::Rolling,
    LogoBehavior::Photosynthesis,
    LogoBehavior::Swimming,
    LogoBehavior::Phototaxis,
    LogoBehavior::Birth,
    LogoBehavior::Fertilization,
    LogoBehavior::Inversion,
    LogoBehavior::Cleavage,
    LogoBehavior::Dormancy,
];

// `behavior_for_segment` swaps indices (0, 1) on boundary collisions and inspects index `N - 1`
// of the previous block, which requires at least 3 behaviors so index `N - 1` is disjoint from 0..=1.
const _: () = assert!(ALL_BEHAVIORS.len() >= 3);

impl LogoBehavior {
    #[allow(dead_code)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rolling => "Rolling",
            Self::Photosynthesis => "Photo",
            Self::Swimming => "Swim",
            Self::Phototaxis => "Light",
            Self::Birth => "Birth",
            Self::Fertilization => "Fusion",
            Self::Inversion => "Invert",
            Self::Cleavage => "Divide",
            Self::Dormancy => "Zygote",
        }
    }

    /// Whether this behavior tells a single-cycle narrative normalized to `0.0..=1.0`
    /// over `SEGMENT_MS` (starting and ending in the shared rest pose).
    const fn is_narrative(self) -> bool {
        matches!(
            self,
            Self::Birth | Self::Fertilization | Self::Inversion | Self::Cleavage | Self::Dormancy
        )
    }
}

const BRAILLE_BASE: u32 = 0x2800;
const BRAILLE_BIT: [[u8; 4]; 2] = [
    [0x01, 0x02, 0x04, 0x40], // left column (dx = 0), dy = 0..3
    [0x08, 0x10, 0x20, 0x80], // right column (dx = 1), dy = 0..3
];

/// Precomputed static membrane cell entry extracted once from `LOGO_ROWS`.
#[derive(Clone, Copy)]
struct MembraneCell {
    row: usize,
    col: usize,
    bits: u8,
    cell_y: f64,
    angle: f64,
}

fn membrane_cells() -> &'static [MembraneCell] {
    static CELLS: OnceLock<Vec<MembraneCell>> = OnceLock::new();
    CELLS.get_or_init(|| {
        let mut cells = Vec::new();
        for (r, row) in LOGO_ROWS.iter().enumerate().take(LOGO_HEIGHT) {
            let mut c = 0usize;
            for span in *row {
                for ch in span.text.chars() {
                    if c >= LOGO_WIDTH {
                        break;
                    }
                    if span.role == LogoRole::Membrane {
                        let cp = ch as u32;
                        if (BRAILLE_BASE..=0x28FF).contains(&cp) {
                            let cell_x = c as f64 * 2.0 + 0.5;
                            let cell_y = r as f64 * 4.0 + 1.5;
                            let angle = (cell_y - CY).atan2(cell_x - CX);
                            cells.push(MembraneCell {
                                row: r,
                                col: c,
                                bits: (cp - BRAILLE_BASE) as u8,
                                cell_y,
                                angle,
                            });
                        }
                    }
                    c += 1;
                }
            }
        }
        cells
    })
}

#[derive(Clone, Copy)]
struct ColonyState {
    /// Center coordinate in dot space (a 2x2 block starts at `round(x - 0.5), round(y - 0.5)`).
    x: f64,
    y: f64,
    z: f64,
    /// Relative size: >= 0.55 = 2x2 daughter colony, > 0.1 = 1x1 bud, <= 0.1 = hidden.
    size: f64,
    /// Extra brightness boost (sunlight / signaling flash / birth glow).
    glow: f64,
    /// Blend toward carotenoid orange-red zygospore palette (`0.0` = normal, `1.0` = zygote).
    zygote: f64,
    /// Allow crossing the outer membrane (used during `Birth` release through an open pore).
    escaping: bool,
}

#[derive(Clone, Copy)]
struct GonidiumState {
    x: f64,
    y: f64,
    z: f64,
    glow: f64,
    /// Visibility/intensity (`<= 0.15` = hidden).
    visible: f64,
}

/// Transient dot used by O2 bubbles, gamete packets, embryo rings, and zygospore spines.
#[derive(Clone, Copy)]
struct ExtraDot {
    x: f64,
    y: f64,
    z: f64,
    glow: f64,
    zygote: f64,
    /// Visibility (`<= 0.15` = not plotted).
    active: f64,
    /// Allow crossing the outer membrane through an open pore (e.g. incoming gamete packet).
    escaping: bool,
}

impl ExtraDot {
    const INACTIVE: Self = Self {
        x: CX,
        y: CY,
        z: 0.0,
        glow: 0.0,
        zygote: 0.0,
        active: 0.0,
        escaping: false,
    };
}

const MAX_EXTRAS: usize = 12;

#[derive(Clone, Copy)]
struct VolvoxPose {
    colonies: [ColonyState; 4],
    gonidia: [GonidiumState; 4],
    extras: [ExtraDot; MAX_EXTRAS],
    /// Membrane pore direction (radians) and openness (`0.0..=1.0`) for `Birth` / `Fertilization`.
    pore_angle: f64,
    pore_open: f64,
    /// Angular position (radians) of the rim light beacon (`Phototaxis` / `Fertilization`).
    beacon_angle: f64,
    /// Vertical dot-space coordinate of the sunlight sweep (`Photosynthesis`).
    sun_y: f64,
    /// Vertical direction (`1.0` or `-1.0`) of the metachronal ciliary wave (`Swimming`).
    wave_dir: f64,
    /// Weights `(perimeter_wave, sun_sweep, beacon, metachronal_wave)` blending membrane lighting.
    membrane_weights: (f64, f64, f64, f64),
    /// Dimming factor for the outer membrane (`0.0` = normal, `1.0` = dormant deep green).
    membrane_dim: f64,
}

#[derive(Clone, Copy)]
struct SegmentVariant {
    mirror_x: bool,
    mirror_y: bool,
    speed: f64,
    phase: f64,
}

impl SegmentVariant {
    fn for_segment(seg: u64, seed: u64) -> Self {
        let h = hash_u64(seed ^ seg.wrapping_mul(0x94D0_49BB_1331_11EB) ^ 0xA5A5_5A5A);
        let mirror_x = (h & 1) != 0;
        let mirror_y = ((h >> 1) & 1) != 0;
        let speed_unit = ((h >> 8) & 0xFF) as f64 / 255.0;
        let phase_unit = ((h >> 16) & 0xFF) as f64 / 255.0;
        Self {
            mirror_x,
            mirror_y,
            speed: 0.85 + 0.30 * speed_unit,
            phase: phase_unit * TAU,
        }
    }
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn lerp_angle(a: f64, b: f64, t: f64) -> f64 {
    let mut diff = (b - a).rem_euclid(TAU);
    if diff > PI {
        diff -= TAU;
    }
    a + diff * t
}

fn smoothstep(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Shortest angular chord distance `2 * |sin(d/2)|` in `0.0..=2.0`.
fn angle_chord(a: f64, b: f64) -> f64 {
    2.0 * (0.5 * (a - b)).sin().abs()
}

fn session_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x564F_4C56_4F58)
    })
}

fn hash_u64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Deterministic Fisher-Yates permutation of `0..ALL_BEHAVIORS.len()` for a shuffle block.
fn shuffled_block(block: u64, seed: u64) -> [usize; ALL_BEHAVIORS.len()] {
    const N: usize = ALL_BEHAVIORS.len();
    let mut perm = [0usize; N];
    for (i, slot) in perm.iter_mut().enumerate() {
        *slot = i;
    }
    let mut state = hash_u64(seed ^ block.wrapping_mul(0x517C_C1B7_2722_0A95));
    for i in (1..N).rev() {
        state = hash_u64(state);
        let j = (state as usize) % (i + 1);
        perm.swap(i, j);
    }
    perm
}

/// O(1) deterministic pseudo-random behavior for segment `seg`:
/// cycles through shuffled bags of all behaviors and never repeats the immediately
/// preceding segment (even across block boundaries).
fn behavior_for_segment(seg: u64, seed: u64) -> LogoBehavior {
    const N: u64 = ALL_BEHAVIORS.len() as u64;
    let block = seg / N;
    let idx = (seg % N) as usize;
    let mut perm = shuffled_block(block, seed);
    if block > 0 && idx < 2 {
        let prev_perm = shuffled_block(block - 1, seed);
        if perm[0] == prev_perm[ALL_BEHAVIORS.len() - 1] {
            perm.swap(0, 1);
        }
    }
    ALL_BEHAVIORS[perm[idx]]
}

/// Shared rest pose used as the start and end frame of narrative behaviors.
const REST_COLONIES: [(f64, f64, f64); 4] = [
    (3.2, -2.6, 0.6),  // top-right (exits in `Birth`)
    (-3.2, -2.6, 0.6), // top-left
    (-3.0, 2.8, -0.5), // bottom-left
    (3.0, 2.8, 0.2),   // bottom-right
];

const REST_GONIDIA: [(f64, f64, f64); 4] = [
    (0.0, -4.4, 0.3),  // top
    (4.6, 0.2, -0.2),  // right
    (0.0, 4.4, 0.2),   // bottom
    (-4.6, -0.2, 0.4), // left
];

fn rest_pose(t: f64) -> VolvoxPose {
    let mut colonies = [ColonyState {
        x: CX,
        y: CY,
        z: 0.0,
        size: 1.0,
        glow: 0.0,
        zygote: 0.0,
        escaping: false,
    }; 4];
    for (i, (slot, &(rx, ry, rz))) in colonies.iter_mut().zip(REST_COLONIES.iter()).enumerate() {
        let (dx, dy, dz, glow) = match i {
            0 => {
                let a = t * 1.1;
                (0.55 * a.cos(), 0.55 * a.sin(), 0.4 * a.sin(), 0.0)
            }
            1 => {
                let a = t * 1.1;
                (-0.55 * a.cos(), 0.55 * a.sin(), 0.4 * a.sin(), 0.0)
            }
            2 => {
                let a = t * 1.48 + 2.4;
                (0.58 * a.cos(), 0.62 * a.sin(), 0.45 * a.sin(), 0.0)
            }
            _ => {
                let a = t * 0.85 + 0.7;
                let shimmer = 0.8 * (t * 0.55).sin().max(0.0).powi(4);
                (0.35 * a.cos(), 0.35 * a.sin(), 0.3 * a.sin(), shimmer)
            }
        };
        *slot = ColonyState {
            x: CX + rx + dx,
            y: CY + ry + dy,
            z: rz + dz,
            size: 1.0,
            glow,
            zygote: 0.0,
            escaping: false,
        };
    }
    let mut gonidia = [GonidiumState {
        x: CX,
        y: CY,
        z: 0.0,
        glow: 0.0,
        visible: 1.0,
    }; 4];
    for (i, (slot, &(gx, gy, gz))) in gonidia.iter_mut().zip(REST_GONIDIA.iter()).enumerate() {
        let a = -t * 1.3 + i as f64 * 1.5;
        *slot = GonidiumState {
            x: CX + gx + 0.5 * a.sin(),
            y: CY + gy + 0.5 * a.cos(),
            z: gz,
            glow: 0.0,
            visible: 1.0,
        };
    }
    VolvoxPose {
        colonies,
        gonidia,
        extras: [ExtraDot::INACTIVE; MAX_EXTRAS],
        pore_angle: -0.73,
        pore_open: 0.0,
        beacon_angle: 0.0,
        sun_y: CY,
        wave_dir: 1.0,
        membrane_weights: (1.0, 0.0, 0.0, 0.0),
        membrane_dim: 0.0,
    }
}

fn mirror_angle(angle: f64, mx: bool, my: bool) -> f64 {
    let mut c = angle.cos();
    let mut s = angle.sin();
    if mx {
        c = -c;
    }
    if my {
        s = -s;
    }
    s.atan2(c)
}

fn apply_mirror(mut pose: VolvoxPose, mx: bool, my: bool) -> VolvoxPose {
    if !mx && !my {
        return pose;
    }
    let fx = |x: f64| if mx { 2.0 * CX - x } else { x };
    let fy = |y: f64| if my { 2.0 * CY - y } else { y };
    for c in &mut pose.colonies {
        c.x = fx(c.x);
        c.y = fy(c.y);
    }
    for g in &mut pose.gonidia {
        g.x = fx(g.x);
        g.y = fy(g.y);
    }
    for e in &mut pose.extras {
        if e.active > 0.0 {
            e.x = fx(e.x);
            e.y = fy(e.y);
        }
    }
    pose.pore_angle = mirror_angle(pose.pore_angle, mx, my);
    pose.beacon_angle = mirror_angle(pose.beacon_angle, mx, my);
    pose.sun_y = fy(pose.sun_y);
    if my {
        pose.wave_dir = -pose.wave_dir;
    }
    pose
}

fn eval_rolling(pose: &mut VolvoxPose, t: f64) {
    let yaw = t * 1.05;
    let pitch = 0.42 * (t * 0.55).sin();
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    const BASE: [(f64, f64, f64); 4] = [
        (3.2, -2.5, 2.4),
        (-3.2, -2.5, 2.4),
        (2.2, 3.1, -2.8),
        (-2.0, 2.2, -2.2),
    ];
    for (i, (slot, &(x, y, z))) in pose.colonies.iter_mut().zip(BASE.iter()).enumerate() {
        let x1 = x * cy + z * sy;
        let z1 = -x * sy + z * cy;
        let y2 = y * cp - z1 * sp;
        let z2 = y * sp + z1 * cp;
        let bob = if i == 2 { 0.35 * (t * 2.3).sin() } else { 0.0 };
        let glow = if i == 3 {
            0.9 * (t * 0.5).sin().max(0.0).powi(4)
        } else {
            0.0
        };
        *slot = ColonyState {
            x: CX + x1,
            y: CY + y2 + bob,
            z: z2,
            size: 1.0,
            glow,
            zygote: 0.0,
            escaping: false,
        };
    }
    let (ssy, scy) = (-t * 0.72).sin_cos();
    const G_BASE: [(f64, f64, f64); 4] = [
        (4.8, 0.4, -1.8),
        (-4.6, -1.0, 2.0),
        (0.6, -4.6, -1.6),
        (-0.8, 4.4, 2.2),
    ];
    for (i, (slot, &(x, y, z))) in pose.gonidia.iter_mut().zip(G_BASE.iter()).enumerate() {
        let x1 = x * scy + z * ssy;
        let z1 = -x * ssy + z * scy;
        *slot = GonidiumState {
            x: CX + x1,
            y: CY + y + 0.55 * (t * 1.3 + i as f64 * 1.7).sin(),
            z: z1,
            glow: 0.0,
            visible: 1.0,
        };
    }
}

fn eval_photosynthesis(pose: &mut VolvoxPose, t: f64) {
    let sun_y = CY + 7.5 * (t * 1.35).sin();
    pose.sun_y = sun_y;
    pose.membrane_weights = (0.0, 1.0, 0.0, 0.0);
    const ANCHORS: [(f64, f64); 4] = [(3.0, -2.8), (-3.0, -2.8), (-2.6, 2.8), (2.6, 2.5)];
    for (i, (slot, &(ax, ay))) in pose.colonies.iter_mut().zip(ANCHORS.iter()).enumerate() {
        let (amp, phase, y_freq) = match i {
            0 | 1 => (0.16, 0.0, 1.8),
            2 => (0.18, 1.2, 2.35),
            _ => (0.10, 0.5, 1.35),
        };
        let breathe = 1.0 + amp * (t * 1.35 - phase).sin();
        let x = CX + ax * breathe;
        let y = CY + ay * breathe + 0.55 * (t * y_freq + phase).cos();
        let proximity = (1.0 - (y - sun_y).abs() / 5.5).clamp(0.0, 1.0);
        let base_glow = if i == 3 { 0.35 } else { 0.0 };
        *slot = ColonyState {
            x,
            y,
            z: proximity * 3.0 - 1.0,
            size: 1.0,
            glow: proximity * 1.8 + base_glow,
            zygote: 0.0,
            escaping: false,
        };
    }
    for (i, slot) in pose.gonidia.iter_mut().enumerate() {
        let phase = i as f64 * FRAC_PI_2 + t * 0.6;
        let r = 4.6 + 0.8 * (t * 1.6 + i as f64).sin();
        let x = CX + r * phase.cos();
        let y = CY + r * phase.sin();
        let proximity = (1.0 - (y - sun_y).abs() / 5.0).clamp(0.0, 1.0);
        *slot = GonidiumState {
            x,
            y,
            z: proximity * 3.0,
            glow: proximity * 2.0,
            visible: 1.0,
        };
    }
    // Rising O2 micro-bubbles released during photosynthetic respiration.
    const BUBBLE_LANES: [f64; 4] = [-2.6, -0.8, 1.0, 2.7];
    for (i, (extra, &lane_x)) in pose.extras.iter_mut().zip(BUBBLE_LANES.iter()).enumerate() {
        let phase = (t * 0.55 + i as f64 * 0.25).rem_euclid(1.0);
        let fade = smoothstep(phase / 0.15) * (1.0 - smoothstep((phase - 0.80) / 0.20));
        let bx = CX + lane_x + 0.75 * (phase * TAU + i as f64 * 1.7).sin();
        let by = CY + lerp(4.4, -5.2, phase);
        let proximity = (1.0 - (by - sun_y).abs() / 5.5).clamp(0.0, 1.0);
        *extra = ExtraDot {
            x: bx,
            y: by,
            z: 1.2 + proximity * 1.5,
            glow: 0.8 + proximity * 1.2,
            zygote: 0.0,
            active: fade,
            escaping: false,
        };
    }
}

fn eval_swimming(pose: &mut VolvoxPose, t: f64) {
    // Pole-to-pole metachronal ciliary wave driving laminar internal circulation.
    pose.membrane_weights = (0.0, 0.0, 0.0, 1.0);
    let a_pair = t * 1.55;
    let pair_dx = 2.7 + 1.25 * a_pair.cos();
    let pair_y = CY - 1.1 + 2.4 * a_pair.sin();
    let pair_z = 2.4 * a_pair.cos();
    let pair_glow = 0.35 * (a_pair * 2.0).sin().max(0.0);
    pose.colonies[0] = ColonyState {
        x: CX + pair_dx,
        y: pair_y,
        z: pair_z,
        size: 1.0,
        glow: pair_glow,
        zygote: 0.0,
        escaping: false,
    };
    pose.colonies[1] = ColonyState {
        x: CX - pair_dx,
        y: pair_y,
        z: pair_z,
        size: 1.0,
        glow: pair_glow,
        zygote: 0.0,
        escaping: false,
    };
    let a2 = t * 1.85 + 1.1;
    pose.colonies[2] = ColonyState {
        x: CX - 2.1 + 1.45 * a2.sin(),
        y: CY + 2.3 + 1.15 * (2.0 * a2).sin(),
        z: 1.8 * a2.cos(),
        size: 1.0,
        glow: 0.25 * (a2 * 2.0).sin().max(0.0),
        zygote: 0.0,
        escaping: false,
    };
    let a3 = t * 1.15;
    pose.colonies[3] = ColonyState {
        x: CX + 2.1 + 0.9 * a3.cos(),
        y: CY + 1.9 + 1.0 * a3.sin(),
        z: 1.6 + 0.8 * a3.cos(),
        size: 1.0,
        glow: 0.45 + 0.45 * (t * 2.1).sin().max(0.0),
        zygote: 0.0,
        escaping: false,
    };
    for (i, slot) in pose.gonidia.iter_mut().enumerate() {
        let a = -t * 1.85 + i as f64 * FRAC_PI_2;
        *slot = GonidiumState {
            x: CX + 4.9 * a.cos(),
            y: CY + 4.9 * a.sin(),
            z: 2.0 * (a * 2.0).sin(),
            glow: 0.35,
            visible: 1.0,
        };
    }
}

fn eval_phototaxis(pose: &mut VolvoxPose, t: f64) {
    let beacon_angle = t * 0.85;
    pose.beacon_angle = beacon_angle;
    pose.membrane_weights = (0.0, 0.0, 1.0, 0.0);
    let (ly, lx) = beacon_angle.sin_cos();
    let (px, py) = (-ly, lx);
    let formations: [(f64, f64, f64); 4] = [
        (1.5, -2.0, 0.35 * (t * 2.2).sin()),
        (1.5, 2.0, 0.35 * (t * 2.2).sin()),
        (0.3, 0.85 * (t * 2.8).sin(), 0.45 * (t * 3.1).cos()),
        (3.2, 0.0, 0.25 * (t * 1.5).sin()),
    ];
    for (i, (slot, &(fwd, side, jig))) in
        pose.colonies.iter_mut().zip(formations.iter()).enumerate()
    {
        let x = CX + lx * (fwd + jig) + px * side;
        let y = CY + ly * (fwd + jig) + py * side;
        let align = ((x - CX) * lx + (y - CY) * ly) / 4.5;
        let boost = if i == 3 { 0.45 } else { 0.0 };
        *slot = ColonyState {
            x,
            y,
            z: align * 2.5,
            size: 1.0,
            glow: align.clamp(0.0, 1.0) * 1.6 + boost,
            zygote: 0.0,
            escaping: false,
        };
    }
    for (i, slot) in pose.gonidia.iter_mut().enumerate() {
        let spread = (i as f64 - 1.5) * 0.42;
        let a = beacon_angle + spread + 0.15 * (t * 3.0 + i as f64).sin();
        let r = 4.6 + 0.9 * (t * 2.2 + i as f64).cos();
        *slot = GonidiumState {
            x: CX + r * a.cos(),
            y: CY + r * a.sin(),
            z: 2.5,
            glow: 1.4,
            visible: 1.0,
        };
    }
}

fn eval_birth(pose: &mut VolvoxPose, u: f64) {
    let pore_angle = -0.73; // Aims directly through the top-right rim into (col 9, row 0).
    pose.pore_angle = pore_angle;
    pose.membrane_dim =
        0.42 * smoothstep((u - 0.20) / 0.22) * (1.0 - smoothstep((u - 0.65) / 0.30));
    let (ey, ex) = pore_angle.sin_cos();
    let start = pose.colonies[0];

    if u < 0.25 {
        let p = smoothstep(u / 0.25);
        pose.colonies[0] = ColonyState {
            x: lerp(start.x, CX + ex * 5.2, p),
            y: lerp(start.y, CY + ey * 5.2, p),
            z: lerp(start.z, 2.8, p),
            size: 1.0,
            glow: p * 1.8,
            zygote: 0.0,
            escaping: false,
        };
        pose.pore_open = smoothstep((u - 0.14) / 0.11);
    } else if u < 0.70 {
        let p = smoothstep((u - 0.25) / 0.45);
        pose.colonies[0] = ColonyState {
            x: CX + lerp(ex * 5.2, ex * 12.2, p),
            y: CY + lerp(ey * 5.2, ey * 12.2, p),
            z: 3.2,
            size: if p < 0.72 {
                1.0
            } else {
                lerp(1.0, 0.35, (p - 0.72) / 0.28)
            },
            glow: 2.0 * (1.0 - p * 0.5),
            zygote: 0.0,
            escaping: true,
        };
        pose.pore_open = 1.0 - smoothstep((u - 0.56) / 0.14);
    } else {
        let p = smoothstep((u - 0.70) / 0.30);
        pose.colonies[0] = ColonyState {
            x: lerp(CX + 0.5, start.x, p),
            y: lerp(CY - 0.5, start.y, p),
            z: lerp(-0.5, start.z, p),
            size: lerp(0.30, 1.0, p),
            glow: 1.0 * (1.0 - p),
            zygote: 0.0,
            escaping: false,
        };
        pose.pore_open = 0.0;
    }

    let pulse = (u * PI).sin();
    for c in &mut pose.colonies[1..3] {
        c.x -= ex * 0.65 * pulse;
        c.y -= ey * 0.65 * pulse;
    }

    let home3 = pose.colonies[3];
    if u < 0.28 {
        let p = smoothstep(u / 0.28);
        pose.colonies[3].x = lerp(home3.x, CX + ex * 3.0, p);
        pose.colonies[3].y = lerp(home3.y, CY + ey * 3.0, p);
        pose.colonies[3].z = lerp(home3.z, 2.0, p);
        pose.colonies[3].glow = lerp(home3.glow, 1.2, p);
    } else if u < 0.64 {
        let p = smoothstep((u - 0.28) / 0.20);
        pose.colonies[3].x = CX + ex * lerp(3.0, 4.5, p);
        pose.colonies[3].y = CY + ey * lerp(3.0, 4.5, p);
        pose.colonies[3].z = lerp(2.0, 2.4, p);
        pose.colonies[3].glow = lerp(1.2, 1.6, p);
    } else {
        let p = smoothstep((u - 0.64) / 0.36);
        pose.colonies[3].x = lerp(CX + ex * 4.5, home3.x, p);
        pose.colonies[3].y = lerp(CY + ey * 4.5, home3.y, p);
        pose.colonies[3].z = lerp(2.4, home3.z, p);
        pose.colonies[3].glow = lerp(1.6, home3.glow, p);
    }
}

fn eval_fertilization(pose: &mut VolvoxPose, u: f64) {
    // Sexual cycle: an incoming sperm packet enters through a rim pore, fuses with an
    // interior egg cell at the center, flashes as a carotenoid zygote, and settles.
    let entry_angle = -0.73;
    pose.pore_angle = entry_angle;
    pose.beacon_angle = entry_angle;
    let (ey, ex) = entry_angle.sin_cos();
    let (px, py) = (-ey, ex);

    let env = (u * PI).sin();
    let beacon_w = 0.65 * env;
    pose.membrane_weights = (1.0 - beacon_w, 0.0, beacon_w, 0.0);

    let spread = env * 0.14;
    for (i, c) in pose.colonies.iter_mut().enumerate() {
        c.x = CX + (c.x - CX) * (1.0 + spread);
        c.y = CY + (c.y - CY) * (1.0 + spread);
        c.z -= spread * 2.0;
        if i == 3 {
            c.glow += 0.5 * env;
        }
    }

    let egg_home = pose.gonidia[0];
    if u < 0.18 {
        let p = smoothstep(u / 0.18);
        pose.gonidia[0] = GonidiumState {
            x: lerp(egg_home.x, CX, p),
            y: lerp(egg_home.y, CY, p),
            z: lerp(egg_home.z, 2.4, p),
            glow: p * 1.4,
            visible: 1.0,
        };
    } else if u < 0.80 {
        pose.gonidia[0] = GonidiumState {
            x: CX,
            y: CY,
            z: 2.4,
            glow: 1.4,
            visible: if u < 0.52 { 1.0 } else { 0.0 },
        };
    } else {
        let p = smoothstep((u - 0.80) / 0.20);
        pose.gonidia[0] = GonidiumState {
            x: lerp(CX, egg_home.x, p),
            y: lerp(CY, egg_home.y, p),
            z: lerp(2.4, egg_home.z, p),
            glow: (1.0 - p) * 1.2,
            visible: 1.0,
        };
    }

    if u < 0.22 {
        let p = smoothstep(u / 0.22);
        let fade = smoothstep(u / 0.08);
        pose.pore_open = smoothstep((u - 0.08) / 0.14) * 0.85;
        let dist = lerp(12.0, 6.4, p);
        for (i, extra) in pose.extras.iter_mut().take(4).enumerate() {
            let offset = (i as f64 - 1.5) * 0.55;
            let trail = if i % 2 == 0 { 0.35 } else { -0.35 };
            *extra = ExtraDot {
                x: CX + ex * (dist + trail) + px * offset,
                y: CY + ey * (dist + trail) + py * offset,
                z: 2.8,
                glow: 1.6,
                zygote: 0.0,
                active: fade,
                escaping: true,
            };
        }
    } else if u < 0.52 {
        let p = smoothstep((u - 0.22) / 0.30);
        pose.pore_open = 0.85 * (1.0 - smoothstep((u - 0.32) / 0.16));
        let dist = lerp(6.4, 0.5, p);
        let swirl_r = (1.0 - p) * 0.75 + p * 0.35;
        for (i, extra) in pose.extras.iter_mut().take(4).enumerate() {
            let a = i as f64 * FRAC_PI_2 + p * PI * 1.5;
            *extra = ExtraDot {
                x: CX + ex * dist + swirl_r * a.cos(),
                y: CY + ey * dist + swirl_r * a.sin(),
                z: 2.8,
                glow: 1.7,
                zygote: smoothstep((p - 0.75) / 0.25) * 0.4,
                active: 1.0,
                escaping: p < 0.45,
            };
        }
    } else if u < 0.80 {
        pose.pore_open = 0.0;
        let w = (u - 0.52) / 0.28;
        let flash = (w * PI).sin();
        let zygote = smoothstep(w / 0.20) * (1.0 - smoothstep((w - 0.72) / 0.28));
        let fade = 1.0 - smoothstep((w - 0.78) / 0.22);
        let r = 0.35 + 1.15 * flash;
        for (i, extra) in pose.extras.iter_mut().take(4).enumerate() {
            let a = i as f64 * FRAC_PI_2 + w * PI;
            *extra = ExtraDot {
                x: CX + r * a.cos(),
                y: CY + r * a.sin(),
                z: 3.0,
                glow: 0.8 + 1.4 * flash,
                zygote,
                active: fade,
                escaping: false,
            };
        }
    } else {
        pose.pore_open = 0.0;
    }
}

fn eval_inversion(pose: &mut VolvoxPose, u: f64) {
    let spread = (u * PI).sin() * 0.14;
    for c in &mut pose.colonies {
        c.x = CX + (c.x - CX) * (1.0 + spread);
        c.y = CY + (c.y - CY) * (1.0 + spread);
        c.z -= spread * 2.0;
    }

    let seed_home = pose.gonidia[0];
    if u < 0.15 {
        let p = smoothstep(u / 0.15);
        pose.gonidia[0] = GonidiumState {
            x: lerp(seed_home.x, CX, p),
            y: lerp(seed_home.y, CY, p),
            z: lerp(seed_home.z, 2.5, p),
            glow: p * 1.8,
            visible: 1.0,
        };
    } else if u < 0.85 {
        pose.gonidia[0].visible = 0.0;
        let w = (u - 0.15) / 0.70;
        let (radius, gap_half, flip_angle, evert_progress) = if w < 0.22 {
            let p = smoothstep(w / 0.22);
            (lerp(0.7, 3.0, p), lerp(0.15, 0.85, p), 0.0, 0.0)
        } else if w < 0.74 {
            let p = smoothstep((w - 0.22) / 0.52);
            let widen = 0.85 + 0.55 * (p * PI).sin();
            (3.0, widen, p * PI, p)
        } else {
            let p = smoothstep((w - 0.74) / 0.26);
            (lerp(3.0, 0.7, p), lerp(0.85, 0.05, p), PI, 1.0)
        };

        const RING_DOTS: usize = 10;
        let (sf, cf) = flip_angle.sin_cos();
        for (i, extra) in pose.extras.iter_mut().take(RING_DOTS).enumerate() {
            let frac = i as f64 / (RING_DOTS - 1) as f64;
            let theta = (-FRAC_PI_2 + gap_half) + frac * (TAU - 2.0 * gap_half);
            let lx = radius * theta.cos();
            let ly = radius * theta.sin();
            // Eversion wave starts at the phialopore lip (edge_dist = 1) and sweeps to the pole,
            // inverting color from deep inner shade to bright lime flagellated exterior.
            let edge_dist = (frac - 0.5).abs() * 2.0;
            let dot_everted = smoothstep(evert_progress * 1.45 - (1.0 - edge_dist) * 0.45);
            let z = lerp(-1.6, 1.6, dot_everted) + ly * sf * 0.25;
            let glow = dot_everted * (0.85 + 0.45 * (evert_progress * PI).sin());
            *extra = ExtraDot {
                x: CX + lx,
                y: CY + ly * cf,
                z,
                glow,
                zygote: 0.0,
                active: 1.0,
                escaping: false,
            };
        }
    } else {
        let p = smoothstep((u - 0.85) / 0.15);
        pose.gonidia[0] = GonidiumState {
            x: lerp(CX, seed_home.x, p),
            y: lerp(CY, seed_home.y, p),
            z: lerp(2.5, seed_home.z, p),
            glow: (1.0 - p) * 1.4,
            visible: 1.0,
        };
    }
}

fn eval_cleavage(pose: &mut VolvoxPose, u: f64) {
    // Synchronized 1 -> 2 -> 4 -> 8 embryonic cleavage forming a hollow 8-cell blastula ring.
    let spread = (u * PI).sin() * 0.16;
    for c in &mut pose.colonies {
        c.x = CX + (c.x - CX) * (1.0 + spread);
        c.y = CY + (c.y - CY) * (1.0 + spread);
        c.z -= spread * 2.5;
    }

    let seed_home = pose.gonidia[3];
    if u < 0.14 {
        let p = smoothstep(u / 0.14);
        pose.gonidia[3] = GonidiumState {
            x: lerp(seed_home.x, CX, p),
            y: lerp(seed_home.y, CY, p),
            z: lerp(seed_home.z, 2.6, p),
            glow: p * 1.8,
            visible: 1.0,
        };
    } else if u < 0.86 {
        pose.gonidia[3].visible = 0.0;
        let w = (u - 0.14) / 0.72;
        let s0 = smoothstep(w / 0.20);
        let s1 = smoothstep((w - 0.24) / 0.20);
        let s2 = smoothstep((w - 0.48) / 0.20);
        let compact = smoothstep((w - 0.76) / 0.24);
        let scale = lerp(1.0, 0.22, compact);

        let flash = [0.10, 0.34, 0.58]
            .iter()
            .map(|&center| (1.0 - ((w - center) / 0.08).abs()).clamp(0.0, 1.0))
            .fold(0.0_f64, f64::max);
        let (ss, cs) = (w * 1.2).sin_cos();

        const CELLS: usize = 8;
        for (k, extra) in pose.extras.iter_mut().take(CELLS).enumerate() {
            let sx = if matches!(k, 0 | 1 | 6 | 7) {
                1.0
            } else {
                -1.0
            };
            let sy = if matches!(k, 0 | 1 | 2 | 3) {
                -1.0
            } else {
                1.0
            };
            let theta = (k as f64 + 0.5) * (TAU / CELLS as f64);
            let ox = 3.2 * theta.cos();
            let oy = -3.2 * theta.sin();

            let x1 = sx * 1.9 * s0;
            let y1 = 0.0;
            let x2 = lerp(x1, sx * 2.1, s1);
            let y2 = lerp(y1, sy * 2.1, s1);
            let lx = lerp(x2, ox, s2) * scale;
            let ly = lerp(y2, oy, s2) * scale;
            *extra = ExtraDot {
                x: CX + lx * cs - ly * ss,
                y: CY + lx * ss + ly * cs,
                z: 1.4 + 0.4 * sx * sy,
                glow: 0.4 + flash * 1.5 + compact * 0.5,
                zygote: 0.0,
                active: 1.0,
                escaping: false,
            };
        }
    } else {
        let p = smoothstep((u - 0.86) / 0.14);
        pose.gonidia[3] = GonidiumState {
            x: lerp(CX, seed_home.x, p),
            y: lerp(CY, seed_home.y, p),
            z: lerp(2.6, seed_home.z, p),
            glow: (1.0 - p) * 1.4,
            visible: 1.0,
        };
    }
}

fn eval_dormancy(pose: &mut VolvoxPose, t: f64, u: f64) {
    const DORMANT_OFFSET: f64 = 0.60;
    const DORMANT_BASE_GLOW: f64 = 0.80;

    if u < 0.28 {
        let p = smoothstep(u / 0.28);
        let fade_in = smoothstep(p * 4.0);
        pose.membrane_dim = p * 0.9;
        for (i, c) in pose.colonies.iter_mut().enumerate() {
            let ox = if i % 2 == 0 {
                DORMANT_OFFSET
            } else {
                -DORMANT_OFFSET
            };
            let oy = if i < 2 {
                -DORMANT_OFFSET
            } else {
                DORMANT_OFFSET
            };
            c.x = lerp(c.x, CX + ox, p);
            c.y = lerp(c.y, CY + oy, p);
            c.z = lerp(c.z, 2.0, p);
            c.zygote = smoothstep((p - 0.45) / 0.55);
            c.glow = lerp(c.glow, DORMANT_BASE_GLOW, p);
        }
        for (i, g) in pose.gonidia.iter_mut().enumerate() {
            let stagger = i as f64 * 0.12;
            let gp = smoothstep((p - stagger) / (1.0 - stagger));
            let wiggle = 0.6 * (t * 8.0 + i as f64 * 2.0).sin() * fade_in * (1.0 - gp);
            g.x = lerp(g.x, CX, gp) + wiggle;
            g.y = lerp(g.y, CY, gp);
            g.glow = 1.4 * fade_in * (1.0 - gp);
            g.visible = 1.0 - smoothstep((gp - 0.75) / 0.25);
        }
    } else if u < 0.74 {
        let w = (u - 0.28) / 0.46;
        // Full cosine cycles start and end at 0.0 so both boundaries match `DORMANT_OFFSET`.
        let breathe = 0.5 - 0.5 * (w * TAU * 2.0).cos();
        pose.membrane_dim = 0.9;
        for (i, c) in pose.colonies.iter_mut().enumerate() {
            let ox = if i % 2 == 0 {
                DORMANT_OFFSET
            } else {
                -DORMANT_OFFSET
            };
            let oy = if i < 2 {
                -DORMANT_OFFSET
            } else {
                DORMANT_OFFSET
            };
            let scale = 1.0 + 0.55 * breathe;
            c.x = CX + ox * scale;
            c.y = CY + oy * scale;
            c.z = 2.0;
            c.size = 1.0;
            c.zygote = 1.0;
            c.glow = DORMANT_BASE_GLOW + 1.0 * breathe;
        }
        for g in &mut pose.gonidia {
            g.visible = 0.0;
        }
        // Thick carotenoid-coated zygospore wall pulsing softly around the resting core.
        let wall_alpha = (w * PI).sin();
        let wall_r = 2.0 + 0.55 * breathe;
        for (i, extra) in pose.extras.iter_mut().take(4).enumerate() {
            let a = i as f64 * FRAC_PI_2;
            *extra = ExtraDot {
                x: CX + wall_r * a.cos(),
                y: CY + wall_r * a.sin(),
                z: 1.8,
                glow: 0.35 + 0.45 * breathe,
                zygote: 1.0,
                active: wall_alpha,
                escaping: false,
            };
        }
    } else {
        let p = smoothstep((u - 0.74) / 0.26);
        pose.membrane_dim = (1.0 - p) * 0.9;
        for (i, c) in pose.colonies.iter_mut().enumerate() {
            let rest_x = c.x;
            let rest_y = c.y;
            let rest_z = c.z;
            let rest_glow = c.glow;
            let ox = if i % 2 == 0 {
                DORMANT_OFFSET
            } else {
                -DORMANT_OFFSET
            };
            let oy = if i < 2 {
                -DORMANT_OFFSET
            } else {
                DORMANT_OFFSET
            };
            c.x = lerp(CX + ox, rest_x, p);
            c.y = lerp(CY + oy, rest_y, p);
            c.z = lerp(2.0, rest_z, p);
            c.zygote = 1.0 - smoothstep(p / 0.55);
            c.glow = lerp(DORMANT_BASE_GLOW, rest_glow, p);
        }
        for g in &mut pose.gonidia {
            g.visible = smoothstep((p - 0.35) / 0.65);
            g.glow = (1.0 - p) * 1.2 * g.visible;
        }
    }
}

/// Evaluates `mode` at `t` (seconds) and normalized narrative progress `u` (`0.0..=1.0`).
fn eval_behavior(mode: LogoBehavior, t: f64, u: f64) -> VolvoxPose {
    let mut pose = rest_pose(t);
    match mode {
        LogoBehavior::Rolling => eval_rolling(&mut pose, t),
        LogoBehavior::Photosynthesis => eval_photosynthesis(&mut pose, t),
        LogoBehavior::Swimming => eval_swimming(&mut pose, t),
        LogoBehavior::Phototaxis => eval_phototaxis(&mut pose, t),
        LogoBehavior::Birth => eval_birth(&mut pose, u),
        LogoBehavior::Fertilization => eval_fertilization(&mut pose, u),
        LogoBehavior::Inversion => eval_inversion(&mut pose, u),
        LogoBehavior::Cleavage => eval_cleavage(&mut pose, u),
        LogoBehavior::Dormancy => eval_dormancy(&mut pose, t, u),
    }
    pose
}

fn eval_segment_pose(
    mode: LogoBehavior,
    seg: u64,
    seed: u64,
    local_s: f64,
    global_t: f64,
) -> VolvoxPose {
    let variant = SegmentVariant::for_segment(seg, seed);
    let pose = if mode.is_narrative() {
        let seg_s = SEGMENT_MS as f64 / 1000.0;
        let u = (local_s / seg_s).clamp(0.0, 1.0);
        eval_behavior(mode, global_t, u)
    } else {
        let t = global_t * variant.speed + variant.phase;
        eval_behavior(mode, t, 0.0)
    };
    apply_mirror(pose, variant.mirror_x, variant.mirror_y)
}

fn blend_poses(a: VolvoxPose, b: VolvoxPose, alpha: f64) -> VolvoxPose {
    let mut colonies = a.colonies;
    for (out, (ca, cb)) in colonies
        .iter_mut()
        .zip(a.colonies.iter().zip(b.colonies.iter()))
    {
        *out = ColonyState {
            x: lerp(ca.x, cb.x, alpha),
            y: lerp(ca.y, cb.y, alpha),
            z: lerp(ca.z, cb.z, alpha),
            size: lerp(ca.size, cb.size, alpha),
            glow: lerp(ca.glow, cb.glow, alpha),
            zygote: lerp(ca.zygote, cb.zygote, alpha),
            escaping: if alpha < 0.5 {
                ca.escaping
            } else {
                cb.escaping
            },
        };
    }

    let mut gonidia = a.gonidia;
    for (out, (ga, gb)) in gonidia
        .iter_mut()
        .zip(a.gonidia.iter().zip(b.gonidia.iter()))
    {
        *out = GonidiumState {
            x: lerp(ga.x, gb.x, alpha),
            y: lerp(ga.y, gb.y, alpha),
            z: lerp(ga.z, gb.z, alpha),
            glow: lerp(ga.glow, gb.glow, alpha),
            visible: lerp(ga.visible, gb.visible, alpha),
        };
    }

    let mut extras = [ExtraDot::INACTIVE; MAX_EXTRAS];
    for (out, (ea, eb)) in extras.iter_mut().zip(a.extras.iter().zip(b.extras.iter())) {
        *out = match (ea.active > 0.0, eb.active > 0.0) {
            (true, true) => ExtraDot {
                x: lerp(ea.x, eb.x, alpha),
                y: lerp(ea.y, eb.y, alpha),
                z: lerp(ea.z, eb.z, alpha),
                glow: lerp(ea.glow, eb.glow, alpha),
                zygote: lerp(ea.zygote, eb.zygote, alpha),
                active: lerp(ea.active, eb.active, alpha),
                escaping: if alpha < 0.5 {
                    ea.escaping
                } else {
                    eb.escaping
                },
            },
            (true, false) => ExtraDot {
                active: ea.active * (1.0 - alpha),
                ..*ea
            },
            (false, true) => ExtraDot {
                active: eb.active * alpha,
                ..*eb
            },
            (false, false) => ExtraDot::INACTIVE,
        };
    }

    let pore_open = lerp(a.pore_open, b.pore_open, alpha);
    let pore_angle = if a.pore_open > 1e-3 && b.pore_open > 1e-3 {
        lerp_angle(a.pore_angle, b.pore_angle, alpha)
    } else if b.pore_open > a.pore_open {
        b.pore_angle
    } else {
        a.pore_angle
    };
    let membrane_weights = (
        lerp(a.membrane_weights.0, b.membrane_weights.0, alpha),
        lerp(a.membrane_weights.1, b.membrane_weights.1, alpha),
        lerp(a.membrane_weights.2, b.membrane_weights.2, alpha),
        lerp(a.membrane_weights.3, b.membrane_weights.3, alpha),
    );
    let beacon_angle = if a.membrane_weights.2 > 1e-3 && b.membrane_weights.2 > 1e-3 {
        lerp_angle(a.beacon_angle, b.beacon_angle, alpha)
    } else if b.membrane_weights.2 > a.membrane_weights.2 {
        b.beacon_angle
    } else {
        a.beacon_angle
    };
    let wave_dir = if b.membrane_weights.3 > a.membrane_weights.3 {
        b.wave_dir
    } else {
        a.wave_dir
    };
    VolvoxPose {
        colonies,
        gonidia,
        extras,
        pore_angle,
        pore_open,
        beacon_angle,
        sun_y: lerp(a.sun_y, b.sun_y, alpha),
        wave_dir,
        membrane_weights,
        membrane_dim: lerp(a.membrane_dim, b.membrane_dim, alpha),
    }
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let k = t.clamp(0.0, 1.0);
    let ch = |u: u8, v: u8| (f64::from(u) + (f64::from(v) - f64::from(u)) * k).round() as u8;
    (ch(a.0, b.0), ch(a.1, b.1), ch(a.2, b.2))
}

fn colony_style(idx: Option<usize>, z: f64, glow: f64, zygote: f64) -> LogoStyle {
    if zygote > 0.5 {
        if glow > 1.0 {
            ZYGOTE
        } else {
            ZYGOTE_DEEP
        }
    } else if idx == Some(3) {
        let w = smoothstep((z + glow * 1.2 + 1.5) / 4.5);
        let a = COLONY_GOLD.rgb.unwrap_or((0xB5, 0x85, 0x1E));
        let b = COLONY_ROSE.rgb.unwrap_or((0xC4, 0x6A, 0x7E));
        let (r, g, b) = lerp_rgb(a, b, w);
        LogoStyle::rgb_bold(r, g, b)
    } else {
        let score = z + glow * 1.4;
        if score > 1.25 {
            COLONY_LIME
        } else if score > -1.35 {
            COLONY_EMERALD
        } else {
            COLONY_DEEP
        }
    }
}

fn rasterize_pose(pose: &VolvoxPose, t: f64) -> Vec<Vec<OwnedLogoSpan>> {
    let mut bits = [[0u8; LOGO_WIDTH]; LOGO_HEIGHT];
    let mut cell_style = [[PLAIN; LOGO_WIDTH]; LOGO_HEIGHT];
    let mut cell_prio = [[-100.0_f64; LOGO_WIDTH]; LOGO_HEIGHT];
    let mut is_closed_membrane = [[false; LOGO_WIDTH]; LOGO_HEIGHT];

    // 1. Outer membrane from precomputed `membrane_cells()`, with blended lighting & optional pore.
    let (w_perim, w_sun, w_beacon, w_wave) = pose.membrane_weights;
    for mc in membrane_cells() {
        let pore_diff = angle_chord(mc.angle, pose.pore_angle);
        if pose.pore_open > 0.30 && pore_diff < 0.30 * pose.pore_open {
            continue;
        }

        bits[mc.row][mc.col] = mc.bits;
        is_closed_membrane[mc.row][mc.col] = true;

        let perim_val = (mc.angle - t * 1.4).cos();
        let sun_val = 1.0 - ((mc.cell_y - pose.sun_y).abs() / 6.0).min(2.0);
        let beacon_val = (mc.angle - pose.beacon_angle).cos();
        let wave_val = ((mc.cell_y - CY) * 0.65 * pose.wave_dir - t * 4.5).sin();
        let lum =
            (w_perim * perim_val + w_sun * sun_val + w_beacon * beacon_val + w_wave * wave_val)
                - pose.membrane_dim * 1.1;

        cell_style[mc.row][mc.col] = if pose.membrane_dim < 0.5
            && ((w_beacon > 0.5 && beacon_val > 0.82) || (w_wave > 0.5 && wave_val > 0.88))
        {
            COLONY_LIME
        } else if lum > 0.42 {
            MEMBRANE_TOP
        } else if lum > -0.35 {
            MEMBRANE
        } else {
            MEMBRANE_BOTTOM
        };
        cell_prio[mc.row][mc.col] = 100.0;
    }

    let mut plot_dot = |gx: isize, gy: isize, depth: f64, style: LogoStyle, escaping: bool| {
        if gx < 0 || gy < 0 || gx >= DOT_W as isize || gy >= DOT_H as isize {
            return;
        }
        let ux = gx as usize;
        let uy = gy as usize;
        let dist = (ux as f64 - CX).hypot(uy as f64 - CY);
        let max_r = if escaping {
            ESCAPE_MAX_R
        } else {
            INTERIOR_MAX_R
        };
        if dist > max_r {
            return;
        }
        let col = ux / 2;
        let row = uy / 4;
        // Never overwrite closed membrane cells; escaping colonies only pass through open pores.
        if is_closed_membrane[row][col] {
            return;
        }
        bits[row][col] |= BRAILLE_BIT[ux % 2][uy % 4];
        if depth > cell_prio[row][col] {
            cell_prio[row][col] = depth;
            cell_style[row][col] = style;
        }
    };

    // 2. Daughter colonies.
    for (idx, col_st) in pose.colonies.iter().enumerate() {
        if col_st.size <= 0.1 {
            continue;
        }
        let style = colony_style(Some(idx), col_st.z, col_st.glow, col_st.zygote);
        if col_st.size >= 0.55 {
            let bx = (col_st.x - 0.5).round() as isize;
            let by = (col_st.y - 0.5).round() as isize;
            for dy in 0..2 {
                for dx in 0..2 {
                    plot_dot(bx + dx, by + dy, col_st.z + 10.0, style, col_st.escaping);
                }
            }
        } else {
            let bx = col_st.x.round() as isize;
            let by = col_st.y.round() as isize;
            plot_dot(bx, by, col_st.z + 10.0, style, col_st.escaping);
        }
    }

    // 3. Gonidia.
    for g in &pose.gonidia {
        if g.visible <= 0.15 {
            continue;
        }
        let style = if g.z + g.glow > 2.0 {
            COLONY_LIME
        } else {
            GONIDIUM
        };
        plot_dot(
            g.x.round() as isize,
            g.y.round() as isize,
            g.z,
            style,
            false,
        );
    }

    // 4. Transient dots (O2 bubbles, gamete packet, embryo ring, cleavage cells, zygospore wall).
    for e in &pose.extras {
        if e.active <= 0.15 {
            continue;
        }
        let style = colony_style(None, e.z, e.glow, e.zygote);
        plot_dot(
            e.x.round() as isize,
            e.y.round() as isize,
            e.z + 15.0,
            style,
            e.escaping,
        );
    }

    // 5. Merge adjacent cells with identical styles into compact spans.
    let mut out = Vec::with_capacity(LOGO_HEIGHT);
    for r in 0..LOGO_HEIGHT {
        let mut row_spans: Vec<OwnedLogoSpan> = Vec::new();
        for c in 0..LOGO_WIDTH {
            let ch = if bits[r][c] == 0 {
                ' '
            } else {
                char::from_u32(BRAILLE_BASE + u32::from(bits[r][c])).unwrap_or(' ')
            };
            let style = if bits[r][c] == 0 {
                PLAIN
            } else {
                cell_style[r][c]
            };
            if let Some(last) = row_spans.last_mut().filter(|s| s.style == style) {
                last.text.push(ch);
            } else {
                row_spans.push(OwnedLogoSpan {
                    text: ch.to_string(),
                    style,
                });
            }
        }
        out.push(row_spans);
    }
    out
}

/// Returns the currently active behavior in the auto-transition sequence.
#[allow(dead_code)]
pub fn current_auto_behavior(elapsed_ms: u128) -> LogoBehavior {
    let seg = (elapsed_ms / SEGMENT_MS) as u64;
    behavior_for_segment(seg, session_seed())
}

/// Renders a single specific Volvox behavior at `elapsed_ms`.
#[allow(dead_code)]
pub fn render_behavior_logo(behavior: LogoBehavior, elapsed_ms: u128) -> Vec<Vec<OwnedLogoSpan>> {
    let t = (elapsed_ms as f64) / 1000.0;
    let u = ((elapsed_ms % SEGMENT_MS) as f64) / (SEGMENT_MS as f64);
    let pose = eval_behavior(behavior, t, u);
    rasterize_pose(&pose, t)
}

fn render_animated_logo_with_seed(elapsed_ms: u128, seed: u64) -> Vec<Vec<OwnedLogoSpan>> {
    let t = (elapsed_ms as f64) / 1000.0;
    let seg = (elapsed_ms / SEGMENT_MS) as u64;
    let local_ms = elapsed_ms % SEGMENT_MS;
    let local_s = (local_ms as f64) / 1000.0;
    let cur_mode = behavior_for_segment(seg, seed);
    let cur_pose = eval_segment_pose(cur_mode, seg, seed, local_s, t);
    let pose = if seg > 0 && local_ms < BLEND_MS {
        let prev_mode = behavior_for_segment(seg - 1, seed);
        let prev_local_s = (SEGMENT_MS + local_ms) as f64 / 1000.0;
        let prev_pose = eval_segment_pose(prev_mode, seg - 1, seed, prev_local_s, t);
        let alpha = smoothstep((local_ms as f64) / (BLEND_MS as f64));
        blend_poses(prev_pose, cur_pose, alpha)
    } else {
        cur_pose
    };
    rasterize_pose(&pose, t)
}

/// Renders the living Volvox logo with smooth random transitions across all 9 behaviors.
pub fn render_animated_logo(elapsed_ms: u128) -> Vec<Vec<OwnedLogoSpan>> {
    render_animated_logo_with_seed(elapsed_ms, session_seed())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_width(row: &[OwnedLogoSpan]) -> usize {
        row.iter().map(|s| s.text.chars().count()).sum()
    }

    fn relative_luminance((r, g, b): (u8, u8, u8)) -> f64 {
        let ch = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
    }

    fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn palette_meets_non_text_contrast_on_light_and_dark_backgrounds() {
        let palette = [
            ("MEMBRANE_TOP", MEMBRANE_TOP),
            ("MEMBRANE", MEMBRANE),
            ("MEMBRANE_BOTTOM", MEMBRANE_BOTTOM),
            ("COLONY_LIME", COLONY_LIME),
            ("COLONY_EMERALD", COLONY_EMERALD),
            ("COLONY_DEEP", COLONY_DEEP),
            ("COLONY_GOLD", COLONY_GOLD),
            ("COLONY_ROSE", COLONY_ROSE),
            ("GONIDIUM", GONIDIUM),
            ("ZYGOTE", ZYGOTE),
            ("ZYGOTE_DEEP", ZYGOTE_DEEP),
        ];
        for (name, style) in palette {
            let rgb = style.rgb.expect("palette color must have RGB");
            let on_white = contrast(rgb, (0xFF, 0xFF, 0xFF));
            let on_dark = contrast(rgb, (0x1E, 0x1E, 0x1E));
            assert!(
                on_white >= 3.0,
                "{name} contrast on white is {on_white:.2} (< 3.0)"
            );
            assert!(
                on_dark >= 3.0,
                "{name} contrast on #1E1E1E is {on_dark:.2} (< 3.0)"
            );
        }
    }

    #[test]
    fn shuffle_bag_never_repeats_adjacent_and_covers_all_behaviors() {
        for seed in [1u64, 42, 0xDEAD_BEEF, u64::MAX - 7] {
            let mut prev = behavior_for_segment(0, seed);
            for seg in 1..200 {
                let cur = behavior_for_segment(seg, seed);
                assert_ne!(
                    cur, prev,
                    "segment {seg} repeated {:?} for seed {seed}",
                    cur
                );
                prev = cur;
            }
            let n = ALL_BEHAVIORS.len() as u64;
            let mut seen = [false; ALL_BEHAVIORS.len()];
            for seg in 0..n {
                let b = behavior_for_segment(seg, seed);
                let idx = ALL_BEHAVIORS.iter().position(|&x| x == b).unwrap();
                seen[idx] = true;
            }
            assert!(seen.iter().all(|&s| s));
        }
    }

    #[test]
    fn every_behavior_renders_fixed_dimensions_and_animates() {
        for &b in &ALL_BEHAVIORS {
            let f0 = render_behavior_logo(b, 0);
            let f1 = render_behavior_logo(b, 600);
            assert_eq!(f0.len(), LOGO_HEIGHT);
            assert_eq!(f1.len(), LOGO_HEIGHT);
            for row in f0.iter().chain(f1.iter()) {
                assert_eq!(row_width(row), LOGO_WIDTH);
            }
            assert_ne!(f0, f1, "{b:?} produced identical frames at 0ms and 600ms");
        }
    }

    #[test]
    fn animated_logo_preserves_dimensions_across_transitions() {
        for seed in [1u64, 42, 0x564F_4C56_4F58] {
            for ms in (0..SEGMENT_MS * 12).step_by(240) {
                let frame = render_animated_logo_with_seed(ms, seed);
                assert_eq!(frame.len(), LOGO_HEIGHT);
                for row in &frame {
                    assert_eq!(row_width(row), LOGO_WIDTH);
                }
            }
        }
    }

    #[test]
    fn birth_exits_through_open_pore_into_corner_cell() {
        let ms = (SEGMENT_MS as f64 * 0.65) as u128;
        let frame = render_behavior_logo(LogoBehavior::Birth, ms);
        let row0: String = frame[0].iter().map(|s| s.text.as_str()).collect();
        let last_ch = row0.chars().last().unwrap();
        assert_ne!(
            last_ch, ' ',
            "expected escaping colony in top-right corner, got '{row0}'"
        );
    }

    #[test]
    fn fertilization_enters_through_corner_pore_and_flashes_zygote() {
        let entry_ms = (SEGMENT_MS as f64 * 0.08) as u128;
        let entry_frame = render_behavior_logo(LogoBehavior::Fertilization, entry_ms);
        let row0: String = entry_frame[0].iter().map(|s| s.text.as_str()).collect();
        let last_ch = row0.chars().last().unwrap();
        assert_ne!(
            last_ch, ' ',
            "expected incoming gamete packet in top-right corner, got '{row0}'"
        );

        let fusion_ms = (SEGMENT_MS as f64 * 0.66) as u128;
        let fusion_frame = render_behavior_logo(LogoBehavior::Fertilization, fusion_ms);
        let has_zygote = fusion_frame
            .iter()
            .flatten()
            .any(|s| s.style == ZYGOTE || s.style == ZYGOTE_DEEP);
        assert!(has_zygote, "expected carotenoid zygote flash during fusion");
    }

    #[test]
    fn inversion_color_everts_from_deep_to_lime() {
        let before_pose = eval_behavior(LogoBehavior::Inversion, 1.0, 0.28);
        let after_pose = eval_behavior(LogoBehavior::Inversion, 1.0, 0.72);
        let before_styles: Vec<_> = before_pose
            .extras
            .iter()
            .filter(|e| e.active > 0.15)
            .map(|e| colony_style(None, e.z, e.glow, e.zygote))
            .collect();
        let after_styles: Vec<_> = after_pose
            .extras
            .iter()
            .filter(|e| e.active > 0.15)
            .map(|e| colony_style(None, e.z, e.glow, e.zygote))
            .collect();
        assert!(before_styles.iter().all(|&s| s == COLONY_DEEP));
        assert!(after_styles.iter().all(|&s| s == COLONY_LIME));
    }

    #[test]
    fn narrative_behaviors_match_rest_pose_at_endpoints_and_dormancy_is_continuous() {
        let rest = rest_pose(1.25);
        for b in [
            LogoBehavior::Birth,
            LogoBehavior::Fertilization,
            LogoBehavior::Inversion,
            LogoBehavior::Cleavage,
            LogoBehavior::Dormancy,
        ] {
            for u in [0.0, 1.0] {
                let pose = eval_behavior(b, 1.25, u);
                for (c, rc) in pose.colonies.iter().zip(rest.colonies.iter()) {
                    assert!((c.x - rc.x).abs() < 1e-6, "{b:?} u={u} colony x mismatch");
                    assert!((c.y - rc.y).abs() < 1e-6, "{b:?} u={u} colony y mismatch");
                    assert!(
                        (c.glow - rc.glow).abs() < 1e-6,
                        "{b:?} u={u} colony glow mismatch"
                    );
                }
                for (g, rg) in pose.gonidia.iter().zip(rest.gonidia.iter()) {
                    assert!((g.x - rg.x).abs() < 1e-6, "{b:?} u={u} gonidium x mismatch");
                    assert!((g.y - rg.y).abs() < 1e-6, "{b:?} u={u} gonidium y mismatch");
                    assert!(
                        (g.glow - rg.glow).abs() < 1e-6,
                        "{b:?} u={u} gonidium glow mismatch"
                    );
                }
            }
        }

        // Check Dormancy internal phase boundaries (u = 0.28 and u = 0.74) have no jumps.
        let eps = 1e-4;
        for boundary in [0.28, 0.74] {
            let before = eval_behavior(LogoBehavior::Dormancy, 2.0, boundary - eps);
            let after = eval_behavior(LogoBehavior::Dormancy, 2.0, boundary + eps);
            for (cb, ca) in before.colonies.iter().zip(after.colonies.iter()) {
                assert!(
                    (cb.x - ca.x).abs() < 0.02 && (cb.y - ca.y).abs() < 0.02,
                    "Dormancy colony jumped across u={boundary}"
                );
                assert!(
                    (cb.glow - ca.glow).abs() < 0.05,
                    "Dormancy glow jumped across u={boundary}"
                );
            }
        }
    }

    #[test]
    fn blend_poses_interpolates_beacon_angle_smoothly_along_shortest_arc() {
        let mut a = rest_pose(0.0);
        a.membrane_weights = (0.0, 0.0, 1.0, 0.0);
        a.beacon_angle = PI - 0.2;

        let mut b = rest_pose(0.0);
        b.membrane_weights = (0.3, 0.0, 0.7, 0.0);
        b.beacon_angle = -PI + 0.2;

        let mid = blend_poses(a, b, 0.5);
        // Shortest arc across +/-PI passes through PI (chord distance ~0 from PI).
        assert!(angle_chord(mid.beacon_angle, PI) < 1e-6);
    }
}
