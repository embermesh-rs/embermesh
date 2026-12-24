//! Text: the built-in faces, measuring, drawing, ellipsis truncation and word wrap.
//!
//! Nothing here panics on any input: text is a `&str` (so valid UTF-8; callers holding raw bytes
//! use [`String::from_utf8_lossy`](alloc::string::String::from_utf8_lossy)), glyph lookup is
//! bounds-checked, and the wrapper always makes progress even when a single character is wider
//! than the line.

use alloc::string::String;
use core::ops::Range;

use embedded_graphics_core::pixelcolor::Rgb565;

use crate::canvas::Canvas;
use crate::font::Font;
use crate::geom::Rect;

/// The faces compiled into the firmware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// Inter regular, 12 px: secondary text and hints.
    Small,
    /// Inter regular, 14 px: body text.
    Body,
    /// Inter regular, 18 px.
    Large,
    /// Inter bold, 14 px: list titles.
    BodyBold,
    /// Inter bold, 18 px: node name and titles.
    LargeBold,
    /// JetBrains Mono, 10 px: keys and hex.
    Mono,
}

static INTER_R12: &[u8] = include_bytes!("../fonts/gen/inter-r12.emf");
static INTER_R14: &[u8] = include_bytes!("../fonts/gen/inter-r14.emf");
static INTER_R18: &[u8] = include_bytes!("../fonts/gen/inter-r18.emf");
static INTER_B14: &[u8] = include_bytes!("../fonts/gen/inter-b14.emf");
static INTER_B18: &[u8] = include_bytes!("../fonts/gen/inter-b18.emf");
static MONO_R10: &[u8] = include_bytes!("../fonts/gen/mono-r10.emf");

impl Face {
    /// Every face, for tests.
    pub const ALL: [Face; 6] = [
        Face::Small,
        Face::Body,
        Face::Large,
        Face::BodyBold,
        Face::LargeBold,
        Face::Mono,
    ];

    /// The font table (a zero-copy view of the embedded bytes).
    pub fn font(self) -> Font<'static> {
        Font::new(match self {
            Face::Small => INTER_R12,
            Face::Body => INTER_R14,
            Face::Large => INTER_R18,
            Face::BodyBold => INTER_B14,
            Face::LargeBold => INTER_B18,
            Face::Mono => MONO_R10,
        })
    }
}

/// Height of a capital letter in px, used to centre a line of text vertically.
pub fn cap_height(font: &Font<'_>) -> i32 {
    (font.size() as i32 * 3 + 2) / 4
}

/// Baseline that centres capitals in a band of height `h` starting at `y`.
pub fn baseline_in(font: &Font<'_>, y: i32, h: i32) -> i32 {
    y + (h + cap_height(font)) / 2
}

/// Control characters that lay out as a space in single-line text.
fn norm(c: char) -> char {
    match c {
        '\n' | '\r' | '\t' => ' ',
        // The faces have no soft hyphen glyph; show it as a hyphen.
        '\u{AD}' => '-',
        c => c,
    }
}

/// Width of `s` in 1/16 px.
fn width_q4(font: &Font<'_>, s: &str) -> u32 {
    s.chars()
        .fold(0u32, |a, c| a.saturating_add(font.advance_q4(norm(c))))
}

/// Width of `s` in whole pixels (rounded up).
pub fn width(font: &Font<'_>, s: &str) -> u32 {
    width_q4(font, s).div_ceil(16)
}

/// Longest prefix of `s` that fits `max_w` px with a trailing ellipsis, as `(byte end, truncated)`.
/// When all of `s` fits, returns `(s.len(), false)`.
pub fn fit_ellipsis(font: &Font<'_>, s: &str, max_w: u32) -> (usize, bool) {
    if width(font, s) <= max_w {
        return (s.len(), false);
    }
    let budget = (max_w as u64 * 16).saturating_sub(font.advance_q4('\u{2026}') as u64);
    let mut pen = 0u64;
    let mut end = 0;
    for (i, c) in s.char_indices() {
        pen += font.advance_q4(norm(c)) as u64;
        if pen > budget {
            break;
        }
        end = i + c.len_utf8();
    }
    (end, true)
}

