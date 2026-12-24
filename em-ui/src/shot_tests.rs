//! Tests of the bench picture (`crate::shot`): the coder, the lines, the transfer, and the rules
//! for the pages it refuses, over every simulator screen.

use std::string::{String, ToString};
use std::vec::Vec;

use crate::shot::{
    self, BuildError, Builder, CHUNK, Crc32, DecodeError, Dropped, HEIGHT, HOLD_MS, Hold, LINE_MAX,
    Layers, MARK, MAX_AGE_MS, MAX_RLE, Refusal, STALL_MS, Session, ShotError, WIDTH,
};
use crate::sim::{FakeNode, booted, key, render_full, scenarios};

const PIXELS: usize = WIDTH as usize * HEIGHT as usize;

/// A picture of `PIXELS` pixels from `f(index)`, as the bytes the UI draws.
fn pixels(mut f: impl FnMut(usize) -> u16) -> Vec<u8> {
    (0..PIXELS).flat_map(|i| f(i).to_be_bytes()).collect()
}

fn build(bytes: &[u8]) -> Result<shot::Picture, BuildError> {
    let mut b = Builder::new().unwrap();
    // In strips, as the firmware does.
    for strip in bytes.chunks(WIDTH as usize * shot::STRIP_ROWS as usize * 2) {
        b.push(strip)?;
    }
    b.finish("test")
}

/// What the host does with the coded bytes of `pic`: the chunks of its lines, in order.
fn from_lines(pic: &shot::Picture) -> Vec<u8> {
    let mut rle = Vec::new();
    for seq in 1..=pic.data_lines() {
        let line = pic.line(seq).unwrap();
        let (_, body) = parse(line.as_str()).expect("a good line");
        rle.extend(unbase64(body.rsplit(' ').next().unwrap()));
    }
    rle
}

/// Checks a line's checksum and returns its sequence number and the text between the mark
/// and the checksum, `"<seq> <kind> <body>"` without the mark.
fn parse(line: &str) -> Option<(u16, &str)> {
    let start = line.rfind(MARK)?;
    let text = &line[start..];
    let (head, tail) = text.trim_end().rsplit_once(" *")?;
    let crc = u32::from_str_radix(tail, 16).ok()?;
    if crc != shot::crc32(head.as_bytes()) {
        return None;
    }
    let rest = head.strip_prefix(MARK)?.strip_prefix(' ')?;
    let seq = u16::from_str_radix(rest.get(..4)?, 16).ok()?;
    Some((seq, rest))
}

fn unbase64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => 0,
    };
    let mut out = Vec::new();
    for q in s.as_bytes().chunks(4) {
        let v = q.iter().fold(0u32, |a, &c| (a << 6) | u32::from(val(c)));
        let pad = q.iter().filter(|&&c| c == b'=').count();
        let bytes = v.to_be_bytes();
        out.extend_from_slice(&bytes[1..4 - pad]);
    }
    out
}

// ---- checksum and Base64 ---------------------------------------------------------------------

#[test]
fn crc32_is_the_zlib_one() {
    assert_eq!(shot::crc32(b""), 0);
    assert_eq!(shot::crc32(b"123456789"), 0xCBF4_3926);
    let mut c = Crc32::new();
    c.update(b"1234");
    c.update(b"56789");
    assert_eq!(c.value(), 0xCBF4_3926);
}

#[test]
fn base64_pads_as_the_standard_does() {
    let mut l = shot::Line::new();
    assert!(shot::push_base64(&mut l, b"Man"));
    assert!(shot::push_base64(&mut l, b"Ma"));
    assert!(shot::push_base64(&mut l, b"M"));
    assert_eq!(l.as_str(), "TWFuTWE=TQ==");
    for n in 0..=CHUNK {
        let data: Vec<u8> = (0..n as u8).map(|b| b.wrapping_mul(37)).collect();
        let mut l = shot::Line::new();
        assert!(shot::push_base64(&mut l, &data));
        assert_eq!(unbase64(l.as_str()), data, "{n} bytes");
    }
}

// ---- the coder ---------------------------------------------------------------------------------

