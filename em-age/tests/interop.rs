//! Interoperability with the reference implementations: Go `age` and Rust `rage`.
//!
//! The fixture files in `tests/fixtures` were made once with the real tools (age v1.4.0 with
//! `age-plugin-batchpass`, rage 0.13.0) and are always checked. The live tests run the tools in
//! both directions; they are ignored by default and need the tools on `PATH`:
//!
//! ```sh
//! cargo test -p em-age --test interop -- --ignored
//! ```
//!
//! A missing tool is skipped with a notice, unless `EM_AGE_REQUIRE_CLI=1`, which makes it a
//! failure. Go `age` takes the passphrase non-interactively through `age-plugin-batchpass`
//! (`AGE_PASSPHRASE`); `rage` reads it through pinentry, so the tests point
//! `PINENTRY_PROGRAM` at `tests/tools/fake-pinentry.sh`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::encrypt;
use em_age::{CHUNK_SIZE, DEFAULT_MAX_LOG_N, DEFAULT_WRITE_LOG_N, decrypt};

/// The fixtures' passphrase. A test value, not a secret.
const PASS: &str = "em-age-fixture-passphrase";

/// rage calibrates its work factor to about a second; the fixture has 20.
const RAGE_MAX_LOG_N: u8 = 22;

/// The fixtures' plaintext: `yes "em-age interop fixture" | head -c <len>`.
fn fixture_plain(len: usize) -> Vec<u8> {
    b"em-age interop fixture\n"
        .iter()
        .copied()
        .cycle()
        .take(len)
        .collect()
}

fn fixture(name: &str) -> Vec<u8> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

#[test]
fn go_age_fixtures() {
    for (name, len) in [
        ("age-go-logn10.age", 140_000),
        ("age-go-logn10-64k.age", CHUNK_SIZE),
        ("age-go-logn10-empty.age", 0),
    ] {
        let out = decrypt(&fixture(name), PASS.as_bytes(), DEFAULT_MAX_LOG_N).expect(name);
        assert_eq!(*out, fixture_plain(len), "{name}");
    }
}

#[test]
fn go_age_fixture_default_work_factor() {
    // Go age's default work factor is 18: exactly the decoder's default limit.
    let file = fixture("age-go-logn18.age");
    let out = decrypt(&file, PASS.as_bytes(), DEFAULT_MAX_LOG_N).expect("logN 18");
    assert_eq!(*out, fixture_plain(140_000));
    assert_eq!(
        decrypt(&file, PASS.as_bytes(), 17).unwrap_err(),
        em_age::AgeError::WorkFactor
    );
}

#[test]
fn rage_fixture() {
    let file = fixture("rage.age");
    assert_eq!(
        decrypt(&file, PASS.as_bytes(), DEFAULT_MAX_LOG_N).unwrap_err(),
        em_age::AgeError::WorkFactor,
        "rage's calibrated work factor is above the default limit"
    );
    let out = decrypt(&file, PASS.as_bytes(), RAGE_MAX_LOG_N).expect("rage file");
    assert_eq!(*out, fixture_plain(140_000));
}

// ---- live tests -------------------------------------------------------------------------------

/// Whether `tool` runs; if not, skip (or fail under `EM_AGE_REQUIRE_CLI=1`).
fn have(tool: &str) -> bool {
    let ok = Command::new(tool)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        assert!(
            std::env::var("EM_AGE_REQUIRE_CLI").as_deref() != Ok("1"),
            "{tool} is not on PATH"
        );
        eprintln!("NOTICE: {tool} not found on PATH, skipping");
    }
    ok
}

/// A fresh scratch directory under the system temp dir.
fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("em-age-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

fn pinentry() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tools/fake-pinentry.sh")
}

/// Runs `cmd` with the passphrase supplied the tool's scriptable way and returns its standard
/// output; panics on failure.
fn run(mut cmd: Command) -> Vec<u8> {
    cmd.env("AGE_PASSPHRASE", PASS)
        .env(
            "AGE_PASSPHRASE_WORK_FACTOR",
            DEFAULT_WRITE_LOG_N.to_string(),
        )
        .env("PINENTRY_PROGRAM", pinentry())
        .env("EM_AGE_TEST_PASS", PASS)
        .stdin(Stdio::null());
    let out = cmd.output().expect("spawn");
    assert!(
        out.status.success(),
        "{cmd:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

const LIVE_SIZES: [usize; 7] = [
    0,
    1,
    CHUNK_SIZE - 1,
    CHUNK_SIZE,
    CHUNK_SIZE + 1,
    3 * CHUNK_SIZE,
    200_003,
];

#[test]
#[ignore = "needs age and age-plugin-batchpass on PATH"]
fn live_ours_to_go_age_and_back() {
    if !have("age") || !have("age-plugin-batchpass") {
        return;
    }
    let dir = scratch("go");
    for len in LIVE_SIZES {
        let plain = common::plaintext(len, len as u64);
        let enc = dir.join(format!("ours-{len}.age"));
        std::fs::write(&enc, encrypt(&plain, PASS.as_bytes(), DEFAULT_WRITE_LOG_N)).expect("w");
        let mut c = Command::new("age");
        c.args(["-d", "-j", "batchpass"]).arg(&enc);
        let dec = run(c);
        assert_eq!(dec, plain, "age -d of {len} bytes");

        let src = dir.join(format!("plain-{len}"));
        std::fs::write(&src, &plain).expect("w");
        let theirs = dir.join(format!("go-{len}.age"));
        let mut c = Command::new("age");
        c.args(["-e", "-j", "batchpass", "-o"])
            .arg(&theirs)
            .arg(&src);
        run(c);
        let out = decrypt(
            &std::fs::read(&theirs).expect("r"),
            PASS.as_bytes(),
            DEFAULT_MAX_LOG_N,
        )
        .expect("decrypt Go age file");
        assert_eq!(*out, plain, "Go age -e of {len} bytes");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "needs rage on PATH"]
fn live_ours_to_rage_and_back() {
    if !have("rage") {
        return;
    }
    let dir = scratch("rage");
    for len in LIVE_SIZES {
        let plain = common::plaintext(len, len as u64);
        let enc = dir.join(format!("ours-{len}.age"));
        std::fs::write(&enc, encrypt(&plain, PASS.as_bytes(), DEFAULT_WRITE_LOG_N)).expect("w");
        let mut c = Command::new("rage");
        c.args(["-d"]).arg(&enc);
        let dec = run(c);
        assert_eq!(dec, plain, "rage -d of {len} bytes");
    }
    // One file the other way: rage's calibrated scrypt makes each take about a second.
    let plain = common::plaintext(CHUNK_SIZE * 2, 99);
    let src = dir.join("plain");
    std::fs::write(&src, &plain).expect("w");
    let theirs = dir.join("rage.age");
    let mut c = Command::new("rage");
    c.args(["-p", "-o"]).arg(&theirs).arg(&src);
    run(c);
    let out = decrypt(
        &std::fs::read(&theirs).expect("r"),
        PASS.as_bytes(),
        RAGE_MAX_LOG_N,
    )
    .expect("decrypt rage file");
    assert_eq!(*out, plain);
    let _ = std::fs::remove_dir_all(&dir);
}
