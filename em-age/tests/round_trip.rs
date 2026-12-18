//! Writer to decoder round trips, the chunk layout, and the writer's error paths.

mod common;

use common::{TEST_LOG_N, TestRng, encrypt, encrypt_pieces, payload_start, plaintext};
use em_age::{
    AgeError, AgeWriter, CHUNK_SIZE, DEFAULT_MAX_LOG_N, DEFAULT_WRITE_LOG_N, MAX_WRITE_LOG_N,
    decrypt,
};
use rand_core::Rng;

const PASS: &[u8] = b"abandon-ability-able-about-above-absent-absorb-abstract";
const TAG: usize = 16;

/// Chunks the writer must produce for `len` bytes: at least one, and a full last chunk for an
/// exact multiple of the chunk size.
fn chunks_for(len: usize) -> usize {
    len.div_ceil(CHUNK_SIZE).max(1)
}

#[test]
fn round_trip_edge_sizes() {
    for len in [
        0,
        1,
        CHUNK_SIZE - 1,
        CHUNK_SIZE,
        CHUNK_SIZE + 1,
        2 * CHUNK_SIZE,
        3 * CHUNK_SIZE,
        3 * CHUNK_SIZE + 7,
    ] {
        let plain = plaintext(len, len as u64);
        let file = encrypt(&plain, PASS, TEST_LOG_N);
        let payload = file.len() - payload_start(&file);
        assert_eq!(payload, len + TAG * chunks_for(len), "layout for {len}");
        let out = decrypt(&file, PASS, DEFAULT_MAX_LOG_N).expect("decrypt");
        assert_eq!(*out, plain, "round trip of {len} bytes");
    }
}

#[test]
fn round_trip_random_sizes_and_pieces() {
    let mut rng = TestRng(0xdead_beef);
    for i in 0..12 {
        let len = (rng.next_u32() as usize) % (4 * CHUNK_SIZE);
        let piece = 1 + (rng.next_u32() as usize) % (CHUNK_SIZE + 100);
        let plain = plaintext(len, i);
        let (file, _) = encrypt_pieces(&plain, PASS, TEST_LOG_N, piece, i).expect("encrypt");
        let out = decrypt(&file, PASS, DEFAULT_MAX_LOG_N).expect("decrypt");
        assert_eq!(*out, plain, "len {len}, pieces of {piece}");
    }
}

#[test]
fn push_of_empty_slices_changes_nothing() {
    let mut out = Vec::new();
    let mut emit = |b: &[u8]| {
        out.extend_from_slice(b);
        true
    };
    let mut w = AgeWriter::new(PASS, TEST_LOG_N, &mut TestRng(3), &mut emit).expect("new");
    w.push(&[], &mut emit).expect("push");
    w.push(b"x", &mut emit).expect("push");
    w.push(&[], &mut emit).expect("push");
    w.finish(&mut emit).expect("finish");
    assert_eq!(
        *decrypt(&out, PASS, DEFAULT_MAX_LOG_N).expect("decrypt"),
        b"x"
    );
}

#[test]
fn full_chunk_waits_for_lookahead() {
    let writes = core::cell::RefCell::new(Vec::<usize>::new());
    let mut emit = |b: &[u8]| {
        writes.borrow_mut().push(b.len());
        true
    };
    let mut w = AgeWriter::new(PASS, TEST_LOG_N, &mut TestRng(4), &mut emit).expect("new");
    assert_eq!(writes.borrow().len(), 1, "header only");
    w.push(&vec![0; CHUNK_SIZE], &mut emit).expect("push");
    assert_eq!(
        writes.borrow().len(),
        1,
        "a full chunk is held until the next byte or finish"
    );
    w.push(b"y", &mut emit).expect("push");
    assert_eq!(writes.borrow()[1..], [CHUNK_SIZE + TAG]);
    w.finish(&mut emit).expect("finish");
    assert_eq!(writes.borrow()[1..], [CHUNK_SIZE + TAG, 1 + TAG]);
}

#[test]
fn writes_are_at_most_one_chunk() {
    let plain = plaintext(5 * CHUNK_SIZE + 3, 9);
    let (_, writes) = encrypt_pieces(&plain, PASS, TEST_LOG_N, 3 * CHUNK_SIZE, 9).expect("enc");
    assert!(
        writes[1..].iter().all(|&n| n <= CHUNK_SIZE + TAG),
        "{writes:?}"
    );
}

