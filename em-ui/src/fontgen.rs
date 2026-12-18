//! Build-time font generator (host only, feature `fontgen`): rasterises TrueType outlines with
//! fontdue into the `.emf` tables the firmware embeds. Never part of a firmware build.

use std::path::Path;
use std::string::String;
use std::vec::Vec;

use crate::font::{ENTRY_LEN, HEADER_LEN, MAGIC};

/// One generated face.
pub struct Spec {
    /// Output file name inside `fonts/gen/`.
    pub out: &'static str,
    /// Source file name inside `fonts/src/`.
    pub src: &'static str,
    /// Pixel size.
    pub px: f32,
}

/// Every face the UI uses.
pub const SPECS: &[Spec] = &[
    Spec {
        out: "inter-r12.emf",
        src: "Inter-Regular.ttf",
        px: 12.0,
    },
    Spec {
        out: "inter-r14.emf",
        src: "Inter-Regular.ttf",
        px: 14.0,
    },
    Spec {
        out: "inter-r18.emf",
        src: "Inter-Regular.ttf",
        px: 18.0,
    },
    Spec {
        out: "inter-b14.emf",
        src: "Inter-Bold.ttf",
        px: 14.0,
    },
    Spec {
        out: "inter-b18.emf",
        src: "Inter-Bold.ttf",
        px: 18.0,
    },
    Spec {
        out: "mono-r10.emf",
        src: "JetBrainsMono-Regular.ttf",
        px: 10.0,
    },
];

/// Code points in the tables: ASCII, Latin-1 and Latin Extended-A, ellipsis, bullet, arrows.
fn code_points() -> Vec<u16> {
    let mut v: Vec<u16> = (0x20..=0x7E).collect();
    v.extend(0xA0..=0x17F);
    v.extend([0x2022, 0x2026, 0x2190, 0x2191, 0x2192, 0x2193]);
    v
}

/// Mild coverage boost: light text on a dark ground looks thin with plain linear coverage.
fn boost(a: u8) -> u8 {
    let x = a as f32 / 255.0;
    (x.powf(0.8) * 255.0 + 0.5) as u8
}

/// Renders one face to `.emf` bytes.
pub fn generate(ttf: &[u8], px: f32) -> Result<Vec<u8>, String> {
    let font =
        fontdue::Font::from_bytes(ttf, fontdue::FontSettings::default()).map_err(String::from)?;
    let lm = font
        .horizontal_line_metrics(px)
        .ok_or_else(|| String::from("font has no horizontal metrics"))?;
    let ascent = lm.ascent.round().clamp(0.0, 255.0) as u8;
    let descent = (-lm.descent).round().clamp(0.0, 255.0) as u8;
    let line = lm.new_line_size.round().clamp(0.0, 255.0) as u8;

    let mut index: Vec<[u8; ENTRY_LEN]> = Vec::new();
    let mut blob: Vec<u8> = Vec::new();
    for cp in code_points() {
        let Some(ch) = char::from_u32(cp as u32) else {
            continue;
        };
        if font.lookup_glyph_index(ch) == 0 {
            continue;
        }
        let (m, cov) = font.rasterize(ch, px);
        if m.width > 255 || m.height > 255 {
            return Err(std::format!("glyph U+{cp:04X} too large"));
        }
        let off = u16::try_from(blob.len()).map_err(|_| String::from("bitmap blob over 64 KiB"))?;
        let stride = m.width.div_ceil(2);
        for row in 0..m.height {
            for bx in 0..stride {
                let px_at = |x: usize| -> u8 {
                    if x < m.width {
                        let a = boost(cov[row * m.width + x]);
                        ((a as u32 * 15 + 127) / 255) as u8
                    } else {
                        0
                    }
                };
                blob.push(px_at(bx * 2) << 4 | px_at(bx * 2 + 1));
            }
        }
        let adv = (m.advance_width * 16.0).round().clamp(0.0, 65535.0) as u16;
        let top = (m.ymin + m.height as i32).clamp(-128, 127) as i8;
        let left = m.xmin.clamp(-128, 127) as i8;
        let mut e = [0u8; ENTRY_LEN];
        e[0..2].copy_from_slice(&cp.to_le_bytes());
        e[2..4].copy_from_slice(&adv.to_le_bytes());
        e[4] = left as u8;
        e[5] = top as u8;
        e[6] = m.width as u8;
        e[7] = m.height as u8;
        e[8..10].copy_from_slice(&off.to_le_bytes());
        index.push(e);
    }
    let blob_len =
        u16::try_from(blob.len()).map_err(|_| String::from("bitmap blob over 64 KiB"))?;
    let mut out = Vec::with_capacity(HEADER_LEN + index.len() * ENTRY_LEN + blob.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&[px as u8, ascent, descent, line]);
    out.extend_from_slice(&(index.len() as u16).to_le_bytes());
    out.extend_from_slice(&blob_len.to_le_bytes());
    for e in &index {
        out.extend_from_slice(e);
    }
    out.extend_from_slice(&blob);
    Ok(out)
}

/// Renders every face from `src_dir` (the TrueType files) and returns `(file name, bytes)`.
pub fn generate_all(src_dir: &Path) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let mut out = Vec::new();
    for s in SPECS {
        let path = src_dir.join(s.src);
        let ttf = std::fs::read(&path).map_err(|e| std::format!("{}: {e}", path.display()))?;
        out.push((s.out, generate(&ttf, s.px)?));
    }
    Ok(out)
}

/// Directory holding the TrueType sources.
pub fn src_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fonts/src")
}

/// Directory holding the checked-in tables.
pub fn gen_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fonts/gen")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::Font;

    #[test]
    fn checked_in_tables_match_a_fresh_run() {
        let fresh = generate_all(&src_dir()).expect("generate");
        assert_eq!(fresh.len(), SPECS.len());
        for (name, bytes) in fresh {
            let path = gen_dir().join(name);
            let on_disk =
                std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                on_disk == bytes,
                "{name} differs from the checked-in file: run `cargo run -p em-ui --features fontgen --bin fontgen`"
            );
            assert_eq!(Font::new(&bytes).validate(), Ok(()), "{name}");
        }
    }
}