#[test]
fn coder_round_trips_flat_runs_and_noise_shapes() {
    // Runs of every length around the packet limits, between other colours.
    for run in [1usize, 2, 3, 4, 127, 128, 129, 130, 131, 257, 1000, PIXELS] {
        // The first thirty thousand pixels carry the shape (all literals still fit), then flat.
        let bytes = pixels(|i| match i {
            0..30_000 if i % (run + 5) < run => 0xF800,
            0..30_000 => 0x07E0,
            _ => 0x001F,
        });
        let pic = build(&bytes).unwrap();
        assert_eq!(shot::decode(pic.coded()).unwrap(), bytes, "run {run}");
        assert_eq!(pic.px_crc(), shot::crc32(&bytes));
    }
    // Alternating pixels (all literals), pairs, and a ramp.
    for f in [
        (|i: usize| if i.is_multiple_of(2) { 1u16 } else { 2 }) as fn(usize) -> u16,
        |i| (i / 2) as u16,
        |i| (i % 300) as u16,
        |i| (i / 3) as u16,
    ] {
        // Twenty thousand pixels of the shape, then flat: all literals still fit the limit.
        let bytes = pixels(|i| if i < 20_000 { f(i) } else { 0 });
        let pic = build(&bytes).unwrap();
        assert_eq!(shot::decode(pic.coded()).unwrap(), bytes);
    }
}

#[test]
fn a_flat_picture_codes_to_a_few_packets() {
    let pic = build(&pixels(|_| 0x1234)).unwrap();
    // 76800 pixels in runs of 129: 596 packets of 3 bytes.
    assert_eq!(pic.coded().len(), 596 * 3);
    assert_eq!(pic.data_lines() as usize, 596 * 3 / CHUNK + 1);
}

#[test]
fn noise_is_too_big_and_says_so() {
    // A pseudo-random picture codes to more than the limit.
    let mut x = 0x1234_5678u32;
    let bytes = pixels(|_| {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 16) as u16
    });
    assert_eq!(build(&bytes).unwrap_err(), BuildError::TooBig);
    assert!(!BuildError::TooBig.text().is_empty());
}

#[test]
fn the_coder_refuses_a_wrong_size() {
    let mut b = Builder::new().unwrap();
    assert_eq!(b.push(&[1, 2, 3]).unwrap_err(), BuildError::Size);
    let mut b = Builder::new().unwrap();
    b.push(&[0, 0, 0, 0]).unwrap();
    assert_eq!(b.finish("x").unwrap_err(), BuildError::Size);
    let empty = Builder::new().unwrap();
    assert_eq!(empty.finish("x").unwrap_err(), BuildError::Size);
    // One pixel too many.
    let mut b = Builder::new().unwrap();
    b.push(&pixels(|_| 7)).unwrap();
    b.push(&[0, 0]).unwrap();
    assert_eq!(b.finish("x").unwrap_err(), BuildError::Size);
}

#[test]
fn the_decoder_refuses_damaged_coding() {
    let pic = build(&pixels(|i| (i / 8 % 7) as u16)).unwrap();
    let mut cut = pic.coded().to_vec();
    cut.pop();
    assert!(matches!(
        shot::decode(&cut),
        Err(DecodeError::Cut | DecodeError::TooFew)
    ));
    assert_eq!(shot::decode(&[]).unwrap_err(), DecodeError::TooFew);
    // A repeat packet where a literal is cut.
    assert_eq!(shot::decode(&[0x05, 1, 2]).unwrap_err(), DecodeError::Cut);
    let mut long = pic.coded().to_vec();
    long.extend_from_slice(&[0xFF, 0, 0]);
    assert_eq!(shot::decode(&long).unwrap_err(), DecodeError::TooMany);
}

// ---- the lines --------------------------------------------------------------------------------

#[test]
fn every_line_is_short_checked_and_ends_the_line() {
    let pic = build(&pixels(|i| (i / 6 % 61) as u16)).unwrap();
    for seq in 0..=pic.last_seq() {
        let l = pic.line(seq).unwrap();
        assert!(l.len() <= LINE_MAX, "line {seq}: {} bytes", l.len());
        assert!(l.ends_with("\r\n"));
        assert!(l.is_ascii());
        let (s, _) = parse(l.as_str()).expect("the checksum holds");
        assert_eq!(s, seq);
    }
    assert!(pic.line(pic.last_seq() + 1).is_none());
}

#[test]
fn the_lines_carry_the_picture_the_header_and_the_end() {
    let bytes = pixels(|i| ((i / 9) ^ (i >> 7)) as u16);
    let mut b = Builder::new().unwrap();
    b.push(&bytes).unwrap();
    let pic = b.finish("settings/display").unwrap();
    let head = pic.line(0).unwrap();
    let (_, h) = parse(head.as_str()).unwrap();
    assert!(h.starts_with("0000 H w=320 h=240 fmt=rle565 page=settings/display bytes="));
    assert!(h.ends_with(&std::format!("lines={} chunk={CHUNK}", pic.data_lines())));
    let end = pic.line(pic.last_seq()).unwrap();
    let (_, e) = parse(end.as_str()).unwrap();
    assert_eq!(
        e.split_once(' ').unwrap().1,
        std::format!(
            "E lines={} bytes={} px_crc={:08X}",
            pic.data_lines(),
            pic.coded().len(),
            shot::crc32(&bytes)
        )
    );
    assert_eq!(from_lines(&pic), pic.coded());
    assert_eq!(shot::decode(&from_lines(&pic)).unwrap(), bytes);
}

