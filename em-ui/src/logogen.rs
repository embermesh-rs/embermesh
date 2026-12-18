//! Build-time logo rasteriser (host only, feature `logogen`): turns the EmberMesh logo PNGs in
//! `assets/logo/png` into the small paletted images ([`crate::logo`]) the boot splash of the
//! COARSE UI draws. Never part of a firmware build.
//!
//! Every step is integer arithmetic, so a fresh run gives the same bytes on every host and a test
//! can compare it with the checked-in files:
//!
//! 1. an exact box filter scales the RGBA source down (premultiplied, so transparent pixels do not
//!    darken the edges) and composites it over the UI background;
//! 2. index 0 is the background colour itself; median cut picks up to 15 more colours from the
//!    remaining pixels, and every pixel takes the nearest palette colour.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::string::String;
use std::vec::Vec;

use crate::logo::{HEADER_LEN, MAGIC, MAX_COLORS};

/// The UI background the logo is composited over (#10141A, as `theme::BG`).
pub const BG_RGB: [u8; 3] = [0x10, 0x14, 0x1A];

/// One generated image.
pub struct Spec {
    /// Output file name inside `logo/gen/`.
    pub out: &'static str,
    /// Source file name inside `assets/logo/png/` at the repository root.
    pub src: &'static str,
    /// Output width in pixels.
    pub w: u16,
    /// Output height in pixels.
    pub h: u16,
}

/// The images of the splash: the flame icon and the "EmberMesh" wordmark for dark backgrounds.
pub const SPECS: &[Spec] = &[
    Spec {
        out: "icon.emi",
        src: "embermesh-icon-1024.png",
        w: 80,
        h: 80,
    },
    Spec {
        out: "wordmark.emi",
        src: "embermesh-wordmark-dark.png",
        w: 216,
        h: 34,
    },
];

/// Decodes a PNG to 8-bit RGBA.
fn decode_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut dec = png::Decoder::new(bytes);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().map_err(|e| std::format!("png: {e}"))?;
    let mut buf = std::vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| std::format!("png: {e}"))?;
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width, info.height);
    let n = (w * h) as usize;
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err(String::from("png: palette not expanded")),
    };
    if rgba.len() != n * 4 {
        return Err(String::from("png: unexpected buffer size"));
    }
    Ok((w, h, rgba))
}

/// The overlap of `[a0, a1)` and `[b0, b1)`.
fn overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> u64 {
    a1.min(b1).saturating_sub(a0.max(b0))
}

/// Exact box-filter downscale of premultiplied RGBA, composited over [`BG_RGB`].
fn downscale(sw: u32, sh: u32, src: &[u8], dw: u32, dh: u32) -> Vec<[u8; 3]> {
    let (sw64, sh64, dw64, dh64) = (sw as u64, sh as u64, dw as u64, dh as u64);
    let mut out = Vec::with_capacity((dw * dh) as usize);
    for dy in 0..dh64 {
        // Destination row dy covers [dy * sh, (dy + 1) * sh) in units where a source row is dh.
        let (y0, y1) = (dy * sh64, (dy + 1) * sh64);
        for dx in 0..dw64 {
            let (x0, x1) = (dx * sw64, (dx + 1) * sw64);
            let mut acc = [0u64; 4];
            for sy in (y0 / dh64)..y1.div_ceil(dh64).min(sh64) {
                let wy = overlap(y0, y1, sy * dh64, (sy + 1) * dh64);
                for sx in (x0 / dw64)..x1.div_ceil(dw64).min(sw64) {
                    let wx = overlap(x0, x1, sx * dw64, (sx + 1) * dw64);
                    let w = wx * wy;
                    let i = ((sy * sw64 + sx) * 4) as usize;
                    let a = src[i + 3] as u64;
                    for c in 0..3 {
                        acc[c] += w * a * src[i + c] as u64;
                    }
                    acc[3] += w * a;
                }
            }
            // The weights of one destination pixel add up to sw * sh.
            let total = sw64 * sh64 * 255;
            let mut px = [0u8; 3];
            for c in 0..3 {
                let v = acc[c] + BG_RGB[c] as u64 * (total - acc[3]);
                px[c] = ((v + total / 2) / total).min(255) as u8;
            }
            out.push(px);
        }
    }
    out
}