/// Draws the missing-glyph box: an outline sitting on the baseline.
fn draw_box(canvas: &mut Canvas<'_>, font: &Font<'_>, x: i32, baseline: i32, color: Rgb565) {
    let w = font.missing_box_width() as i32;
    let h = font.missing_box_height() as i32;
    let bx = x.saturating_add(1);
    let by = baseline.saturating_sub(h);
    let mut edge = |x: i32, y: i32, w: i32, h: i32| {
        if x >= 0 && y >= 0 && w > 0 && h > 0 {
            canvas.fill_rect(
                Rect::new(
                    x.min(u16::MAX as i32) as u16,
                    y.min(u16::MAX as i32) as u16,
                    w.min(u16::MAX as i32) as u16,
                    h.min(u16::MAX as i32) as u16,
                ),
                color,
            );
        }
    };
    edge(bx, by, w, 1);
    edge(bx, by + h - 1, w, 1);
    edge(bx, by, 1, h);
    edge(bx + w - 1, by, 1, h);
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Draws one line of text with its baseline at `baseline`, starting at pen position `x`.
/// Returns the pen position after the last glyph.
pub fn draw(
    canvas: &mut Canvas<'_>,
    font: &Font<'_>,
    x: i32,
    baseline: i32,
    s: &str,
    color: Rgb565,
) -> i32 {
    let clip = canvas.clip();
    let top = baseline.saturating_sub(font.ascent() as i32 + 1);
    let bottom = baseline.saturating_add(font.descent() as i32 + 1);
    let visible_rows = bottom > clip.y as i32 && top < clip.bottom() as i32;
    let mut pen = 0u32;
    for c in s.chars() {
        let c = norm(c);
        let gx = x.saturating_add(((pen + 8) / 16) as i32);
        if visible_rows && gx < clip.right() as i32 {
            match font.glyph(c) {
                Some(g) => {
                    if g.w > 0 && g.h > 0 {
                        canvas.blend_a4(
                            clamp_i16(gx.saturating_add(g.left as i32)),
                            clamp_i16(baseline.saturating_sub(g.top as i32)),
                            g.w as u16,
                            g.h as u16,
                            g.bitmap,
                            color,
                        );
                    }
                }
                None => draw_box(canvas, font, gx, baseline, color),
            }
        }
        pen = pen.saturating_add(font.advance_q4(c));
    }
    x.saturating_add(pen.div_ceil(16) as i32)
}

/// Like [`draw`], but cuts the text with an ellipsis so it never exceeds `max_w` px.
pub fn draw_ellipsized(
    canvas: &mut Canvas<'_>,
    font: &Font<'_>,
    x: i32,
    baseline: i32,
    s: &str,
    max_w: u32,
    color: Rgb565,
) -> i32 {
    let (end, cut) = fit_ellipsis(font, s, max_w);
    let mut ex = draw(canvas, font, x, baseline, &s[..end], color);
    if cut {
        ex = draw(canvas, font, ex, baseline, "\u{2026}", color);
    }
    ex
}

/// Draws `s` so that it ends at `right` (exclusive), ellipsized to `max_w`.
pub fn draw_right(
    canvas: &mut Canvas<'_>,
    font: &Font<'_>,
    right: i32,
    baseline: i32,
    s: &str,
    max_w: u32,
    color: Rgb565,
) {
    let (end, cut) = fit_ellipsis(font, s, max_w);
    let w = width(font, &s[..end]) + if cut { width(font, "\u{2026}") } else { 0 };
    draw_ellipsized(canvas, font, right - w as i32, baseline, s, max_w, color);
}

/// Splits `s` into lines no wider than `max_w` px and hands each line's byte range to `f`.
///
/// Breaks at `\n`, at spaces, and inside words longer than a line. Spaces at the break are
/// dropped. A character wider than `max_w` still gets a line of its own, so the loop always
/// advances. Ranges lie on character boundaries.
pub fn wrap(font: &Font<'_>, s: &str, max_w: u32, f: &mut dyn FnMut(Range<usize>)) {
    let max = max_w as u64 * 16;
    let mut emit = |start: usize, end: usize| {
        let line = &s[start..end];
        f(start..start + line.trim_end_matches(' ').len());
    };
    let mut line_start = 0usize;
    let mut pen = 0u64;
    // (end of the text before the last space, start of the text after it)
    let mut last_break: Option<(usize, usize)> = None;
    for (i, ch) in s.char_indices() {
        if ch == '\n' {
            emit(line_start, i);
            line_start = i + 1;
            pen = 0;
            last_break = None;
            continue;
        }
        let a = font.advance_q4(norm(ch)) as u64;
        while pen + a > max && i > line_start {
            if ch == ' ' {
                emit(line_start, i);
                line_start = i + 1;
                pen = 0;
                last_break = None;
                break;
            }
            match last_break.take() {
                Some((end, next)) => {
                    emit(line_start, end);
                    line_start = next;
                    pen = width_q4(font, &s[next..i]) as u64;
                }
                None => {
                    emit(line_start, i);
                    line_start = i;
                    pen = 0;
                }
            }
        }
        if ch == ' ' && i < line_start {
            // The space was consumed as a break above.
            continue;
        }
        if ch == ' ' && i == line_start && pen == 0 {
            // A leading space after a break: skip it.
            line_start = i + 1;
            continue;
        }
        pen += a;
        if ch == ' ' {
            last_break = Some((i, i + 1));
        }
    }
    if line_start < s.len() {
        emit(line_start, s.len());
    }
}

/// Whether `c` is a character that draws nothing, or that changes how the text around it is drawn
/// or read: the format characters (Unicode category Cf) and the two separators U+2028 and U+2029.
/// Among them are the ones that turn the direction of the text, such as U+202E.
///
/// The list is the one of `em-lua`'s `rt.rs`, which makes an app's output printable too; a test
/// compares the two.
pub fn is_hidden(c: char) -> bool {
    matches!(c,
        '\u{ad}'
        | '\u{600}'..='\u{605}'
        | '\u{61c}'
        | '\u{6dd}'
        | '\u{70f}'
        | '\u{890}'..='\u{891}'
        | '\u{8e2}'
        | '\u{180e}'
        | '\u{200b}'..='\u{200f}'
        | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}'
        | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}'
        | '\u{110bd}'
        | '\u{110cd}'
        | '\u{13430}'..='\u{1343f}'
        | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e007f}')
}