#[test]
fn a_spliced_log_line_is_found_or_damages_the_line() {
    let pic = build(&pixels(|i| (i / 7 % 5) as u16)).unwrap();
    let l = pic.line(2).unwrap();
    // A log line in front of the mark: the line is still read.
    let front = std::format!("I (1234) wifi: scan done {l}");
    assert_eq!(parse(&front).map(|p| p.0), Some(2));
    // A log line in the middle: the checksum fails.
    let at = l.len() / 2;
    let mid = std::format!("{}I (5) x: y {}", &l.as_str()[..at], &l.as_str()[at..]);
    assert!(mid.contains("I (5)"));
    assert!(parse(&mid).is_none());
    let cut = &l.as_str()[..l.len() - 6];
    assert!(parse(cut).is_none());
    // A flipped character in the body.
    let mut bad = l.as_str().to_string();
    bad.replace_range(16..17, if &bad[16..17] == "Q" { "R" } else { "Q" });
    assert!(parse(&bad).is_none());
}

#[test]
fn denial_lines_are_checked_too() {
    for r in [
        Refusal::Passphrase,
        Refusal::BluetoothPin,
        Refusal::UpdatePage,
        Refusal::QrCode,
        Refusal::UpdateSheet,
        Refusal::App,
    ] {
        let l = r.line();
        let (seq, body) = parse(l.as_str()).unwrap();
        assert_eq!(seq, 0);
        let kind = if r == Refusal::App { 'N' } else { 'R' };
        assert!(
            body.starts_with(&std::format!("0000 {kind} {} ", r.id())),
            "{body}"
        );
        assert!(l.len() <= LINE_MAX);
    }
}

#[test]
fn resend_lists_are_read_strictly() {
    let p = |s| shot::parse_ranges(s).map(|v| v.to_vec());
    assert_eq!(p("3"), Some(std::vec![(3, 3)]));
    assert_eq!(p("3,5-9, 12"), Some(std::vec![(3, 3), (5, 9), (12, 12)]));
    assert_eq!(p("all"), Some(std::vec![(0, u16::MAX)]));
    assert_eq!(p(" 0-0 "), Some(std::vec![(0, 0)]));
    for bad in [
        "", ",", "a", "5-3", "1,,2", "-1", "70000", "1-", "all,1", "1-2-3",
    ] {
        assert_eq!(p(bad), None, "{bad:?}");
    }
    let many = (0..17).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    assert_eq!(p(&many), None);
}

// ---- the transfer ----------------------------------------------------------------------------

fn session() -> (Session, Vec<String>) {
    let pic = build(&pixels(|i| (i / 9 % 251) as u16)).unwrap();
    let all = (0..=pic.last_seq())
        .map(|s| pic.line(s).unwrap().to_string())
        .collect();
    (Session::new(pic), all)
}

#[test]
fn a_transfer_writes_every_line_in_order_within_room_and_step() {
    let (mut s, all) = session();
    let mut got: Vec<String> = Vec::new();
    let mut steps = 0;
    while s.sending() {
        let mut w = |b: &[u8]| got.push(String::from_utf8(b.to_vec()).unwrap());
        // Room for three lines at a time, at most two per step.
        assert!(s.pump(LINE_MAX * 3, 2, &mut w) <= 2);
        steps += 1;
        assert!(steps < 10_000);
    }
    assert_eq!(got, all);
    // Nothing more once it is done.
    let mut w = |_: &[u8]| panic!("a line after the end");
    assert_eq!(s.pump(usize::MAX, 10, &mut w), 0);
}

#[test]
fn a_transfer_waits_when_the_console_has_no_room() {
    let (mut s, _) = session();
    let mut w = |_: &[u8]| panic!("written without room");
    assert_eq!(s.pump(10, 5, &mut w), 0);
    assert!(s.sending());
}

