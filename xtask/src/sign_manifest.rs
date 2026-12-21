//! `sign-manifest` and `verify-manifest`: the Ed25519 signature of a release's `manifest.json`.
//!
//! The signature covers `b"EMBERMESH-MANIFEST-1\0"` followed by the exact bytes of the file, so
//! no canonical JSON is needed. `<file>.sig` holds the 64 signature bytes as 128 lowercase hex
//! digits and a newline. The key is a separate manifest-signing key (not the OTA key) in the
//! same seed format as `ota-keygen` writes, read with the same checks as `sign`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey};
use em_manifest::{VerifyError, from_hex_lower, message, parse_sig};

use crate::ota::{KeySource, load_key, to_hex};
use crate::{Error, Result};

/// The largest manifest read.
const MANIFEST_MAX: u64 = em_manifest::MAX_MANIFEST as u64;

/// The signature of `manifest` under `seed`.
pub fn sign_bytes(seed: &[u8; 32], manifest: &[u8]) -> Result<[u8; 64]> {
    let msg = message(manifest).map_err(|_| Error::from("out of memory"))?;
    Ok(SigningKey::from_bytes(seed).sign(&msg).to_bytes())
}

/// Checks `sig` over `manifest` against the 32-byte public key `pubkey` (the check `em-web`
/// runs in the browser: both call [`em_manifest::verify`]).
///
/// # Errors
///
/// The key is not a usable (non-weak) Ed25519 key, or the signature does not match.
pub fn verify_bytes(pubkey: &[u8; 32], manifest: &[u8], sig: &[u8; 64]) -> Result<()> {
    em_manifest::verify(pubkey, manifest, sig).map_err(|e| match e {
        VerifyError::BadKey => Error::from("the public key is not a valid Ed25519 key"),
        e => Error::from(e.to_string()),
    })
}

fn read_limited(path: &Path, max: u64) -> Result<Vec<u8>> {
    let shown = path.display();
    let io = |e: std::io::Error| Error::from(format!("{shown}: {e}"));
    let file = fs::File::open(path).map_err(io)?;
    if !file.metadata().map_err(io)?.is_file() {
        return Err(Error::from(format!("{shown} is not a regular file")));
    }
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf).map_err(io)?;
    if buf.len() as u64 > max {
        return Err(Error::from(format!("{shown} is too large")));
    }
    Ok(buf)
}

/// The path of the signature file of `file`: `<file>.sig`.
fn sig_path(file: &Path) -> PathBuf {
    let mut s = file.as_os_str().to_owned();
    s.push(".sig");
    PathBuf::from(s)
}

/// `xtask sign-manifest`: writes `<file>.sig`. Returns its path.
///
/// # Errors
///
/// No usable key (see [`load_key`]), or the file cannot be read or the signature written.
pub fn sign_file(file: &Path, key: &KeySource) -> Result<PathBuf> {
    let seed = load_key(key)?;
    let manifest = read_limited(file, MANIFEST_MAX)?;
    let sig = sign_bytes(&seed, &manifest)?;
    let out = sig_path(file);
    fs::write(&out, format!("{}\n", to_hex(&sig)))
        .map_err(|e| Error::from(format!("{}: {e}", out.display())))?;
    Ok(out)
}