#[test]
fn header_shape() {
    let file = encrypt(b"hi", PASS, DEFAULT_WRITE_LOG_N);
    let text = core::str::from_utf8(&file[..payload_start(&file) - 16]).expect("ASCII header");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert_eq!(lines[0], "age-encryption.org/v1");
    let args: Vec<&str> = lines[1].split(' ').collect();
    assert_eq!(args[..2], ["->", "scrypt"]);
    assert_eq!(args[2].len(), 22, "16-byte salt, unpadded");
    assert_eq!(args[3], "10");
    assert_eq!(lines[2].len(), 43, "32-byte body, one short line");
    assert!(lines[3].starts_with("--- ") && lines[3].len() == 4 + 43);
    assert!(!text.contains('='));
    assert_eq!(
        *decrypt(&file, PASS, DEFAULT_MAX_LOG_N).expect("decrypt"),
        b"hi"
    );
}

#[test]
fn fresh_randomness_per_file() {
    let a = encrypt_pieces(b"same", PASS, TEST_LOG_N, 4, 1)
        .expect("enc")
        .0;
    let b = encrypt_pieces(b"same", PASS, TEST_LOG_N, 4, 2)
        .expect("enc")
        .0;
    assert_ne!(a, b);
}

#[test]
fn wrong_passphrase() {
    let file = encrypt(b"secret", PASS, TEST_LOG_N);
    assert_eq!(
        decrypt(&file, b"wrong", DEFAULT_MAX_LOG_N).unwrap_err(),
        AgeError::BadPassphrase
    );
    assert_eq!(
        decrypt(&file, b"", DEFAULT_MAX_LOG_N).unwrap_err(),
        AgeError::BadPassphrase
    );
}

#[test]
fn empty_passphrase_round_trips() {
    let file = encrypt(b"secret", b"", TEST_LOG_N);
    assert_eq!(
        *decrypt(&file, b"", DEFAULT_MAX_LOG_N).expect("decrypt"),
        b"secret"
    );
}

#[test]
fn work_factor_limits() {
    let file = encrypt(b"x", PASS, 12);
    assert_eq!(decrypt(&file, PASS, 11).unwrap_err(), AgeError::WorkFactor);
    assert_eq!(*decrypt(&file, PASS, 12).expect("at the limit"), b"x");
    assert_eq!(decrypt(&file, PASS, 0).unwrap_err(), AgeError::WorkFactor);

    let mut emit = |_: &[u8]| true;
    for bad in [0, MAX_WRITE_LOG_N + 1, u8::MAX] {
        let r = AgeWriter::new(PASS, bad, &mut TestRng(1), &mut emit);
        assert_eq!(r.unwrap_err(), AgeError::WorkFactor, "log_n {bad}");
    }
}

#[test]
fn sink_failure_on_header() {
    let mut emit = |_: &[u8]| false;
    let r = AgeWriter::new(PASS, TEST_LOG_N, &mut TestRng(1), &mut emit);
    assert_eq!(r.unwrap_err(), AgeError::Sink);
}

#[test]
fn sink_failure_on_chunk_poisons_writer() {
    let mut calls = 0;
    let mut emit = |_: &[u8]| {
        calls += 1;
        calls == 1 // header only
    };
    let mut w = AgeWriter::new(PASS, TEST_LOG_N, &mut TestRng(1), &mut emit).expect("new");
    w.push(&vec![1; CHUNK_SIZE + 1], &mut emit).unwrap_err();
    let mut ok = |_: &[u8]| true;
    assert_eq!(w.push(b"more", &mut ok).unwrap_err(), AgeError::Sink);
    assert_eq!(w.finish(&mut ok).unwrap_err(), AgeError::Sink);
}

#[test]
fn sink_failure_on_finish() {
    let mut ok = |_: &[u8]| true;
    let mut w = AgeWriter::new(PASS, TEST_LOG_N, &mut TestRng(1), &mut ok).expect("new");
    w.push(b"data", &mut ok).expect("push");
    let mut fail = |_: &[u8]| false;
    assert_eq!(w.finish(&mut fail).unwrap_err(), AgeError::Sink);
}

#[test]
fn error_display() {
    for e in [
        AgeError::Format,
        AgeError::WorkFactor,
        AgeError::BadPassphrase,
        AgeError::Corrupt,
        AgeError::Sink,
        AgeError::Memory,
    ] {
        assert!(!e.to_string().is_empty());
    }
}

/// Host reference timing for scrypt at the firmware's work factor. Run with
/// `cargo test --release -p em-age --test round_trip -- --ignored --nocapture scrypt_timing`.
#[test]
#[ignore = "timing measurement, not a check"]
fn scrypt_timing() {
    let start = std::time::Instant::now();
    let mut emit = |_: &[u8]| true;
    AgeWriter::new(PASS, DEFAULT_WRITE_LOG_N, &mut TestRng(1), &mut emit).expect("new");
    println!("scrypt logN={DEFAULT_WRITE_LOG_N}: {:?}", start.elapsed());
}