#[test]
fn damaged_lines_are_sent_again_and_only_those() {
    let (mut s, all) = session();
    let mut sink = Vec::new();
    while s.sending() {
        s.pump(usize::MAX, 50, &mut |b: &[u8]| sink.push(b.to_vec()));
    }
    let last = s.picture().last_seq();
    assert!(s.resend(&[
        (3, 3),
        (5, 7),
        (last, last + 40),
        (last + 5, last + 9),
        (0, 0)
    ]));
    let mut again: Vec<String> = Vec::new();
    while s.sending() {
        s.pump(usize::MAX, 3, &mut |b: &[u8]| {
            again.push(String::from_utf8(b.to_vec()).unwrap());
        });
    }
    let want: Vec<&String> = [3usize, 5, 6, 7, last as usize, 0]
        .iter()
        .map(|&i| &all[i])
        .collect();
    assert_eq!(again.iter().collect::<Vec<_>>(), want);
}

#[test]
fn too_many_resend_ranges_are_not_all_taken() {
    let (mut s, _) = session();
    let many: Vec<(u16, u16)> = (1..=40).map(|i| (i, i)).collect();
    assert!(!s.resend(&many));
}

// ---- the held picture and its timers ---------------------------------------------------------

const ALLOWED: shot::Allowed = shot::Allowed { page: "test" };

/// What a turn wrote, as text, and what it dropped.
fn turn(
    h: &mut Hold,
    now: u64,
    gate: Result<(), Refusal>,
    room: usize,
    max: u16,
) -> (Vec<String>, Option<Dropped>) {
    let mut got = Vec::new();
    let d = h.turn(now, gate, room, max, &mut |b: &[u8]| {
        got.push(String::from_utf8(b.to_vec()).unwrap());
    });
    (got, d)
}

/// A hold with a picture made at `now`.
fn held_at(now: u64) -> (Hold, Vec<String>) {
    let (s, all) = session();
    let mut h = Hold::new();
    assert_eq!(h.begin(Ok(ALLOWED), now), Some(ALLOWED));
    h.made(Ok(s.picture().clone()), now);
    (h, all)
}

/// Writes the whole picture out.
fn drain(h: &mut Hold, now: u64) -> Vec<String> {
    let mut all = Vec::new();
    while h.sending() {
        let (got, d) = turn(h, now, Ok(()), usize::MAX, 100);
        assert_eq!(d, None);
        all.extend(got);
    }
    all
}

#[test]
fn a_held_picture_goes_out_whole_and_waits_for_a_resend() {
    let (mut h, all) = held_at(0);
    assert!(h.held() && h.sending());
    assert_eq!(drain(&mut h, 10), all);
    assert!(h.held() && !h.sending());
    // Asked again: only those lines.
    assert_eq!(h.resend(&[(2, 3)], 1_000), Some(true));
    assert_eq!(drain(&mut h, 1_010), all[2..=3].to_vec());
}

#[test]
fn the_stall_clock_starts_over_with_every_line_written() {
    let (mut h, _) = held_at(0);
    // No room for just under STALL_MS: still held.
    for t in (0..STALL_MS).step_by(500) {
        assert_eq!(turn(&mut h, t, Ok(()), 0, 12), (Vec::new(), None), "{t}");
    }
    // One line goes: the clock starts over.
    let (got, d) = turn(&mut h, STALL_MS, Ok(()), LINE_MAX, 1);
    assert_eq!((got.len(), d), (1, None));
    for t in (STALL_MS + 1..STALL_MS * 2).step_by(500) {
        assert_eq!(turn(&mut h, t, Ok(()), 0, 12).1, None, "{t}");
    }
    // No room for STALL_MS from the last line: given up.
    let (got, d) = turn(&mut h, STALL_MS * 2 + 1, Ok(()), 0, 12);
    assert_eq!((got.len(), d), (0, Some(Dropped::Stalled)));
    assert!(!h.held() && !h.sending());
}

#[test]
fn a_page_that_turns_secret_cuts_a_transfer_with_one_line_that_waits_for_room() {
    let (mut h, all) = held_at(0);
    let (got, _) = turn(&mut h, 5, Ok(()), LINE_MAX * 4, 4);
    assert_eq!(got, all[..4].to_vec());
    // The page turns secret: the picture goes, and a line says why.
    let r = turn(&mut h, 10, Err(Refusal::Passphrase), 0, 12);
    assert_eq!(r, (Vec::new(), Some(Dropped::Refused(Refusal::Passphrase))));
    assert!(!h.held() && h.sending());
    // No room: the line waits.
    assert_eq!(
        turn(&mut h, 20, Err(Refusal::Passphrase), 5, 12),
        (Vec::new(), None)
    );
    // Room: the line of a refusal, the same a `ui shot` on that page gets.
    let (got, d) = turn(&mut h, 30, Err(Refusal::Passphrase), usize::MAX, 12);
    assert_eq!(d, None);
    assert_eq!(got, std::vec![Refusal::Passphrase.line().to_string()]);
    assert!(!h.sending());
    // Nothing more, whatever the page.
    assert_eq!(turn(&mut h, 40, Ok(()), usize::MAX, 12), (Vec::new(), None));
}