/// Squared distance of two colours.
fn dist2(a: [u8; 3], b: [u8; 3]) -> u32 {
    (0..3)
        .map(|c| {
            let d = a[c] as i32 - b[c] as i32;
            (d * d) as u32
        })
        .sum()
}

/// Median cut of `colors` (with pixel counts) into at most `n` boxes; returns each box's
/// count-weighted mean.
fn median_cut(colors: Vec<([u8; 3], u32)>, n: usize) -> Vec<[u8; 3]> {
    let mut boxes: Vec<Vec<([u8; 3], u32)>> = Vec::new();
    if !colors.is_empty() {
        boxes.push(colors);
    }
    let range = |b: &[([u8; 3], u32)], c: usize| {
        let lo = b.iter().map(|(p, _)| p[c]).min().unwrap_or(0);
        let hi = b.iter().map(|(p, _)| p[c]).max().unwrap_or(0);
        hi - lo
    };
    while boxes.len() < n {
        // The box with the largest channel range times pixel count that can still be split
        // (first one on a tie): large smooth areas such as the flame's gradient get more
        // colours than the few anti-aliased edge pixels.
        let mut best: Option<(usize, usize, u64)> = None;
        for (i, b) in boxes.iter().enumerate() {
            if b.len() < 2 {
                continue;
            }
            let count: u64 = b.iter().map(|(_, k)| *k as u64).sum();
            for c in 0..3 {
                let r = range(b, c) as u64 * count;
                if best.is_none_or(|(_, _, br)| r > br) {
                    best = Some((i, c, r));
                }
            }
        }
        let Some((i, c, _)) = best else {
            break;
        };
        let mut b = boxes.swap_remove(i);
        b.sort_by_key(|(p, _)| (p[c], *p));
        let total: u64 = b.iter().map(|(_, k)| *k as u64).sum();
        let mut run = 0u64;
        let mut cut = 1;
        for (j, (_, k)) in b.iter().enumerate() {
            run += *k as u64;
            if run * 2 >= total {
                cut = (j + 1).clamp(1, b.len() - 1);
                break;
            }
        }
        let hi = b.split_off(cut);
        boxes.push(b);
        boxes.push(hi);
        // Keep the order independent of swap_remove: sort boxes by their first colour.
        boxes.sort_by_key(|b| b[0].0);
    }
    boxes
        .iter()
        .map(|b| {
            let total: u64 = b.iter().map(|(_, k)| *k as u64).sum::<u64>().max(1);
            let mut m = [0u8; 3];
            for (c, v) in m.iter_mut().enumerate() {
                let s: u64 = b.iter().map(|(p, k)| p[c] as u64 * *k as u64).sum();
                *v = ((s + total / 2) / total) as u8;
            }
            m
        })
        .collect()
}

/// RGB565 of an 8-bit colour, truncating like `theme::rgb`.
fn to565(p: [u8; 3]) -> u16 {
    ((p[0] as u16 >> 3) << 11) | ((p[1] as u16 >> 2) << 5) | (p[2] as u16 >> 3)
}