/// The characters of text that is not the device's own, with a `?` for what could make it look like
/// something else. Lazy: it does the work as it is read, and reads at most the bytes it is given.
///
/// - A run of bytes that is not UTF-8 becomes one `?` (the bytes up to the next valid sequence).
/// - A control character becomes `?`, except the ones in `keep`.
/// - A hidden character ([`is_hidden`]) becomes `?`, also if it is in `keep`: `keep` lets a
///   control character through, not a format character.
pub fn plain_chars<'a>(bytes: &'a [u8], keep: &'a str) -> impl Iterator<Item = char> + 'a {
    bytes
        .utf8_chunks()
        .flat_map(|part| {
            let bad = (!part.invalid().is_empty()).then_some('?');
            part.valid().chars().chain(bad)
        })
        .map(move |c| match c {
            _ if is_hidden(c) => '?',
            _ if keep.contains(c) => c,
            _ if c.is_control() => '?',
            _ => c,
        })
}

/// One line of text of an app, or of the mesh, made safe to show on a page of the device: see
/// [`plain_chars`]. Nothing is kept, not even a line break, so the result is one line.
///
/// Characters that the face has no picture for are not changed here: they are drawn as a box,
/// which cannot pass for anything else.
pub fn plain(bytes: &[u8]) -> String {
    plain_keeping(bytes, "")
}

/// Like [`plain`], but the control characters in `keep` (usually `"\n"`) stay.
pub fn plain_keeping(bytes: &[u8], keep: &str) -> String {
    plain_chars(bytes, keep).collect()
}

#[cfg(test)]
mod tests {
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    fn lines(font: &Font<'_>, s: &str, w: u32) -> Vec<String> {
        let mut v = Vec::new();
        wrap(font, s, w, &mut |r| v.push(String::from(&s[r])));
        v
    }

    #[test]
    fn faces_are_valid_and_cover_the_required_glyphs() {
        for face in Face::ALL {
            let f = face.font();
            assert_eq!(f.validate(), Ok(()), "{face:?}");
            for c in ('\u{20}'..='\u{7E}')
                .chain('\u{A0}'..='\u{FF}')
                .filter(|&c| c != '\u{AD}')
            {
                assert!(f.glyph(c).is_some(), "{face:?} lacks U+{:04X}", c as u32);
            }
            // Latin Extended-A: a few deprecated letters may be absent from the source fonts.
            let missing = ('\u{100}'..='\u{17F}')
                .filter(|&c| f.glyph(c).is_none())
                .count();
            assert!(
                missing <= 4,
                "{face:?} lacks {missing} Latin Extended-A glyphs"
            );
            for c in ['\u{2026}', '\u{2022}', '\u{2190}', '\u{2192}'] {
                assert!(f.glyph(c).is_some(), "{face:?} lacks U+{:04X}", c as u32);
            }
            assert!(f.glyph('\u{4E2D}').is_none());
        }
    }