#[test]
fn an_idle_picture_on_a_page_that_turns_secret_is_dropped_without_a_line() {
    let (mut h, _) = held_at(0);
    drain(&mut h, 1);
    let r = turn(&mut h, 2, Err(Refusal::BluetoothPin), usize::MAX, 12);
    assert_eq!(
        r,
        (Vec::new(), Some(Dropped::Refused(Refusal::BluetoothPin)))
    );
    assert!(!h.held() && !h.sending());
}

#[test]
fn a_refused_request_is_written_when_there_is_room_or_given_up_after_the_stall() {
    let mut h = Hold::new();
    assert_eq!(h.begin(Err(Refusal::UpdatePage), 100), None);
    assert!(!h.held() && h.sending());
    assert_eq!(turn(&mut h, 200, Ok(()), 0, 12), (Vec::new(), None));
    let (got, d) = turn(&mut h, 300, Ok(()), usize::MAX, 12);
    assert_eq!(
        (got, d),
        (std::vec![Refusal::UpdatePage.line().to_string()], None)
    );
    // An app has the screen: kind N.
    assert_eq!(h.begin(Err(Refusal::App), 400), None);
    let (got, _) = turn(&mut h, 410, Ok(()), usize::MAX, 12);
    assert!(got[0].contains(" N app "), "{got:?}");
    // A host that never reads gets nothing, and the line is not kept for ever.
    assert_eq!(h.begin(Err(Refusal::QrCode), 1_000), None);
    assert_eq!(turn(&mut h, 1_000, Ok(()), 0, 12).1, None);
    assert_eq!(
        turn(&mut h, 1_000 + STALL_MS, Ok(()), 0, 12).1,
        Some(Dropped::Stalled)
    );
    assert!(!h.sending());
}

#[test]
fn a_failed_render_is_a_line_of_its_own() {
    let mut h = Hold::new();
    assert!(h.begin(Ok(ALLOWED), 0).is_some());
    h.made(Err(ShotError::Build(BuildError::Memory)), 1);
    let (got, d) = turn(&mut h, 2, Ok(()), usize::MAX, 12);
    assert_eq!(d, None);
    assert_eq!(got.len(), 1);
    let (_, body) = parse(&got[0]).unwrap();
    assert!(body.contains(" N failed "), "{body}");
    assert!(!h.held());
}

#[test]
fn done_drops_the_picture_and_a_resend_after_it_finds_none() {
    let (mut h, _) = held_at(0);
    drain(&mut h, 1);
    h.done();
    assert!(!h.held() && !h.sending());
    assert_eq!(h.resend(&[(0, 0)], 2), None);
    assert_eq!(turn(&mut h, 3, Ok(()), usize::MAX, 12), (Vec::new(), None));
    // A new shot after done starts clean.
    assert_eq!(h.begin(Ok(ALLOWED), 4), Some(ALLOWED));
}

#[test]
fn a_new_shot_drops_the_old_picture_first() {
    let (mut h, _) = held_at(0);
    assert!(h.held());
    assert_eq!(h.begin(Err(Refusal::Passphrase), 5), None);
    assert!(!h.held());
}

#[test]
fn an_unread_picture_is_dropped_when_nobody_asks() {
    let (mut h, _) = held_at(0);
    drain(&mut h, 1);
    assert_eq!(turn(&mut h, HOLD_MS, Ok(()), usize::MAX, 12).1, None);
    assert_eq!(
        turn(&mut h, 1 + HOLD_MS, Ok(()), usize::MAX, 12).1,
        Some(Dropped::Idle)
    );
}

#[test]
fn a_held_picture_is_never_older_than_the_limit_whatever_is_asked() {
    let (mut h, _) = held_at(1_000);
    drain(&mut h, 1_001);
    // A resend every 20 s keeps it from going idle, but not past MAX_AGE_MS.
    let mut now = 1_001;
    let dropped = loop {
        now += 20_000;
        assert!(now - 1_000 <= MAX_AGE_MS + 20_000, "held too long");
        let (_, d) = turn(&mut h, now, Ok(()), usize::MAX, 100);
        if d.is_some() {
            break d;
        }
        assert_eq!(h.resend(&[(0, 0)], now), Some(true));
        drain(&mut h, now);
    };
    assert_eq!(dropped, Some(Dropped::Old));
    assert!(now - 1_000 >= MAX_AGE_MS);
    assert!(!h.held());
}

// ---- the rules for pages ------------------------------------------------------------------------