/// `xtask verify-manifest`: checks `<file>.sig` against `pubkey_hex` (64 hex digits).
///
/// # Errors
///
/// The key or the `.sig` is malformed, a file cannot be read, or the signature does not match.
pub fn verify_file(pubkey_hex: &str, file: &Path) -> Result<()> {
    let pubkey = from_hex_lower::<32>(pubkey_hex.trim().to_ascii_lowercase().as_bytes())
        .ok_or("the public key is not 64 hex digits")?;
    let manifest = read_limited(file, MANIFEST_MAX)?;
    let sig = parse_sig(&read_limited(&sig_path(file), 1024)?)
        .map_err(|e| Error::from(format!("the .sig file: {e}")))?;
    verify_bytes(&pubkey, &manifest, &sig)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::{io::Write, os::unix::fs::OpenOptionsExt};

    /// Test seed, made up here; never a release key.
    const SEED: [u8; 32] = [0x3C; 32];
    const MANIFEST: &[u8] = b"{\"format\":1,\"tag\":\"v1.0.0.1-rc.1\",\"files\":[]}\n";

    fn public() -> [u8; 32] {
        SigningKey::from_bytes(&SEED).verifying_key().to_bytes()
    }

    #[cfg(unix)]
    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-sm-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        crate::platform::create_private_dir(&d).unwrap();
        d
    }

    #[test]
    fn round_trip_and_tamper() {
        let sig = sign_bytes(&SEED, MANIFEST).unwrap();
        verify_bytes(&public(), MANIFEST, &sig).unwrap();
        for i in 0..MANIFEST.len() {
            let mut m = MANIFEST.to_vec();
            m[i] ^= 1;
            assert!(verify_bytes(&public(), &m, &sig).is_err(), "byte {i}");
        }
        let mut bad = sig;
        bad[5] ^= 0x80;
        assert!(verify_bytes(&public(), MANIFEST, &bad).is_err());
        // Another key, and the empty and appended manifest.
        assert!(verify_bytes(&[7; 32], MANIFEST, &sig).is_err());
        assert!(verify_bytes(&public(), b"", &sig).is_err());
        assert!(verify_bytes(&public(), &[MANIFEST, b"\n"].concat(), &sig).is_err());
    }

    #[test]
    fn domain_is_part_of_the_message() {
        let plain = SigningKey::from_bytes(&SEED).sign(MANIFEST).to_bytes();
        assert!(verify_bytes(&public(), MANIFEST, &plain).is_err());
    }

    #[test]
    fn weak_key_refused() {
        let mut id = [0u8; 32];
        id[0] = 1;
        let e = verify_bytes(&id, MANIFEST, &[0; 64])
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a valid"), "{e}");
    }

    #[test]
    fn sig_file_format() {
        let sig = sign_bytes(&SEED, MANIFEST).unwrap();
        let text = format!("{}\n", to_hex(&sig));
        assert_eq!(text.len(), 129);
        assert_eq!(parse_sig(text.as_bytes()).unwrap(), sig);
        assert_eq!(parse_sig(text.trim_end().as_bytes()).unwrap(), sig);
        for bad in [
            text.to_uppercase(),
            format!(" {text}"),
            format!("{}\u{0}\n", &text[..127]),
            format!("{text}\n"),
            text.replace('\n', "\r\n"),
            String::new(),
        ] {
            assert!(parse_sig(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }

    /// What xtask signs, the browser's path (`em-web`) accepts: the same `.sig` text, the same
    /// domain, and a tampered manifest or `.sig` fails there too.
    #[test]
    fn em_web_verifies_what_xtask_signs() {
        let sig = sign_bytes(&SEED, MANIFEST).unwrap();
        let text = format!("{}\n", to_hex(&sig));
        let parsed = em_web::parse_manifest_sig(&text).unwrap();
        assert_eq!(parsed, sig);
        assert!(em_web::verify_manifest(&public(), MANIFEST, &parsed).unwrap());
        let mut t = MANIFEST.to_vec();
        t[2] ^= 1;
        assert!(!em_web::verify_manifest(&public(), &t, &parsed).unwrap());
        assert!(!em_web::verify_manifest(&[7; 32], MANIFEST, &parsed).unwrap());
        // The same strictness on the text.
        for bad in [
            text.to_uppercase(),
            format!("{text}\n"),
            text.replace('\n', "\r\n"),
        ] {
            assert_eq!(
                em_web::parse_manifest_sig(&bad).unwrap_err().code,
                "E_SIG",
                "{bad:?}"
            );
            assert!(parse_sig(bad.as_bytes()).is_err());
        }
        // And the other way: what em-web would accept is what verify_bytes accepts.
        assert!(verify_bytes(&public(), MANIFEST, &sig).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn files_round_trip() {
        let d = scratch("files");
        let key = d.join("key.hex");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&key)
            .unwrap()
            .write_all(format!("{}\n", to_hex(&SEED)).as_bytes())
            .unwrap();
        let m = d.join("manifest.json");
        fs::write(&m, MANIFEST).unwrap();
        let out = sign_file(&m, &KeySource::File(key.clone())).unwrap();
        assert_eq!(out, d.join("manifest.json.sig"));
        let pk = to_hex(&public());
        verify_file(&pk, &m).unwrap();
        verify_file(&pk.to_uppercase(), &m).unwrap();
        // A malformed .sig is refused, whatever the manifest.
        let sigfile = d.join("manifest.json.sig");
        let good = fs::read_to_string(&sigfile).unwrap();
        for bad in [
            good.to_uppercase(),
            format!("{good}\n"),
            format!("{} \n", good.trim_end()),
            good[..64].to_string(),
            format!("{}zz\n", &good[..126]),
            String::new(),
        ] {
            fs::write(&sigfile, &bad).unwrap();
            let e = verify_file(&pk, &m).unwrap_err().to_string();
            assert!(e.contains(".sig"), "{bad:?}: {e}");
        }
        fs::write(&sigfile, good.trim_end()).unwrap();
        verify_file(&pk, &m).unwrap();
        fs::write(&sigfile, &good).unwrap();
        // A changed manifest, a wrong key, a bad key text, a missing file.
        let mut t = MANIFEST.to_vec();
        t[3] ^= 1;
        fs::write(&m, t).unwrap();
        assert!(verify_file(&pk, &m).is_err());
        fs::write(&m, MANIFEST).unwrap();
        verify_file(&pk, &m).unwrap();
        assert!(verify_file(&"7".repeat(64), &m).is_err());
        assert!(
            verify_file("abcd", &m)
                .unwrap_err()
                .to_string()
                .contains("64 hex")
        );
        assert!(verify_file(&pk, &d.join("nope.json")).is_err());
        fs::remove_file(d.join("manifest.json.sig")).unwrap();
        assert!(verify_file(&pk, &m).is_err());
        // A missing key file writes nothing.
        let e = sign_file(&m, &KeySource::File(d.join("none"))).unwrap_err();
        assert!(!e.to_string().is_empty());
        assert!(!d.join("manifest.json.sig").exists());
        fs::remove_dir_all(&d).unwrap();
    }
}
