//! The backup export stream: valid JSON Lines in order, any buffer size, deferred deletions.

mod common;

use common::*;
use em_sdstore::{Conv, Delivery, ExportMeta, LogRecord, RecordKind, SnapKind};
use serde_json::Value;
use zeroize::Zeroizing;

fn contact(n: u8) -> [u8; 152] {
    let mut c = [0u8; 152];
    c[..32].fill(n);
    c[32..32 + 6].copy_from_slice(b"Bob \"\\");
    c[32 + 6] = n;
    c[64] = 1;
    c[65] = 2;
    c[67..71].copy_from_slice(&7u32.to_le_bytes());
    c[71] = 3;
    c[72..76].copy_from_slice(&1_700_000_000u32.to_le_bytes());
    c[76..79].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
    c[140..144].copy_from_slice(&9u32.to_le_bytes());
    c[144..148].copy_from_slice(&(-45_123_456i32).to_le_bytes());
    c[148..152].copy_from_slice(&(170_000_000i32).to_le_bytes());
    c
}

fn channel(idx: u8) -> [u8; 69] {
    let mut c = [0u8; 69];
    c[0] = idx;
    c[5..5 + 6].copy_from_slice(b"Public");
    c[37..69].fill(0x42 + idx);
    c
}

fn meta(identity: bool) -> ExportMeta {
    ExportMeta {
        node_name: "Tdeck \u{1F600}".into(),
        public_key: [0x11; 32],
        firmware: "1.19.0.1".into(),
        created: 1_800_000_000,
        identity: identity.then(|| Zeroizing::new([0x77; 64])),
    }
}

fn run_export(s: &mut Store, m: ExportMeta, buf: usize) -> Vec<Value> {
    let mut ex = s.export_begin(m);
    let mut out = Vec::new();
    let mut b = vec![0u8; buf];
    loop {
        let n = s.export_fill(&mut ex, &mut b).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&b[..n]);
    }
    assert!(ex.is_done());
    let text = String::from_utf8(out).unwrap();
    assert!(text.ends_with('\n'));
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn export_has_every_line_type_in_order() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let contacts: Vec<u8> = (0..5).flat_map(contact).collect();
    s.put_snapshot(SnapKind::Contacts, &contacts).unwrap();
    let channels: Vec<u8> = (0..3).flat_map(channel).collect();
    s.put_snapshot(SnapKind::Channels, &channels).unwrap();
    while s.step().unwrap() {}
    let mut msgs: Vec<LogRecord> = (0..30).map(rec).collect();
    let mut m = LogRecord::new(RecordKind::Msg, Conv::Dm([1, 2, 3, 4, 5, 6]), 1 << 40, 5);
    m.set_text(b"line\nbreak \"quoted\" \xFF").unwrap();
    m.route = 0xFE;
    m.snr_x4 = -7;
    // Sent from the phone app through the node.
    m.outgoing = true;
    m.via_app = true;
    msgs.push(m);
    let mut d = LogRecord::new(
        RecordKind::Delivery,
        Conv::Dm([1, 2, 3, 4, 5, 6]),
        1 << 40,
        6,
    );
    d.delivery = Delivery::Acked;
    msgs.push(d);
    msgs.push(LogRecord::new(
        RecordKind::MarkRead,
        Conv::Channel(2),
        29,
        7,
    ));
    s.append(&msgs).unwrap();
    s.checkpoint().unwrap();

    for buf in [1usize, 37, 4096] {
        let lines = run_export(&mut s, meta(buf == 37), buf);
        let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
        let ident = usize::from(buf == 37);
        assert_eq!(types[0], "meta");
        if buf == 37 {
            assert_eq!(types[1], "identity");
            assert_eq!(lines[1]["private_key"], "77".repeat(64));
        } else {
            assert!(!types.contains(&"identity"));
        }
        assert!(types[1 + ident..6 + ident].iter().all(|t| *t == "contact"));
        assert!(types[6 + ident..9 + ident].iter().all(|t| *t == "channel"));
        assert_eq!(types.len(), 1 + ident + 5 + 3 + 33);
        assert_eq!(lines[0]["format"], 1);
        assert_eq!(lines[0]["node"], "Tdeck \u{1F600}");
        assert_eq!(lines[0]["public_key"], "11".repeat(32));
        let c = &lines[1 + ident];
        assert_eq!(c["name"], "Bob \"\\\u{0}".trim_end_matches('\u{0}'));
        assert_eq!(c["lat"], -45_123_456);
        assert_eq!(c["lon"], 170_000_000);
        assert_eq!(c["last_advert"], 1_700_000_000);
        assert!(c["out_path"].as_str().unwrap().starts_with("aabbcc"));
        let ch = &lines[6 + ident];
        assert_eq!(ch["name"], "Public");
        assert_eq!(ch["idx"], 0);
        assert_eq!(ch["secret"], "42".repeat(32));
        let first = &lines[9 + ident];
        assert_eq!(first["type"], "message");
        assert_eq!(first["uid"], "0");
        assert_eq!(first["text"], "message number 0");
        assert_eq!(first["direction"], "out");
        assert_eq!(first["app"], false);
        let special = &lines[9 + ident + 30];
        assert_eq!(special["text"], "line\nbreak \"quoted\" \u{FFFD}");
        assert_eq!(special["conv"], "dm:010203040506");
        assert_eq!(special["route"], "direct");
        assert_eq!(
            (special["direction"].as_str(), special["app"].as_bool()),
            (Some("out"), Some(true))
        );
        assert_eq!(special["snr"], -1.75);
        assert_eq!(special["uid"], (1u64 << 40).to_string());
        assert_eq!(lines[9 + ident + 31]["type"], "delivery");
        assert_eq!(lines[9 + ident + 31]["delivery"], "acked");
        assert_eq!(lines[9 + ident + 32]["type"], "read");
        assert_eq!(lines[9 + ident + 32]["conv"], "channel:2");
    }
}

