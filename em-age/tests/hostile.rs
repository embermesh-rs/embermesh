//! The decoder on damaged and hostile files: every case is an error, never a panic, and never
//! a partial plaintext.

mod common;

use common::{TEST_LOG_N, encrypt, payload_start, plaintext};
use em_age::{AgeError, CHUNK_SIZE, DEFAULT_MAX_LOG_N, decrypt};

const PASS: &[u8] = b"hostile-test-pass";
const FULL: usize = CHUNK_SIZE + 16;

fn dec(file: &[u8]) -> Result<Vec<u8>, AgeError> {
    decrypt(file, PASS, DEFAULT_MAX_LOG_N).map(|z| z.to_vec())
}

/// Replaces the first occurrence of `from` with `to` in the header.
fn edit_header(file: &[u8], from: &str, to: &str) -> Vec<u8> {
    let end = payload_start(file) - 16;
    let header = core::str::from_utf8(&file[..end]).expect("ASCII");
    assert!(header.contains(from), "{from:?} not in header");
    let mut out = header.replacen(from, to, 1).into_bytes();
    out.extend_from_slice(&file[end..]);
    out
}

fn header_lines(file: &[u8]) -> Vec<String> {
    let end = payload_start(file) - 16;
    core::str::from_utf8(&file[..end])
        .expect("ASCII")
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn truncated_at_every_byte_small_file() {
    let file = encrypt(b"short plaintext", PASS, TEST_LOG_N);
    for cut in 0..file.len() {
        let r = dec(&file[..cut]);
        assert!(r.is_err(), "cut at {cut} of {}", file.len());
    }
    assert!(dec(&file).is_ok());
}

#[test]
fn truncated_multi_chunk() {
    let plain = plaintext(2 * CHUNK_SIZE + 10, 5);
    let file = encrypt(&plain, PASS, TEST_LOG_N);
    let start = payload_start(&file);
    // Around each chunk boundary, and inside each chunk.
    for cut in [
        start,
        start + 1,
        start + 15,
        start + 16,
        start + 100,
        start + FULL - 1,
        start + FULL,
        start + FULL + 1,
        start + FULL + 16,
        start + 2 * FULL - 1,
        start + 2 * FULL,
        start + 2 * FULL + 16,
        file.len() - 1,
    ] {
        assert_eq!(
            dec(&file[..cut]).unwrap_err(),
            AgeError::Corrupt,
            "cut at {cut}"
        );
    }
}

#[test]
fn missing_final_chunk() {
    // Exactly two full chunks: the second is the last. Dropping it leaves a full chunk not
    // marked last.
    let plain = plaintext(2 * CHUNK_SIZE, 6);
    let file = encrypt(&plain, PASS, TEST_LOG_N);
    let start = payload_start(&file);
    assert_eq!(file.len(), start + 2 * FULL);
    assert_eq!(dec(&file[..start + FULL]).unwrap_err(), AgeError::Corrupt);
    // A short last chunk dropped likewise.
    let plain = plaintext(CHUNK_SIZE + 5, 6);
    let file = encrypt(&plain, PASS, TEST_LOG_N);
    assert_eq!(
        dec(&file[..payload_start(&file) + FULL]).unwrap_err(),
        AgeError::Corrupt
    );
}

#[test]
fn no_chunks_at_all() {
    let file = encrypt(b"", PASS, TEST_LOG_N);
    let start = payload_start(&file);
    assert_eq!(
        file.len(),
        start + 16,
        "an empty plaintext has one empty last chunk"
    );
    assert_eq!(dec(&file[..start]).unwrap_err(), AgeError::Corrupt);
    assert!(dec(&file).expect("empty").is_empty());
}

#[test]
fn reordered_chunks() {
    let plain = plaintext(3 * CHUNK_SIZE + 9, 7);
    let file = encrypt(&plain, PASS, TEST_LOG_N);
    let s = payload_start(&file);
    let mut swapped = file[..s].to_vec();
    swapped.extend_from_slice(&file[s + FULL..s + 2 * FULL]);
    swapped.extend_from_slice(&file[s..s + FULL]);
    swapped.extend_from_slice(&file[s + 2 * FULL..]);
    assert_eq!(dec(&swapped).unwrap_err(), AgeError::Corrupt);
}

#[test]
fn duplicated_and_extra_data() {
    let plain = plaintext(CHUNK_SIZE + 9, 8);
    let file = encrypt(&plain, PASS, TEST_LOG_N);
    let s = payload_start(&file);
    let mut dup = file[..s + FULL].to_vec();
    dup.extend_from_slice(&file[s..]);
    assert_eq!(dec(&dup).unwrap_err(), AgeError::Corrupt);
    for extra in [&[0u8][..], &[0; 16], &[0; 17], &[0; FULL]] {
        let mut more = file.clone();
        more.extend_from_slice(extra);
        assert_eq!(
            dec(&more).unwrap_err(),
            AgeError::Corrupt,
            "{} extra",
            extra.len()
        );
    }
}

#[test]
fn every_byte_flip_fails() {
    let file = encrypt(b"flip me", PASS, TEST_LOG_N);
    for i in 0..file.len() {
        let mut bad = file.clone();
        bad[i] ^= 0x01;
        assert!(dec(&bad).is_err(), "flip at {i}");
    }
}

#[test]
fn chunk_from_another_file() {
    // Different RNG seeds: different file keys and payload nonces.
    let enc = |seed| {
        common::encrypt_pieces(
            &plaintext(CHUNK_SIZE + 1, seed),
            PASS,
            TEST_LOG_N,
            1000,
            seed,
        )
        .expect("encrypt")
        .0
    };
    let (a, b) = (enc(1), enc(2));
    let mut mixed = a[..payload_start(&a) + FULL].to_vec();
    mixed.extend_from_slice(&b[payload_start(&b) + FULL..]);
    assert_eq!(dec(&mixed).unwrap_err(), AgeError::Corrupt);
}

#[test]
fn extra_stanzas() {
    let file = encrypt(b"x", PASS, TEST_LOG_N);
    let lines = header_lines(&file);
    let stanza = format!("{}\n{}\n", lines[1], lines[2]);
    // A second scrypt stanza, an X25519 stanza, and an unknown one, before or after.
    for extra in [
        stanza.clone(),
        "-> X25519 aGVsbG8\nZm9v\n".to_string(),
        "-> other\n\n".to_string(),
    ] {
        let after = edit_header(&file, "\n---", &format!("\n{}---", extra));
        assert_eq!(
            dec(&after).unwrap_err(),
            AgeError::Format,
            "after: {extra:?}"
        );
        let before = edit_header(
            &file,
            "age-encryption.org/v1\n",
            &format!("age-encryption.org/v1\n{extra}"),
        );
        assert_eq!(
            dec(&before).unwrap_err(),
            AgeError::Format,
            "before: {extra:?}"
        );
    }
}

#[test]
fn not_scrypt_only() {
    let f = b"age-encryption.org/v1\n-> X25519 aGVsbG8\nZm9v\n--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n0123456789abcdef";
    assert_eq!(dec(f).unwrap_err(), AgeError::Format);
}

#[test]
fn work_factor_above_limit_is_refused_before_scrypt() {
    let file = encrypt(b"x", PASS, TEST_LOG_N);
    // logN 60 would need 2^60 KiB; it is refused by the limit, so nothing is allocated.
    let big = edit_header(&file, &format!(" {TEST_LOG_N}\n"), " 60\n");
    assert_eq!(dec(&big).unwrap_err(), AgeError::WorkFactor);
    let big = edit_header(&file, &format!(" {TEST_LOG_N}\n"), " 19\n");
    assert_eq!(dec(&big).unwrap_err(), AgeError::WorkFactor);
    // Within a raised limit but impossible for scrypt or memory: still an error, no panic.
    let r = decrypt(
        &edit_header(&file, &format!(" {TEST_LOG_N}\n"), " 200\n"),
        PASS,
        255,
    );
    assert!(
        matches!(r, Err(AgeError::WorkFactor | AgeError::Memory)),
        "{r:?}"
    );
}

#[test]
fn work_factor_syntax() {
    let file = encrypt(b"x", PASS, TEST_LOG_N);
    let from = format!(" {TEST_LOG_N}\n");
    for bad in [" 02\n", " +2\n", " 0x2\n", " 2a\n", " 0\n", " \n", " -2\n"] {
        let f = edit_header(&file, &from, bad);
        assert_eq!(dec(&f).unwrap_err(), AgeError::Format, "{bad:?}");
    }
    // A wrong but valid work factor derives a wrong key.
    let f = edit_header(&file, &from, " 3\n");
    assert_eq!(dec(&f).unwrap_err(), AgeError::BadPassphrase);
}

#[test]
fn non_canonical_base64() {
    let file = encrypt(b"x", PASS, TEST_LOG_N);
    let lines = header_lines(&file);
    let salt = lines[1].split(' ').nth(2).expect("salt").to_string();
    let body = lines[2].clone();
    let mac = lines[3][4..].to_string();
    // Padding on each field.
    for field in [&salt, &body, &mac] {
        let f = edit_header(&file, field, &format!("{field}=="));
        assert_eq!(dec(&f).unwrap_err(), AgeError::Format, "padded {field}");
    }
    // Set the unused low bits of the last character: same bytes, different text.
    for field in [&salt, &body, &mac] {
        let mut chars: Vec<u8> = field.clone().into_bytes();
        let last = chars.len() - 1;
        const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let v = ALPHA
            .iter()
            .position(|&c| c == chars[last])
            .expect("alphabet");
        chars[last] = ALPHA[v | 1];
        if chars[last] == field.as_bytes()[last] {
            chars[last] = ALPHA[v | 2];
        }
        let f = edit_header(&file, field, core::str::from_utf8(&chars).expect("ASCII"));
        assert_eq!(
            dec(&f).unwrap_err(),
            AgeError::Format,
            "non-canonical {field}"
        );
    }
    // Whitespace in a body line.
    let f = edit_header(&file, &body, &format!("{} ", body));
    assert_eq!(dec(&f).unwrap_err(), AgeError::Format);
}

#[test]
fn header_line_endings_and_version() {
    let file = encrypt(b"x", PASS, TEST_LOG_N);
    let crlf = edit_header(
        &file,
        "age-encryption.org/v1\n",
        "age-encryption.org/v1\r\n",
    );
    assert_eq!(dec(&crlf).unwrap_err(), AgeError::Format);
    let v2 = edit_header(&file, "age-encryption.org/v1", "age-encryption.org/v2");
    assert_eq!(dec(&v2).unwrap_err(), AgeError::Format);
    let armored = b"-----BEGIN AGE ENCRYPTED FILE-----\nYWdl\n-----END AGE ENCRYPTED FILE-----\n";
    assert_eq!(dec(armored).unwrap_err(), AgeError::Format);
}

#[test]
fn header_mac_tamper() {
    let file = encrypt(b"x", PASS, TEST_LOG_N);
    let lines = header_lines(&file);
    let mac = &lines[3][4..];
    let other = if mac.starts_with('A') { "B" } else { "A" };
    let f = edit_header(&file, mac, &format!("{other}{}", &mac[1..]));
    assert_eq!(dec(&f).unwrap_err(), AgeError::Corrupt);
}

#[test]
fn garbage_inputs_do_not_panic() {
    let mut rng = common::TestRng(77);
    for len in [0usize, 1, 21, 22, 23, 100, 300] {
        for _ in 0..20 {
            let mut g = plaintext(len, rand_core::Rng::next_u64(&mut rng));
            let _ = dec(&g);
            if len > 22 {
                g[..22].copy_from_slice(b"age-encryption.org/v1\n");
                let _ = dec(&g);
            }
        }
    }
}