    #[test]
    fn measures_and_truncates() {
        let f = Face::Body.font();
        let w = width(&f, "Hello");
        assert!(w > 20 && w < 60, "{w}");
        assert_eq!(width(&f, ""), 0);
        assert_eq!(fit_ellipsis(&f, "Hello", 200), (5, false));
        let (end, cut) = fit_ellipsis(&f, "Hello wide world of words", 60);
        assert!(cut && end > 0 && end < 25);
        assert!(width(&f, &"Hello wide world of words"[..end]) + width(&f, "\u{2026}") <= 60);
        // Nothing fits: empty prefix plus the ellipsis (may exceed, but no panic).
        assert_eq!(fit_ellipsis(&f, "Hello", 0), (0, true));
        // Multi-byte characters are cut on boundaries.
        let (end, _) = fit_ellipsis(&f, "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}", 30);
        assert!("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}".is_char_boundary(end));
    }

    #[test]
    fn wraps_words_and_long_words() {
        let f = Face::Body.font();
        assert_eq!(lines(&f, "", 100), Vec::<String>::new());
        assert_eq!(lines(&f, "hi", 100), vec!["hi"]);
        assert_eq!(lines(&f, "a\n\nb", 100), vec!["a", "", "b"]);
        let l = lines(&f, "the quick brown fox jumps over the lazy dog", 90);
        assert!(l.len() > 2);
        for line in &l {
            assert!(width(&f, line) <= 90, "{line:?}");
            assert!(!line.ends_with(' '));
        }
        assert_eq!(l.join(" "), "the quick brown fox jumps over the lazy dog");
        let long = "x".repeat(200);
        let l = lines(&f, &long, 50);
        assert!(l.iter().all(|s| width(&f, s) <= 50));
        assert_eq!(l.concat(), long);
    }

    #[test]
    fn wrap_survives_hostile_widths_and_text() {
        let f = Face::Large.font();
        // Narrower than any glyph; zero width.
        for w in [0, 1, 3] {
            let l = lines(&f, "WWW iii  \u{e9}\u{e9} \n x", w);
            assert!(!l.is_empty());
        }
        assert_eq!(
            lines(&f, "     ", 40)
                .iter()
                .map(String::len)
                .sum::<usize>(),
            0
        );
        let _ = lines(&f, "a                                       b", 30);
    }