/// Rasterises one PNG to the paletted image format of [`crate::logo`].
pub fn generate(png_bytes: &[u8], w: u16, h: u16) -> Result<Vec<u8>, String> {
    let (sw, sh, rgba) = decode_rgba(png_bytes)?;
    if w == 0 || h == 0 || w as u32 > sw || h as u32 > sh {
        return Err(String::from(
            "output must be non-empty and no larger than the source",
        ));
    }
    let px = downscale(sw, sh, &rgba, w as u32, h as u32);
    let mut counts: BTreeMap<[u8; 3], u32> = BTreeMap::new();
    for p in px.iter().filter(|&&p| p != BG_RGB) {
        *counts.entry(*p).or_insert(0) += 1;
    }
    let mut palette = std::vec![BG_RGB];
    palette.extend(median_cut(counts.into_iter().collect(), MAX_COLORS - 1));
    let index = |p: [u8; 3]| -> u8 {
        if p == BG_RGB {
            return 0;
        }
        // Nearest non-background colour (lowest index on a tie); the background stays exact.
        let mut best = (u32::MAX, 0u8);
        for (i, &c) in palette.iter().enumerate().skip(1) {
            let d = dist2(p, c);
            if d < best.0 {
                best = (d, i as u8);
            }
        }
        if palette.len() == 1 { 0 } else { best.1 }
    };
    let row_bytes = (w as usize).div_ceil(2);
    let mut out = Vec::with_capacity(HEADER_LEN + palette.len() * 2 + row_bytes * h as usize);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.push(palette.len() as u8);
    out.push(0);
    for &c in &palette {
        out.extend_from_slice(&to565(c).to_le_bytes());
    }
    for row in px.chunks_exact(w as usize) {
        for pair in row.chunks(2) {
            let hi = index(pair[0]);
            let lo = pair.get(1).map_or(0, |&p| index(p));
            out.push((hi << 4) | lo);
        }
    }
    Ok(out)
}

/// Renders every image from `src_dir` (the logo PNGs) and returns `(file name, bytes)`.
pub fn generate_all(src_dir: &Path) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let mut out = Vec::new();
    for s in SPECS {
        let path = src_dir.join(s.src);
        let bytes = std::fs::read(&path).map_err(|e| std::format!("{}: {e}", path.display()))?;
        out.push((s.out, generate(&bytes, s.w, s.h)?));
    }
    Ok(out)
}

/// Directory holding the logo PNGs (`assets/logo/png` at the repository root).
pub fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../assets/logo/png")
}

/// Directory holding the checked-in images.
pub fn gen_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("logo/gen")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logo::Image;

    #[test]
    fn checked_in_images_match_a_fresh_run() {
        let fresh = generate_all(&src_dir()).expect("generate");
        assert_eq!(fresh.len(), SPECS.len());
        for ((name, bytes), spec) in fresh.into_iter().zip(SPECS) {
            let path = gen_dir().join(name);
            let on_disk =
                std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                on_disk == bytes,
                "{name} differs from the checked-in file: run `cargo run -p em-ui --features logogen --bin logogen`"
            );
            let img = Image::new(&bytes);
            assert!(img.is_valid(), "{name}");
            assert_eq!((img.width(), img.height()), (spec.w, spec.h));
        }
    }

    #[test]
    fn median_cut_keeps_the_background_exact_and_caps_the_palette() {
        // A gradient with more colours than the palette holds.
        let mut img = Vec::new();
        for i in 0..64u32 {
            img.extend_from_slice(&[(i * 4) as u8, 255 - (i * 4) as u8, 128, 255]);
        }
        for _ in 0..64 {
            img.extend_from_slice(&[0, 0, 0, 0]);
        }
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 64, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().expect("header");
            wr.write_image_data(&img).expect("data");
        }
        let out = generate(&png_bytes, 32, 2).expect("generate");
        let im = Image::new(&out);
        assert!(im.is_valid());
        assert_eq!(im.colors(), MAX_COLORS);
        // The transparent row is all background (index 0).
        assert!((0..32).all(|x| im.index(x, 1) == Some(0)));
        assert!((0..32).all(|x| im.index(x, 0) != Some(0)));
        assert!(generate(&png_bytes, 65, 2).is_err());
        assert!(generate(b"not a png", 1, 1).is_err());
    }
}