/// The screens of the simulator that must be refused, and why. Every other screen must be
/// allowed. A screen the simulator learns about must be decided here too: the test below fails
/// until it is, and the `match`es of `app/shot.rs` do not compile for a new page or sheet.
const REFUSED: &[(&str, Refusal)] = &[
    ("settings-bluetooth", Refusal::BluetoothPin),
    ("settings-bluetooth-pin-revealed", Refusal::BluetoothPin),
    ("settings-pin-editor", Refusal::BluetoothPin),
    ("settings-pin-shown", Refusal::BluetoothPin),
    ("settings-pin-mismatch", Refusal::BluetoothPin),
    ("settings-pin-leading-zero", Refusal::BluetoothPin),
    ("settings-pin-confirm", Refusal::BluetoothPin),
    ("settings-ble-off-confirm", Refusal::BluetoothPin),
    ("passphrase-show", Refusal::Passphrase),
    ("passphrase-confirm-word-3", Refusal::Passphrase),
    ("passphrase-confirm-wrong", Refusal::Passphrase),
    ("passphrase-confirm-word-7", Refusal::Passphrase),
    ("passphrase-abort-dialog", Refusal::Passphrase),
    ("app-waiting", Refusal::App),
    ("fw-sheet-signed", Refusal::UpdateSheet),
    ("fw-sheet-unsigned", Refusal::UpdateSheet),
    ("fw-sheet-foreign-key", Refusal::UpdateSheet),
    ("fw-sheet-downgrade", Refusal::UpdateSheet),
    ("fw-sheet-downgrade-candidate", Refusal::UpdateSheet),
    ("fw-sheet-same-version", Refusal::UpdateSheet),
    ("fw-sheet-no-key-https", Refusal::UpdateSheet),
    ("fw-sheet-http", Refusal::UpdateSheet),
    ("fw-sheet-tightest", Refusal::UpdateSheet),
    ("fw-sheet-code-partial", Refusal::UpdateSheet),
    ("fw-sheet-code-ok", Refusal::UpdateSheet),
    ("fw-sheet-code-wrong", Refusal::UpdateSheet),
    ("fw-idle", Refusal::UpdatePage),
    ("fw-idle-scrolled", Refusal::UpdatePage),
    ("fw-idle-web-on", Refusal::UpdatePage),
    ("fw-idle-ble-locked", Refusal::UpdatePage),
    ("fw-idle-ble-pin-default", Refusal::UpdatePage),
    ("fw-idle-web-qr-row", Refusal::UpdatePage),
    ("fw-web-qr", Refusal::UpdatePage),
    ("fw-web-qr-longest", Refusal::UpdatePage),
    ("fw-web-closed-wrong-codes", Refusal::UpdatePage),
    ("fw-web-closed-toast", Refusal::UpdatePage),
    ("fw-idle-hotspot-unavailable", Refusal::UpdatePage),
    ("fw-idle-hotspot-on", Refusal::UpdatePage),
    ("fw-unconfirmed", Refusal::UpdatePage),
    ("fw-checking", Refusal::UpdatePage),
    ("fw-checked-newer", Refusal::UpdatePage),
    ("fw-checked-older", Refusal::UpdatePage),
    ("fw-ask-same", Refusal::UpdatePage),
    ("fw-ask-older", Refusal::UpdatePage),
    ("fw-checked-same", Refusal::UpdatePage),
    ("fw-checked-unknown", Refusal::UpdatePage),
    ("fw-receiving-url", Refusal::UpdatePage),
    ("fw-receiving-resuming", Refusal::UpdatePage),
    ("fw-receiving-web", Refusal::UpdatePage),
    ("fw-verifying", Refusal::UpdatePage),
    ("fw-activated", Refusal::UpdatePage),
    ("fw-ask-restart", Refusal::UpdatePage),
    ("fw-ask-discard-staged", Refusal::UpdatePage),
    ("fw-failed-http", Refusal::UpdatePage),
    ("fw-failed-hash", Refusal::UpdatePage),
    ("fw-failed-no-wifi", Refusal::UpdatePage),
    ("fw-form-empty", Refusal::UpdatePage),
    ("fw-form-saved", Refusal::UpdatePage),
    ("fw-form-typed", Refusal::UpdatePage),
    ("fw-ask-discard-changes", Refusal::UpdatePage),
    ("fw-form-bottom", Refusal::UpdatePage),
];