    /// Cheap deterministic generator for fuzz-style inputs.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut rng = Lcg(7);
        let mut buf = vec![0u8; 4096];
        let mut area = vec![0u8; 320 * 40 * 2];
        for round in 0..300 {
            let len = (rng.next() % 4096) as usize;
            for b in &mut buf[..len] {
                *b = match round % 3 {
                    0 => rng.next() as u8,
                    1 => b" abcxyz\n\xc3\xa9"[(rng.next() % 10) as usize],
                    _ => (rng.next() % 0x80) as u8 | 0x20,
                };
            }
            let s = String::from_utf8_lossy(&buf[..len]);
            for face in Face::ALL {
                let f = face.font();
                let w = rng.next() % 330;
                let mut covered = 0usize;
                wrap(&f, &s, w, &mut |r| {
                    assert!(s.is_char_boundary(r.start) && s.is_char_boundary(r.end));
                    assert!(r.start >= covered || r.start == r.end);
                    covered = covered.max(r.end);
                });
                let (end, _) = fit_ellipsis(&f, &s, w);
                assert!(s.is_char_boundary(end));
                let head = s.char_indices().nth(20).map_or(s.len(), |(i, _)| i);
                let mut c = Canvas::new(Rect::new(0, 100, 320, 40), &mut area);
                draw_ellipsized(&mut c, &f, 4, 120, &s, w, Rgb565::new(31, 63, 31));
                draw(
                    &mut c,
                    &f,
                    i32::MAX - 2,
                    120,
                    &s[..head],
                    Rgb565::new(1, 2, 3),
                );
                draw(
                    &mut c,
                    &f,
                    i32::MIN + 2,
                    i32::MIN,
                    &s[..head],
                    Rgb565::new(1, 2, 3),
                );
            }
        }
    }

    #[test]
    fn every_char_in_every_face_draws() {
        let mut area = vec![0u8; 40 * 40 * 2];
        for face in Face::ALL {
            let f = face.font();
            for cp in 0..0x2200u32 {
                if let Some(ch) = char::from_u32(cp) {
                    let mut c = Canvas::new(Rect::new(0, 0, 40, 40), &mut area);
                    let mut b = [0u8; 4];
                    draw(
                        &mut c,
                        &f,
                        2,
                        30,
                        ch.encode_utf8(&mut b),
                        Rgb565::new(31, 63, 31),
                    );
                }
            }
        }
    }

    #[test]
    fn missing_glyph_draws_a_box() {
        let f = Face::Body.font();
        let mut area = vec![0u8; 40 * 30 * 2];
        let mut c = Canvas::new(Rect::new(0, 0, 40, 30), &mut area);
        draw(&mut c, &f, 2, 20, "\u{4E2D}", Rgb565::new(31, 63, 31));
        let lit = (0..30u16)
            .flat_map(|y| (0..40u16).map(move |x| (x, y)))
            .filter(|&(x, y)| c.pixel(x, y) != Rgb565::new(0, 0, 0))
            .count();
        assert!(lit > 10);
    }

    /// The ranges of `em-lua`'s list, read from its source, so that the two cannot drift.
    fn list_of_the_runtime() -> Vec<(u32, u32)> {
        let src = include_str!("../../em-lua/src/rt.rs");
        let from = src.find("fn printable").expect("printable");
        let body = &src[from..];
        let start = body.find("// The format characters").expect("its comment");
        let end = start + body[start..].find("=> '?',").expect("the arm");
        let arm = &body[start..end];
        let mut out = Vec::new();
        for line in arm.lines().filter(|l| l.contains("'\\u{")) {
            let nums: Vec<u32> = line
                .split("\\u{")
                .skip(1)
                .map(|p| {
                    u32::from_str_radix(p.split('}').next().expect("a number"), 16).expect("hex")
                })
                .collect();
            match nums[..] {
                [a] => out.push((a, a)),
                [a, b] => out.push((a, b)),
                _ => panic!("{line}"),
            }
        }
        out
    }

    #[test]
    fn plain_has_the_character_list_of_the_runtime() {
        let list = list_of_the_runtime();
        assert!(list.len() >= 18, "{list:?}");
        for c in (0..=0x10FFFFu32).filter_map(char::from_u32) {
            let hidden = list.iter().any(|&(a, b)| (a..=b).contains(&(c as u32)));
            assert_eq!(is_hidden(c), hidden, "U+{:04X}", c as u32);
            let mut buf = [0u8; 4];
            let out = plain(c.encode_utf8(&mut buf).as_bytes());
            let want = if hidden || c.is_control() {
                "?".to_string()
            } else {
                c.to_string()
            };
            assert_eq!(out, want, "U+{:04X}", c as u32);
        }
    }

    #[test]
    fn plain_handles_bad_bytes_and_keeps_only_what_it_is_told() {
        assert_eq!(plain(b"abc"), "abc");
        assert_eq!(plain(b""), "");
        assert_eq!(plain(b"a\nb\tc\r"), "a?b?c?");
        assert_eq!(plain_keeping(b"a\nb\tc", "\n"), "a\nb?c");
        // A format character is not kept even when asked.
        assert_eq!(plain_keeping("a\u{202e}b".as_bytes(), "\u{202e}"), "a?b");
        assert_eq!(plain(&[0xFF]), "?");
        assert_eq!(plain(&[0xC3]), "?");
        assert_eq!(plain(b"a\xE2\x82"), "a?");
        assert_eq!(plain(&[0xF0, 0x9F, 0x98, 0x80]), "\u{1F600}");
        assert_eq!(plain("\u{e9}\u{4e2d}".as_bytes()), "\u{e9}\u{4e2d}");
        // The characters that turn text around, and the ones that hide.
        for c in [
            '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{200e}', '\u{200f}', '\u{200b}',
            '\u{feff}', '\u{2028}',
        ] {
            assert_eq!(plain(c.to_string().as_bytes()), "?", "U+{:04X}", c as u32);
        }
        // Lazy: it reads only what is asked.
        let long = vec![b'a'; 1 << 20];
        assert_eq!(plain_chars(&long, "").take(3).collect::<String>(), "aaa");
    }
}
