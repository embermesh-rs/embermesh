//! Runs the C2SP age testkit vectors in `tests/testkit`.
//!
//! Vectors with a `passphrase` go through the public [`decrypt`](crate::decrypt). The others
//! (STREAM, header grammar, MAC) were made for an X25519 identity, which this crate does not
//! implement; they run through the same header parser and payload decoder with the file key
//! the vector records, skipping only the stanza unwrap.
//!
//! On `payload failure` the testkit asks that whatever plaintext was released match the
//! recorded hash. This decoder releases nothing on failure, which is checked instead.

use std::collections::BTreeMap;
use std::path::Path;
use std::string::String;
use std::vec::Vec;
use std::{format, fs, println};

use sha2::{Digest, Sha256};

use crate::{AgeError, DEFAULT_MAX_LOG_N, decrypt, header};

/// One vector: its textual fields and the (decompressed) age file.
struct Vector {
    fields: BTreeMap<String, Vec<String>>,
    file: Vec<u8>,
}

impl Vector {
    fn one(&self, key: &str) -> Option<&str> {
        self.fields
            .get(key)
            .and_then(|v| v.first())
            .map(String::as_str)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex16(s: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex file key");
    }
    out
}

fn load(path: &Path) -> Option<Vector> {
    let raw = fs::read(path).expect("read vector");
    let split = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .expect("blank line");
    let text = core::str::from_utf8(&raw[..split]).expect("UTF-8 fields");
    let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in text.lines() {
        let (k, v) = line.split_once(": ").expect("key: value");
        fields.entry(k.into()).or_default().push(v.into());
    }
    let known = [
        "expect",
        "payload",
        "file key",
        "identity",
        "passphrase",
        "armored",
        "comment",
        "compressed",
    ];
    if fields.keys().any(|k| !known.contains(&k.as_str())) {
        // The testkit says to ignore vectors with unknown keys.
        return None;
    }
    let body = &raw[split + 2..];
    let file = match fields.get("compressed").map(|v| v[0].as_str()) {
        None => body.to_vec(),
        Some("zlib") => miniz_oxide::inflate::decompress_to_vec_zlib(body).expect("zlib"),
        Some(other) => panic!("unknown compression {other}"),
    };
    Some(Vector { fields, file })
}

/// Runs one vector and returns the result to check against `expect`.
fn run(v: &Vector) -> Result<Vec<u8>, AgeError> {
    if let Some(passes) = v.fields.get("passphrase") {
        // With several passphrases, the first that works decides; otherwise the last error.
        let mut last = Err(AgeError::Format);
        for p in passes {
            last = decrypt(&v.file, p.as_bytes(), DEFAULT_MAX_LOG_N).map(|z| z.to_vec());
            if last.is_ok() {
                break;
            }
        }
        last
    } else {
        let h = header::parse(&v.file)?;
        let fk = unhex16(v.one("file key").expect("file key"));
        crate::decrypt::decrypt_with_file_key(&h, &fk).map(|z| z.to_vec())
    }
}

#[test]
fn c2sp_testkit() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testkit");
    let mut names: Vec<_> = fs::read_dir(&dir)
        .expect("testkit dir")
        .map(|e| e.expect("entry").file_name().into_string().expect("name"))
        .filter(|n| n != "LICENSE")
        .collect();
    names.sort();
    let mut ran = 0;
    let mut failures = Vec::new();
    for name in &names {
        let Some(v) = load(&dir.join(name)) else {
            continue;
        };
        let expect = v.one("expect").expect("expect");
        let got = run(&v);
        let ok = match (expect, &got) {
            // Armor is not supported: an armored file must be refused, never misread.
            _ if v.one("armored") == Some("yes") => got == Err(AgeError::Format),
            ("success", Ok(plain)) => {
                Some(hex(&Sha256::digest(plain)).as_str()) == v.one("payload")
            }
            ("header failure", Err(e)) => matches!(e, AgeError::Format | AgeError::WorkFactor),
            // A header with no scrypt stanza (`scrypt_uppercase`) is a format error here.
            ("no match", Err(e)) => matches!(e, AgeError::BadPassphrase | AgeError::Format),
            ("HMAC failure" | "payload failure", Err(e)) => *e == AgeError::Corrupt,
            _ => false,
        };
        let shown = got.as_ref().map(|p| p.len());
        println!("{name}: expect {expect}, got {shown:?}");
        if !ok {
            failures.push(format!("{name}: expect {expect}, got {shown:?}"));
        }
        ran += 1;
    }
    assert!(
        failures.is_empty(),
        "testkit failures:\n{}",
        failures.join("\n")
    );
    assert!(ran >= 78, "only {ran} vectors ran");
}