#[test]
fn every_screen_of_the_simulator_has_a_decision() {
    let all = scenarios();
    assert!(all.len() > 200, "{} screens", all.len());
    for &(name, _) in REFUSED {
        assert!(
            all.iter().any(|(n, _)| *n == name),
            "{name} is not a screen"
        );
    }
    for (name, ui) in &all {
        let want = REFUSED.iter().find(|(n, _)| n == name).map(|&(_, r)| r);
        match (ui.shot_gate(), want) {
            (Ok(a), None) => assert!(!a.page.is_empty(), "{name}"),
            (Err(got), Some(r)) => assert_eq!(got, r, "{name}"),
            (got, want) => panic!("{name}: {got:?}, expected {want:?}"),
        }
    }
}

#[test]
fn nothing_is_rendered_for_a_refused_screen() {
    for (name, ui) in scenarios() {
        if let Err(r) = ui.shot_gate() {
            assert_eq!(
                shot::render(&ui).unwrap_err(),
                ShotError::Refused(r),
                "{name}"
            );
        }
    }
}

#[test]
fn every_allowed_screen_codes_decodes_and_matches_the_simulator() {
    let mut biggest = (0, "");
    for (name, ui) in scenarios() {
        let Ok(allowed) = ui.shot_gate() else {
            continue;
        };
        let pic = shot::render(&ui).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(pic.page(), allowed.page, "{name}");
        let raw = shot::decode(&from_lines(&pic)).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert!(
            raw == render_full(&ui),
            "{name}: the picture differs from the screen"
        );
        assert_eq!(pic.px_crc(), shot::crc32(&raw), "{name}");
        if pic.coded().len() > biggest.0 {
            biggest = (pic.coded().len(), name);
        }
    }
    std::eprintln!(
        "the largest coded picture: {} bytes ({})",
        biggest.0,
        biggest.1
    );
    assert!(
        biggest.0 < MAX_RLE * 3 / 4,
        "{biggest:?}: no headroom under the limit"
    );
}

#[test]
fn layers_print_joined_by_plus_and_none_when_empty() {
    assert_eq!(Layers::default().to_string(), "none");
    let l = Layers {
        sheet: Some("dialog:first-use"),
        fw: Some("fw:decide"),
        toast: Some("toast:message"),
        shade: true,
    };
    assert_eq!(
        l.to_string(),
        "dialog:first-use+fw:decide+toast:message+shade"
    );
    let only = Layers {
        shade: true,
        ..Layers::default()
    };
    assert_eq!(only.to_string(), "shade");
}

/// Every kind `ui state` may name for an overlay: a closed table of ids, no text of the node.
const KINDS: &[&str] = &[
    "sheet:advert",
    "sheet:message",
    "sheet:ask",
    "sheet:contact",
    "sheet:card",
    "sheet:confirm-set",
    "sheet:confirm-action",
    "sheet:restart",
    "sheet:confirm-ble-off",
    "sheet:confirm-advert",
    "dialog:first-use",
    "dialog:rollback",
    "dialog:rebuilt-rollback",
    "dialog:card-lost",
    "dialog:not-writable",
    "dialog:unreadable",
    "dialog:delete-old",
    "dialog:abort-backup",
    "fw:decide",
    "fw:ask",
    "fw:qr",
    "toast",
    "toast:message",
    "shade",
    "page:app",
    "none",
];

#[test]
fn the_layers_of_every_screen_are_kinds_from_the_closed_table() {
    let mut seen = std::collections::BTreeSet::new();
    for (name, ui) in scenarios() {
        let text = ui.layers().to_string();
        for kind in text.split('+') {
            assert!(KINDS.contains(&kind), "{name}: {text:?}");
            seen.insert(kind.to_string());
        }
    }
    // The simulator shows overlays of every family (a table that is never hit proves nothing).
    for must in [
        "none",
        "toast:message",
        "dialog:first-use",
        "fw:decide",
        "shade",
    ] {
        assert!(seen.contains(must), "no screen has {must}: {seen:?}");
    }
}

#[test]
fn a_new_ui_shows_its_splash_and_a_picture_of_it_is_made() {
    let ui = crate::Ui::new();
    assert_eq!(ui.shot_gate().unwrap().page, "splash");
    let pic = shot::render(&ui).unwrap();
    assert_eq!(pic.page(), "splash");
    assert_eq!(shot::decode(pic.coded()).unwrap(), render_full(&ui));
    assert!(pic.coded().len() <= MAX_RLE);
}