#[test]
fn empty_store_exports_only_meta() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let lines = run_export(&mut s, meta(false), 100);
    assert_eq!(lines.len(), 1);
}

#[test]
fn deletions_wait_for_the_export_to_end() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.put_snapshot(SnapKind::Contacts, &contact(1)).unwrap();
    while s.step().unwrap() {}
    s.append(&(0..40).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    let mut ex = s.export_begin(meta(false));
    let mut buf = [0u8; 64];
    s.export_fill(&mut ex, &mut buf).unwrap();
    // A new snapshot and a prune during the export: the old snapshot file stays.
    s.put_snapshot(SnapKind::Contacts, &contact(2)).unwrap();
    while s.step().unwrap() {}
    // Less than the reserve is free, and the oldest segment would do.
    let pol = em_sdstore::Retention {
        warn_percent: 0,
        reserve_bytes: s.usage().unwrap().free_bytes + 1,
        reserve_percent: 100,
    };
    assert_eq!(s.prune(pol).unwrap(), 0);
    let snaps = emb_files(&card.image())
        .into_iter()
        .filter(|f| f.kind == 2)
        .count();
    assert_eq!(snaps, 2);
    let mut out = buf.to_vec();
    loop {
        let n = s.export_fill(&mut ex, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
        text.lines().filter(|l| l.contains("\"contact\"")).count(),
        1
    );
    assert!(
        text.contains(&"01".repeat(32)),
        "the export saw the snapshot of its start"
    );
    assert_eq!(
        text.lines().filter(|l| l.contains("\"message\"")).count(),
        40
    );
    s.export_end(ex);
    while s.step().unwrap() {}
    let snaps = emb_files(&card.image())
        .into_iter()
        .filter(|f| f.kind == 2)
        .count();
    assert_eq!(snaps, 1);
    drop(s);
    assert_eq!(fat_check(&card.image()), FatCheck::default());
}

/// Runs an export to the end and returns its lines and the damaged count.
fn export_all(s: &mut Store) -> (Vec<Value>, u32) {
    let mut ex = s.export_begin(meta(false));
    let mut out = Vec::new();
    let mut b = [0u8; 333];
    loop {
        let n = s.export_fill(&mut ex, &mut b).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&b[..n]);
    }
    let damaged = ex.damaged();
    s.export_end(ex);
    let text = String::from_utf8(out).unwrap();
    let lines = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (lines, damaged)
}

