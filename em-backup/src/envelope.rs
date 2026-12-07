//! The 48-byte header of an encrypted backup file (`*.embackup`). The header is also the AAD of
//! the AES-256-GCM that follows; this module only encodes and parses it.
//!
//! ```text
//! 0  4  "EMBK"        4  1  version = 1     5  1  kdf = 1 (Argon2id v1.3)   6  2  reserved = 0
//! 8  4  m KiB (LE)   12  4  t (LE)         16  4  p (LE)
//! 20 16 salt         36 12  IV             48 ..  ciphertext || 16-byte tag
//! ```

use alloc::format;

use crate::{Error, ErrorKind, Result};

/// Length of the header.
pub const HEADER_LEN: usize = 48;
/// Length of the GCM tag at the end of the file.
pub const TAG_LEN: usize = 16;
/// The most memory the decoder accepts, in KiB (256 MiB). Part of the envelope format, not a
/// tuning knob: the header is untrusted input, and these three caps bound the work and the
/// memory a hostile file can make the opener spend. A file over a cap is refused whoever wrote
/// it, so every implementation (xtask, the web flasher) must use the same numbers.
pub const MAX_M_KIB: u32 = 262_144;
/// The most passes the decoder accepts. Part of the envelope format, see [`MAX_M_KIB`].
pub const MAX_T: u32 = 16;
/// The most lanes the decoder accepts. Part of the envelope format, see [`MAX_M_KIB`].
pub const MAX_P: u32 = 4;
/// The least memory version 1 allows, in KiB.
pub const MIN_M_KIB: u32 = 65_536;
/// The least passes version 1 allows.
pub const MIN_T: u32 = 3;
/// The biggest file the decoder takes.
pub const MAX_FILE: usize = 96 * 1024 * 1024;

const MAGIC: &[u8; 4] = b"EMBK";

/// The Argon2id parameters, salt and IV of an envelope (`kdf` is always 1, Argon2id v1.3).
#[derive(Clone, PartialEq, Eq)]
pub struct EnvelopeParams {
    /// Memory in KiB.
    pub m_kib: u32,
    /// Passes.
    pub t: u32,
    /// Lanes.
    pub p: u32,
    /// The Argon2 salt.
    pub salt: [u8; 16],
    /// The GCM IV.
    pub iv: [u8; 12],
}

impl core::fmt::Debug for EnvelopeParams {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "EnvelopeParams {{ m_kib: {}, t: {}, p: {} }}",
            self.m_kib, self.t, self.p
        )
    }
}

fn err(msg: impl Into<alloc::string::String>) -> Error {
    Error::new(ErrorKind::Envelope, msg)
}

/// The rules for the three numbers, for sealing and opening alike.
fn check_cost(m: u32, t: u32, p: u32) -> Result<()> {
    if !(1..=MAX_P).contains(&p) {
        return Err(err(format!("p = {p}, must be 1 to {MAX_P}")));
    }
    if !(1..=MAX_T).contains(&t) {
        return Err(err(format!("t = {t}, must be 1 to {MAX_T}")));
    }
    if m > MAX_M_KIB {
        return Err(err(format!("m = {m} KiB, over the limit {MAX_M_KIB}")));
    }
    if p.checked_mul(8).is_none_or(|min| m < min) {
        return Err(err(format!("m = {m} KiB is under 8 * p")));
    }
    if m < MIN_M_KIB || t < MIN_T {
        return Err(err(format!(
            "m = {m} KiB, t = {t}: version 1 needs m >= {MIN_M_KIB} and t >= {MIN_T}"
        )));
    }
    Ok(())
}