#[test]
fn a_toast_of_a_message_is_named_by_kind_and_its_text_stays_out_of_the_layers() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    assert_eq!(ui.layers().to_string(), "none");
    let (name, toast) = scenarios()
        .into_iter()
        .find(|(_, u)| u.layers().toast == Some("toast:message"))
        .expect("a screen with the toast of a message");
    let text = toast.layers().to_string();
    assert!(text.contains("toast:message"), "{name}: {text}");
    // The words of the toast are on the screen, never in the layers.
    assert!(!text.contains(' ') && text.len() < 80, "{name}: {text}");
    assert!(toast.shot_gate().is_ok(), "{name}");
    key(&mut ui, &mut n, b'o', 2000);
    assert!(
        ui.layers()
            .to_string()
            .split('+')
            .all(|k| KINDS.contains(&k))
    );
}

// ---- a shot changes nothing --------------------------------------------------------------------

#[test]
fn a_shot_leaves_the_ui_state_and_its_dirty_tracking_as_they_were() {
    // The same screens twice: one gets shots, the other none; they must stay the same.
    let shot_on = scenarios();
    let untouched = scenarios();
    for ((name, mut a), (_, mut b)) in shot_on.into_iter().zip(untouched) {
        let first = shot::render(&a);
        let again = shot::render(&a);
        assert_eq!(first, again, "{name}: two shots of one state differ");
        assert_eq!(a.screen(), b.screen(), "{name}");
        assert_eq!(a.screen_on(), b.screen_on(), "{name}");
        assert_eq!(a.next_deadline(), b.next_deadline(), "{name}");
        assert_eq!(a.layers(), b.layers(), "{name}");
        assert_eq!(a.shot_gate(), b.shot_gate(), "{name}");
        // The rectangles the panel still has to be sent are the ones there were.
        assert_eq!(
            a.take_dirty(),
            b.take_dirty(),
            "{name}: dirty tracking moved"
        );
        assert!(
            render_full(&a) == render_full(&b),
            "{name}: the drawing moved"
        );
        // And a shot after the panel was caught up finds nothing dirty.
        let _ = shot::render(&a);
        assert!(
            a.take_dirty().is_empty(),
            "{name}: a shot made the UI dirty"
        );
    }
}

// ---- the host side's decoder on the coder's output --------------------------------------------------

fn python() -> Option<std::path::PathBuf> {
    let found = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    found.then(|| std::path::PathBuf::from("python3"))
}

const HOST_TOOL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fw-esp/tools/hil/tdeck-ota/tdeck_shot.py"
);
fn transcript(ui: &crate::Ui) -> String {
    let pic = shot::render(ui).expect("an allowed screen");
    (0..=pic.last_seq())
        .map(|s| pic.line(s).unwrap().to_string())
        .collect()
}

fn screen(name: &str) -> crate::Ui {
    scenarios()
        .into_iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("no screen {name}"))
        .1
}

#[test]
fn the_python_decoder_reads_what_the_coder_writes() {
    // No python3 is a failure, not a pass: CI must have it, or the host decoder is untested.
    let py = python().expect("python3 is needed to test the host decoder (tdeck_shot.py)");
    let dir = std::env::temp_dir().join(std::format!("em-ui-shot-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for name in [
        "home",
        "chat-dm",
        "settings-display",
        "dialog-first-use",
        "apps",
    ] {
        let ui = screen(name);
        // Log lines in front of every line and in between, as the console has them.
        let mut text = String::new();
        for (i, l) in transcript(&ui).split_inclusive('\n').enumerate() {
            if i % 7 == 3 {
                text.push_str("I (4242) mesh: rx adv\r\n");
            }
            if i % 5 == 1 {
                text.push_str("W (77) wifi: beacon timeout ");
            }
            text.push_str(l);
        }
        let (input, png) = (
            dir.join(std::format!("{name}.txt")),
            dir.join(std::format!("{name}.png")),
        );
        std::fs::write(&input, text).unwrap();
        let out = std::process::Command::new(&py)
            .args(["-I", HOST_TOOL, "decode"])
            .arg(&input)
            .arg(&png)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (w, h, rgb) = crate::sim::decode_png(&std::fs::read(&png).unwrap()).expect("a png");
        assert_eq!((w, h), (320, 240), "{name}");
        assert!(
            rgb == crate::sim::to_rgb8(&render_full(&ui)),
            "{name}: the host's picture differs from the screen"
        );
    }
    // A refused screen: the host says so and writes nothing.
    let ui = screen("passphrase-show");
    let line = shot::render(&ui).unwrap_err();
    let ShotError::Refused(r) = line else {
        panic!("{line:?}")
    };
    let input = dir.join("refused.txt");
    std::fs::write(&input, r.line().as_str()).unwrap();
    let out = std::process::Command::new(&py)
        .args(["-I", HOST_TOOL, "decode"])
        .arg(&input)
        .arg(dir.join("refused.png"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("refused (passphrase)"));
    assert!(!dir.join("refused.png").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
