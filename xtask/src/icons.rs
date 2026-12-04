//! Generates transparent-background app icons for Linux (PNG/SVG), Windows (ICO),
//! and macOS (ICNS) directly from `src/tui/logo.rs` so the TUI logo remains the
//! single source of truth.

#[allow(dead_code)]
#[path = "../../src/tui/logo.rs"]
mod logo;

use flate2::{write::ZlibEncoder, Compression};
use std::fs;
use std::io::Write;
use std::path::Path;

const BRAILLE_BASE: u32 = 0x2800;
const BRAILLE_END: u32 = 0x28FF;

/// Standard Unicode Braille 2x4 dot layout: (bit_mask, dx, dy).
const BRAILLE_DOTS: [(u32, usize, usize); 8] = [
    (0x01, 0, 0),
    (0x02, 0, 1),
    (0x04, 0, 2),
    (0x40, 0, 3),
    (0x08, 1, 0),
    (0x10, 1, 1),
    (0x20, 1, 2),
    (0x80, 1, 3),
];

#[derive(Clone, Copy, Debug)]
struct Dot {
    gx: usize,
    gy: usize,
    rgb: (u8, u8, u8),
    bold: bool,
}

struct DotGrid {
    dots: Vec<Dot>,
    min_x: usize,
    max_x: usize,
    min_y: usize,
    max_y: usize,
}

fn extract_dots() -> DotGrid {
    let mut dots = Vec::new();
    for (row_idx, row) in logo::LOGO_ROWS.iter().enumerate() {
        let mut col_idx = 0usize;
        for span in *row {
            let rgb = span.style.rgb.unwrap_or((0x2E, 0x9E, 0x62));
            for ch in span.text.chars() {
                let cp = ch as u32;
                if (BRAILLE_BASE..=BRAILLE_END).contains(&cp) {
                    let bits = cp - BRAILLE_BASE;
                    for (mask, dx, dy) in BRAILLE_DOTS {
                        if (bits & mask) != 0 {
                            dots.push(Dot {
                                gx: col_idx * 2 + dx,
                                gy: row_idx * 4 + dy,
                                rgb,
                                bold: span.style.bold,
                            });
                        }
                    }
                }
                col_idx += 1;
            }
        }
    }

    let min_x = dots.iter().map(|d| d.gx).min().unwrap_or(0);
    let max_x = dots.iter().map(|d| d.gx).max().unwrap_or(0);
    let min_y = dots.iter().map(|d| d.gy).min().unwrap_or(0);
    let max_y = dots.iter().map(|d| d.gy).max().unwrap_or(0);

    DotGrid {
        dots,
        min_x,
        max_x,
        min_y,
        max_y,
    }
}

fn dot_layout(grid: &DotGrid, size: f64) -> (f64, f64, f64) {
    let span_x = (grid.max_x.saturating_sub(grid.min_x) + 1) as f64;
    let span_y = (grid.max_y.saturating_sub(grid.min_y) + 1) as f64;
    let max_span = span_x.max(span_y).max(1.0);
    // Leave a comfortable ~8% transparent padding around the icon.
    let drawable = size * 0.84;
    let cell = drawable / max_span;
    let offset_x = (size - span_x * cell) * 0.5;
    let offset_y = (size - span_y * cell) * 0.5;
    (cell, offset_x, offset_y)
}

fn render_svg(grid: &DotGrid, size: u32) -> String {
    let fsize = f64::from(size);
    let (cell, offset_x, offset_y) = dot_layout(grid, fsize);
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" width=\"{size}\" height=\"{size}\">\n"
    );
    for d in &grid.dots {
        let cx = offset_x + ((d.gx - grid.min_x) as f64 + 0.5) * cell;
        let cy = offset_y + ((d.gy - grid.min_y) as f64 + 0.5) * cell;
        let r = cell * if d.bold { 0.44 } else { 0.37 };
        let (cr, cg, cb) = d.rgb;
        out.push_str(&format!(
            "  <circle cx=\"{cx:.2}\" cy=\"{cy:.2}\" r=\"{r:.2}\" fill=\"#{cr:02X}{cg:02X}{cb:02X}\"/>\n"
        ));
    }
    out.push_str("</svg>\n");
    out
}