#[test]
fn damaged_committed_data_is_skipped_with_a_marker_line() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    // 10 contacts: 1524 stream bytes, 4 chunks (data 0..468, 468..940, 940..1412, 1412..1520).
    let contacts: Vec<u8> = (0..10).flat_map(contact).collect();
    s.put_snapshot(SnapKind::Contacts, &contacts).unwrap();
    s.put_snapshot(SnapKind::Channels, &channel(0)).unwrap();
    while s.step().unwrap() {}
    s.append(&(0..30).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let mut img = card.image();
    let files = emb_files(&img);
    let snap = files.iter().find(|f| f.kind == 2).unwrap();
    // Chunk 1 is block 2 of the file.
    patch_file(&mut img, &snap.path, 2 * 512 + 100, &[0xEE; 4]);
    let seg = files
        .iter()
        .find(|f| f.kind == 1 && f.generation == 1)
        .unwrap();
    // Slots 3 and 4 of the first segment (blocks 4 and 5).
    patch_file(&mut img, &seg.path, 4 * 512 + 60, &[0xEE; 4]);
    patch_file(&mut img, &seg.path, 5 * 512 + 60, &[0xEE; 4]);
    let card = Card::new(img);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();

    let (lines, damaged) = export_all(&mut s);
    assert_eq!(damaged, 2);
    let of = |t: &str| -> Vec<&Value> { lines.iter().filter(|l| l["type"] == t).collect() };
    // Contacts 3..=6 touch chunk 1; the export picks up again at contact 7.
    let names: Vec<u64> = of("contact")
        .iter()
        .map(|c| u64::from(c["public_key"].as_str().unwrap().as_bytes()[1] - b'0'))
        .collect();
    assert_eq!(names, [0, 1, 2, 7, 8, 9]);
    assert_eq!(of("channel").len(), 1);
    let d = of("damaged");
    assert_eq!(d.len(), 2);
    assert_eq!(d[0]["what"], "contacts");
    assert_eq!(
        (d[0]["from"].as_u64(), d[0]["to"].as_u64()),
        (Some(1), Some(2))
    );
    assert_eq!(d[1]["what"], "messages");
    assert_eq!(d[1]["segment"], 1);
    assert_eq!(
        (d[1]["from"].as_u64(), d[1]["to"].as_u64()),
        (Some(3), Some(5))
    );
    let uids: Vec<u64> = of("message")
        .iter()
        .map(|m| m["uid"].as_str().unwrap().parse().unwrap())
        .collect();
    let want: Vec<u64> = (0..30).filter(|u| !(3..5).contains(u)).collect();
    assert_eq!(uids, want);
}

#[test]
fn a_missing_snapshot_or_segment_file_is_one_marker_line() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let contacts: Vec<u8> = (0..10).flat_map(contact).collect();
    s.put_snapshot(SnapKind::Contacts, &contacts).unwrap();
    while s.step().unwrap() {}
    s.append(&(0..40).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let mut img = card.image();
    let files = emb_files(&img);
    let snap = files.iter().find(|f| f.kind == 2).unwrap();
    remove_file(&mut img, &snap.path);
    let seg = files
        .iter()
        .find(|f| f.kind == 1 && f.generation == 2)
        .unwrap();
    remove_file(&mut img, &seg.path);
    let card = Card::new(img);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    let (lines, damaged) = export_all(&mut s);
    assert_eq!(damaged, 2);
    let d: Vec<&Value> = lines.iter().filter(|l| l["type"] == "damaged").collect();
    assert_eq!(d[0]["what"], "contacts");
    assert_eq!(
        (d[0]["from"].as_u64(), d[0]["to"].as_u64()),
        (Some(0), Some(4))
    );
    assert_eq!(d[1]["segment"], 2);
    assert_eq!(
        (d[1]["from"].as_u64(), d[1]["to"].as_u64()),
        (Some(0), Some(16))
    );
    assert_eq!(lines.iter().filter(|l| l["type"] == "contact").count(), 0);
    assert_eq!(lines.iter().filter(|l| l["type"] == "message").count(), 24);
}