/// The 48 header bytes for `p`.
///
/// # Errors
///
/// The numbers break the rules of version 1: `1 <= t <= 16`, `1 <= p <= 4`,
/// `65536 <= m <= 262144`, `t >= 3`, `m >= 8 * p`.
pub fn envelope_header(p: &EnvelopeParams) -> Result<[u8; HEADER_LEN]> {
    check_cost(p.m_kib, p.t, p.p)?;
    let mut h = [0u8; HEADER_LEN];
    h[..4].copy_from_slice(MAGIC);
    h[4] = 1;
    h[5] = 1;
    h[8..12].copy_from_slice(&p.m_kib.to_le_bytes());
    h[12..16].copy_from_slice(&p.t.to_le_bytes());
    h[16..20].copy_from_slice(&p.p.to_le_bytes());
    h[20..36].copy_from_slice(&p.salt);
    h[36..48].copy_from_slice(&p.iv);
    Ok(h)
}

/// Reads the header of an envelope file. The ciphertext (with its tag) starts at
/// [`HEADER_LEN`]; the AAD is `file[..HEADER_LEN]`.
///
/// # Errors
///
/// A file over [`MAX_FILE`] or shorter than `48 + 16` bytes, a wrong magic, a version or kdf
/// other than 1, non-zero reserved bytes, or numbers that break the rules of
/// [`envelope_header`].
pub fn envelope_parse(file: &[u8]) -> Result<EnvelopeParams> {
    if file.len() > MAX_FILE {
        return Err(err("the file is too big"));
    }
    let Some((head, rest)) = file.split_first_chunk::<HEADER_LEN>() else {
        return Err(err("the file is shorter than the 48-byte header"));
    };
    if rest.len() < TAG_LEN {
        return Err(err("the file has no room for the 16-byte tag"));
    }
    if &head[..4] != MAGIC {
        return Err(err("not an EmberMesh backup file"));
    }
    if head[4] != 1 {
        return Err(err(format!("unsupported version {}", head[4])));
    }
    if head[5] != 1 {
        return Err(err(format!("unsupported kdf {}", head[5])));
    }
    if head[6] != 0 || head[7] != 0 {
        return Err(err("reserved bytes are not zero"));
    }
    let le = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    let (m_kib, t, p) = (le(8), le(12), le(16));
    check_cost(m_kib, t, p)?;
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&head[20..36]);
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&head[36..48]);
    Ok(EnvelopeParams {
        m_kib,
        t,
        p,
        salt,
        iv,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn params() -> EnvelopeParams {
        EnvelopeParams {
            m_kib: 65_536,
            t: 3,
            p: 1,
            salt: core::array::from_fn(|i| i as u8),
            iv: core::array::from_fn(|i| 0x80 + i as u8),
        }
    }

    fn file(h: [u8; HEADER_LEN]) -> Vec<u8> {
        let mut f = h.to_vec();
        f.extend_from_slice(&[0u8; TAG_LEN]);
        f
    }

    #[test]
    fn header_bytes_are_fixed() {
        let h = envelope_header(&params()).unwrap();
        assert_eq!(&h[..8], b"EMBK\x01\x01\0\0");
        assert_eq!(&h[8..12], &[0, 0, 1, 0]); // 65536 LE
        assert_eq!(&h[12..16], &[3, 0, 0, 0]);
        assert_eq!(&h[16..20], &[1, 0, 0, 0]);
        assert_eq!(h[20], 0);
        assert_eq!(h[35], 15);
        assert_eq!(h[36], 0x80);
        assert_eq!(h[47], 0x8B);
    }

    #[test]
    fn round_trip_including_the_caps() {
        for (m, t, p) in [(65_536, 3, 1), (262_144, 16, 4), (100_000, 5, 2)] {
            let q = EnvelopeParams {
                m_kib: m,
                t,
                p,
                ..params()
            };
            let f = file(envelope_header(&q).unwrap());
            assert_eq!(envelope_parse(&f).unwrap(), q);
        }
    }

    fn parse_err(f: &[u8]) -> alloc::string::String {
        use alloc::string::ToString;
        let e = envelope_parse(f).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Envelope);
        e.to_string()
    }

    #[test]
    fn the_decoder_refuses_each_bad_header() {
        let good = file(envelope_header(&params()).unwrap());
        let with = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut v = good.clone();
            f(&mut v);
            v
        };
        let set =
            |v: &mut Vec<u8>, at: usize, n: u32| v[at..at + 4].copy_from_slice(&n.to_le_bytes());
        assert!(parse_err(&with(&|v| v[0] = b'X')).contains("not an EmberMesh"));
        assert!(parse_err(&with(&|v| v[4] = 2)).contains("version"));
        assert!(parse_err(&with(&|v| v[4] = 0)).contains("version"));
        assert!(parse_err(&with(&|v| v[5] = 2)).contains("kdf"));
        assert!(parse_err(&with(&|v| v[5] = 0)).contains("kdf"));
        assert!(parse_err(&with(&|v| v[6] = 1)).contains("reserved"));
        assert!(parse_err(&with(&|v| v[7] = 1)).contains("reserved"));
        // t
        assert!(parse_err(&with(&|v| set(v, 12, 0))).contains("t = 0"));
        assert!(parse_err(&with(&|v| set(v, 12, 2))).contains("version 1 needs"));
        assert!(parse_err(&with(&|v| set(v, 12, 17))).contains("t = 17"));
        assert!(parse_err(&with(&|v| set(v, 12, u32::MAX))).contains("t ="));
        // p
        assert!(parse_err(&with(&|v| set(v, 16, 0))).contains("p = 0"));
        assert!(parse_err(&with(&|v| set(v, 16, 5))).contains("p = 5"));
        assert!(parse_err(&with(&|v| set(v, 16, u32::MAX))).contains("p ="));
        // m: under 8p, under the v1 floor, over the cap.
        assert!(
            parse_err(&with(&|v| {
                set(v, 16, 4);
                set(v, 8, 31)
            }))
            .contains("8 * p")
        );
        assert!(parse_err(&with(&|v| set(v, 8, 0))).contains("8 * p"));
        assert!(parse_err(&with(&|v| set(v, 8, 65_535))).contains("version 1 needs"));
        assert!(parse_err(&with(&|v| set(v, 8, 262_145))).contains("over the limit"));
        assert!(parse_err(&with(&|v| set(v, 8, u32::MAX))).contains("over the limit"));
    }

    #[test]
    fn the_decoder_refuses_bad_lengths() {
        let good = file(envelope_header(&params()).unwrap());
        assert!(parse_err(&[]).contains("shorter"));
        assert!(parse_err(&good[..47]).contains("shorter"));
        assert!(parse_err(&good[..48]).contains("tag"));
        assert!(parse_err(&good[..63]).contains("tag"));
        assert!(envelope_parse(&good[..64]).is_ok());
        let mut big = good.clone();
        big.resize(MAX_FILE + 1, 0);
        assert!(parse_err(&big).contains("too big"));
        big.truncate(MAX_FILE);
        assert!(envelope_parse(&big).is_ok());
    }

    #[test]
    fn the_encoder_applies_the_same_rules() {
        let bad = |m_kib, t, p| {
            envelope_header(&EnvelopeParams {
                m_kib,
                t,
                p,
                ..params()
            })
            .is_err()
        };
        assert!(bad(65_535, 3, 1));
        assert!(bad(65_536, 2, 1));
        assert!(bad(65_536, 0, 1));
        assert!(bad(65_536, 3, 0));
        assert!(bad(65_536, 17, 1));
        assert!(bad(65_536, 3, 5));
        assert!(bad(262_145, 3, 1));
        assert!(bad(0, 0, 0));
        assert!(!bad(262_144, 16, 4));
    }

    #[test]
    fn garbage_never_panics() {
        let mut x = 7u32;
        for len in 0..140 {
            let junk: Vec<u8> = (0..len)
                .map(|_| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (x >> 24) as u8
                })
                .collect();
            let _ = envelope_parse(&junk);
        }
    }
}