/// Rasterizes the dot grid onto a transparent RGBA buffer using smooth SDF anti-aliasing.
fn render_rgba(grid: &DotGrid, size: u32) -> Vec<u8> {
    let s = size as usize;
    let fsize = f64::from(size);
    let (cell, offset_x, offset_y) = dot_layout(grid, fsize);
    // Keep dots clearly visible even at tiny 16x16 icon sizes.
    let min_radius = if size <= 32 { 0.65 } else { 0.0 };

    let mut buf = vec![0u8; s * s * 4];

    for d in &grid.dots {
        let cx = offset_x + ((d.gx - grid.min_x) as f64 + 0.5) * cell;
        let cy = offset_y + ((d.gy - grid.min_y) as f64 + 0.5) * cell;
        let r = (cell * if d.bold { 0.44 } else { 0.37 }).max(min_radius);
        let aa = 0.75_f64.min(r * 0.5).max(0.5);

        let x0 = ((cx - r - aa).floor().max(0.0) as usize).min(s);
        let x1 = ((cx + r + aa).ceil().max(0.0) as usize).min(s);
        let y0 = ((cy - r - aa).floor().max(0.0) as usize).min(s);
        let y1 = ((cy + r + aa).ceil().max(0.0) as usize).min(s);

        let sr = f64::from(d.rgb.0) / 255.0;
        let sg = f64::from(d.rgb.1) / 255.0;
        let sb = f64::from(d.rgb.2) / 255.0;

        for py in y0..y1 {
            let dy = (py as f64 + 0.5) - cy;
            for px in x0..x1 {
                let dx = (px as f64 + 0.5) - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = ((r + aa * 0.5 - dist) / aa).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let idx = (py * s + px) * 4;
                let da = f64::from(buf[idx + 3]) / 255.0;
                let out_a = cov + da * (1.0 - cov);
                if out_a > 0.0 {
                    let dr = f64::from(buf[idx]) / 255.0;
                    let dg = f64::from(buf[idx + 1]) / 255.0;
                    let db = f64::from(buf[idx + 2]) / 255.0;
                    let out_r = (sr * cov + dr * da * (1.0 - cov)) / out_a;
                    let out_g = (sg * cov + dg * da * (1.0 - cov)) / out_a;
                    let out_b = (sb * cov + db * da * (1.0 - cov)) / out_a;
                    buf[idx] = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
                    buf[idx + 1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
                    buf[idx + 2] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
                    buf[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    buf
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn encode_png(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type: RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    push_png_chunk(&mut out, b"IHDR", &ihdr);

    let stride = (width as usize) * 4;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    for y in 0..(height as usize) {
        encoder.write_all(&[0u8]).expect("zlib write filter byte");
        encoder
            .write_all(&rgba[y * stride..(y + 1) * stride])
            .expect("zlib write scanline");
    }
    let idat = encoder.finish().expect("zlib finish");
    push_png_chunk(&mut out, b"IDAT", &idat);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}

/// Encodes a multi-resolution Windows `.ico` file using PNG payloads (Vista+).
fn encode_ico(frames: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = frames.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + u32::from(count) * 16;
    for (size, png) in frames {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in frames {
        out.extend_from_slice(png);
    }
    out
}

/// Encodes a macOS `.icns` container using standard PNG icon types.
fn encode_icns(frames: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let body_len: usize = frames.iter().map(|(_, png)| 8 + png.len()).sum();
    let total_len = (8 + body_len) as u32;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&total_len.to_be_bytes());
    for (tag, png) in frames {
        out.extend_from_slice(tag);
        out.extend_from_slice(&((8 + png.len()) as u32).to_be_bytes());
        out.extend_from_slice(png);
    }
    out
}

pub fn generate_icons(root: &Path, out_dir: &Path) -> Result<(), String> {
    let _ = root;
    let grid = extract_dots();
    if grid.dots.is_empty() {
        return Err("No Braille dots found in src/tui/logo.rs".into());
    }

    fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;

    // 1. Scalable vector SVG (transparent background)
    let svg_path = out_dir.join("volvox.svg");
    fs::write(&svg_path, render_svg(&grid, 512))
        .map_err(|e| format!("failed to write {}: {e}", svg_path.display()))?;

    // Render PNG sizes once and reuse across PNG / ICO / ICNS outputs.
    let render_png = |size: u32| encode_png(&render_rgba(&grid, size), size, size);
    let png_16 = render_png(16);
    let png_32 = render_png(32);
    let png_48 = render_png(48);
    let png_64 = render_png(64);
    let png_128 = render_png(128);
    let png_256 = render_png(256);
    let png_512 = render_png(512);
    let png_1024 = render_png(1024);

    // 2. Linux / general-purpose transparent PNG (512x512)
    let png_path = out_dir.join("volvox.png");
    fs::write(&png_path, &png_512)
        .map_err(|e| format!("failed to write {}: {e}", png_path.display()))?;

    // 3. Windows multi-size transparent ICO
    let ico_path = out_dir.join("volvox.ico");
    let ico_bytes = encode_ico(&[
        (16, png_16.clone()),
        (32, png_32.clone()),
        (48, png_48),
        (64, png_64.clone()),
        (128, png_128.clone()),
        (256, png_256.clone()),
    ]);
    fs::write(&ico_path, ico_bytes)
        .map_err(|e| format!("failed to write {}: {e}", ico_path.display()))?;

    // 4. macOS multi-size transparent ICNS
    let icns_path = out_dir.join("volvox.icns");
    let icns_bytes = encode_icns(&[
        (*b"icp4", png_16),
        (*b"icp5", png_32),
        (*b"icp6", png_64),
        (*b"ic07", png_128),
        (*b"ic08", png_256),
        (*b"ic09", png_512),
        (*b"ic10", png_1024),
    ]);
    fs::write(&icns_path, icns_bytes)
        .map_err(|e| format!("failed to write {}: {e}", icns_path.display()))?;

    println!("Generated icons from src/tui/logo.rs:");
    for path in [&svg_path, &png_path, &ico_path, &icns_path] {
        println!("  - {}", path.display());
    }
    Ok(())
}

pub fn run_cli(root: &Path, args: &[String]) -> i32 {
    let mut out_dir = root.join("assets").join("icons");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => match crate::next_flag_value(args, &mut i, "--out") {
                Ok(val) => out_dir = Path::new(val).to_path_buf(),
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            },
            "--help" | "-h" => {
                println!("Usage: cargo run -q -p xtask -- icons [--out <dir>]");
                return 0;
            }
            other => {
                eprintln!("Unknown icons flag: {other}");
                return 2;
            }
        }
    }

    match generate_icons(root, &out_dir) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_transparent_icon_formats() {
        let grid = extract_dots();
        assert!(!grid.dots.is_empty());

        let rgba = render_rgba(&grid, 64);
        // Corners must stay fully transparent.
        assert_eq!(rgba[3], 0);
        assert_eq!(rgba[(64 * 64 - 1) * 4 + 3], 0);
        // At least some interior pixels must be opaque/visible.
        assert!(rgba.chunks_exact(4).any(|px| px[3] > 200));

        let png = encode_png(&rgba, 64, 64);
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

        let ico = encode_ico(&[(64, png.clone())]);
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 1, 0]);

        let icns = encode_icns(&[(*b"icp6", png)]);
        assert_eq!(&icns[..4], b"icns");
    }
}
