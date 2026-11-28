//! Generator of the P-256 ECDH self-test table for `fw-nrf`'s `p256_selftest` image.
//!
//! Sources of the vectors:
//! - Wycheproof `ecdh_secp256r1_ecpoint_test.json` (C2SP/wycheproof, `testvectors_v1`, copy in
//!   `data/`): expected shared secrets of valid vectors are taken from the file AND checked
//!   against RustCrypto `p256`; invalid vectors are checked to be rejected by `p256`.
//! - Hand-made vectors: private keys 1, 2, n-2, n-1 against fixed peer points (expected outputs
//!   computed by RustCrypto `p256`), and invalid points the Wycheproof file does not have
//!   (coordinate >= p, the identity encoding, off-curve, a valid x aliased by `+ p`).

use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{AffinePoint, EncodedPoint, ProjectivePoint, PublicKey, Scalar};
use serde_json::Value;
use std::fmt::Write as _;

/// The Wycheproof file the table is generated from.
pub const WYCHEPROOF: &str = include_str!("../data/ecdh_secp256r1_ecpoint_test.json");
/// SHA-256 of [`WYCHEPROOF`] (also recorded in the generated header).
pub const WYCHEPROOF_SHA256: &str =
    "648f16d077caf2400d02331ca51f44744c72c799830c8d0595d0b18b6dd9f886";

/// The field prime p, big-endian.
pub const P: [u8; 32] = hex32("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff");
/// The group order n, big-endian.
pub const N: [u8; 32] = hex32("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");

/// What a case expects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// A valid point: the shared secret is `shared`.
    Valid,
    /// A valid point the LESC path must still refuse (the peer key has the local public key's X, or is the
    /// debug key, Core spec Vol 3 Part H 2.3.5.6.1); the generic SEC1 decode path accepts it.
    ValidButBleRejects,
    /// An invalid point: both paths must reject it.
    Invalid,
    /// Wycheproof "acceptable": rejecting or the `shared` value are both fine.
    Either,
}

/// One generated case.
#[derive(Clone, Debug)]
pub struct Case {
    /// `wp-<tcId>` or `x-<name>`.
    pub name: String,
    /// Private key, big-endian, in 1..=n-1.
    pub sk: [u8; 32],
    /// The peer point as given (SEC1 bytes, or `x || y` for the hand-made invalid ones).
    pub peer: Vec<u8>,
    /// Expectation.
    pub kind: Kind,
    /// Shared secret (zeros for `Invalid`).
    pub shared: [u8; 32],
}

/// Decodes 64 hex digits at compile time.
pub const fn hex32(s: &str) -> [u8; 32] {
    let b = s.as_bytes();
    assert!(b.len() == 64);
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        out[i] = (nib(b[2 * i]) << 4) | nib(b[2 * i + 1]);
        i += 1;
    }
    out
}

const fn nib(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => panic!("hex digit"),
    }
}

/// Decodes any-length hex.
pub fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex length");
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

/// A big-endian integer of any length (leading zeros allowed) as 32 bytes.
fn be32(v: &[u8]) -> [u8; 32] {
    let v: &[u8] = {
        let first = v.iter().position(|&b| b != 0).unwrap_or(v.len());
        &v[first..]
    };
    assert!(v.len() <= 32, "private key wider than 256 bits");
    let mut out = [0u8; 32];
    out[32 - v.len()..].copy_from_slice(v);
    out
}

/// The Core spec debug public key (x || y).
pub fn debug_key() -> Vec<u8> {
    let mut v = Vec::new();
    v.extend(hex32(
        "20b003d2f297be2c5e2c83a7e9f9a5b9eff49111acf4fddbcc0301480e359de6",
    ));
    v.extend(hex32(
        "dc809c49652aeb6d63329abf5a52155c766345c28fed3024741c8ed01589d28b",
    ));
    v
}

/// RustCrypto's view of a (secret, SEC1 point): the shared x-coordinate, or `None` if invalid.
pub fn reference_shared(sk: &[u8; 32], peer: &[u8]) -> Option<[u8; 32]> {
    let sk = p256::SecretKey::from_slice(sk).ok()?;
    let pk = PublicKey::from_sec1_bytes(peer).ok()?;
    let s = p256::ecdh::diffie_hellman(sk.to_nonzero_scalar(), pk.as_affine());
    Some((*s.raw_secret_bytes()).into())
}

/// `x || y` of `sk * G`.
pub fn public_xy(sk: &[u8; 32]) -> [u8; 64] {
    let sk = p256::SecretKey::from_slice(sk).expect("valid secret");
    let ep = sk.public_key().to_encoded_point(false);
    ep.as_bytes()[1..].try_into().expect("65-byte point")
}

fn sec1(xy: &[u8]) -> Vec<u8> {
    let mut v = vec![4u8];
    v.extend_from_slice(xy);
    v
}

/// Whether the LESC path refuses the peer: its X equals the local public key's X (so the local
/// key and its negation; CVE-2020-26558 errata, Core Vol 3 Part H 2.3.5.6.1) or it is the debug key.
fn is_ble_rejected(sk: &[u8; 32], peer: &[u8]) -> bool {
    peer.len() == 65
        && peer[0] == 4
        && (peer[1..33] == public_xy(sk)[..32] || peer[1..] == debug_key()[..])
}

fn wycheproof_cases() -> Vec<Case> {
    let v: Value = serde_json::from_str(WYCHEPROOF).expect("wycheproof json");
    let mut out = Vec::new();
    for g in v["testGroups"].as_array().expect("groups") {
        for t in g["tests"].as_array().expect("tests") {
            let id = t["tcId"].as_u64().expect("tcId");
            let sk = be32(&unhex(t["private"].as_str().expect("private")));
            assert!(sk != [0u8; 32] && sk < N, "wp-{id}: secret out of range");
            let peer = unhex(t["public"].as_str().expect("public"));
            let want = unhex(t["shared"].as_str().expect("shared"));
            let reference = reference_shared(&sk, &peer);
            let (kind, shared) = match t["result"].as_str().expect("result") {
                "valid" => {
                    let shared: [u8; 32] = want.as_slice().try_into().expect("32-byte shared");
                    assert_eq!(
                        reference,
                        Some(shared),
                        "wp-{id}: p256 disagrees with the file"
                    );
                    let k = if is_ble_rejected(&sk, &peer) {
                        Kind::ValidButBleRejects
                    } else {
                        Kind::Valid
                    };
                    (k, shared)
                }
                "invalid" => {
                    assert_eq!(reference, None, "wp-{id}: p256 accepted an invalid vector");
                    (Kind::Invalid, [0u8; 32])
                }
                "acceptable" => {
                    // A compressed point that p256 accepts: its shared secret is the reference.
                    let shared =
                        reference.unwrap_or_else(|| want.as_slice().try_into().expect("shared"));
                    (Kind::Either, shared)
                }
                other => panic!("wp-{id}: result {other}"),
            };
            out.push(Case {
                name: format!("wp-{id}"),
                sk,
                peer,
                kind,
                shared,
            });
        }
    }
    out
}

fn scalar_from_u64(v: u64) -> Scalar {
    Scalar::from(v)
}

fn xy_of(p: ProjectivePoint) -> Vec<u8> {
    let ep: EncodedPoint = AffinePoint::from(p).to_encoded_point(false);
    ep.as_bytes()[1..].to_vec()
}

fn extra_cases() -> Vec<Case> {
    let mut out = Vec::new();
    let g = ProjectivePoint::GENERATOR;
    let gxy = xy_of(g);
    let neg_g = xy_of(-g);
    let two_g = xy_of(g + g);
    let p1 = xy_of(g * Scalar::from(0x1234_5678_9abc_def0_u64));
    // A valid point with a small x, so that x + p still fits in 256 bits.
    let small = (1u16..)
        .find_map(|x| {
            let mut c = vec![2u8];
            c.extend_from_slice(&be32(&x.to_be_bytes()));
            PublicKey::from_sec1_bytes(&c)
                .ok()
                .map(|pk| pk.to_encoded_point(false).as_bytes()[1..].to_vec())
        })
        .expect("a small-x point");

    // Private keys at the ends of the range against fixed peers.
    let n_minus_1 = (-Scalar::ONE).to_bytes();
    let n_minus_2 = (-Scalar::ONE - Scalar::ONE).to_bytes();
    let sks: [(&str, [u8; 32]); 4] = [
        ("1", scalar_from_u64(1).to_bytes().into()),
        ("2", scalar_from_u64(2).to_bytes().into()),
        ("n-2", n_minus_2.into()),
        ("n-1", n_minus_1.into()),
    ];
    let peers: [(&str, &Vec<u8>); 5] = [
        ("G", &gxy),
        ("negG", &neg_g),
        ("2G", &two_g),
        ("P1", &p1),
        ("small-x", &small),
    ];
    for (sn, sk) in sks {
        for (pn, xy) in peers {
            let peer = sec1(xy);
            let shared = reference_shared(&sk, &peer).expect("valid peer");
            let kind = if is_ble_rejected(&sk, &peer) {
                Kind::ValidButBleRejects
            } else {
                Kind::Valid
            };
            out.push(Case {
                name: format!("x-sk{sn}-{pn}"),
                sk,
                peer,
                kind,
                shared,
            });
        }
    }
    // The debug public key as the peer: valid on the curve, refused by the LESC path.
    let sk = hex32("0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20");
    let peer = sec1(&debug_key());
    let shared = reference_shared(&sk, &peer).expect("debug key is a valid point");
    out.push(Case {
        name: "x-debug-key".into(),
        sk,
        peer,
        kind: Kind::ValidButBleRejects,
        shared,
    });

    // Invalid points (x || y), all rejected by p256 as well.
    let gx: [u8; 32] = gxy[..32].try_into().expect("x");
    let gy: [u8; 32] = gxy[32..].try_into().expect("y");
    let ff = [0xffu8; 32];
    let zero = [0u8; 32];
    let p_plus_1 = add_small(&P, 1);
    let mut gy_plus_1 = gy;
    gy_plus_1[31] ^= 1; // flips the low bit: a different y for the same x, off the curve
    let small_x: [u8; 32] = small[..32].try_into().expect("x");
    let small_y: [u8; 32] = small[32..].try_into().expect("y");
    let x_alias = add_be(&small_x, &P).expect("small x + p fits in 256 bits");
    let invalid: Vec<(&str, [u8; 32], [u8; 32])> = vec![
        ("x-eq-p", P, gy),
        ("x-eq-p+1", p_plus_1, gy),
        ("x-all-ff", ff, gy),
        ("y-eq-p", gx, P),
        ("y-all-ff", gx, ff),
        ("x-alias-plus-p", x_alias, small_y),
        ("identity-0-0", zero, zero),
        ("all-ff", ff, ff),
        ("off-curve-y-flip", gx, gy_plus_1),
        ("y-zero", gx, zero),
        ("x-eq-n", N, gy),
    ];
    let sk = hex32("c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee00c0ffee01");
    for (name, x, y) in invalid {
        let mut xy = x.to_vec();
        xy.extend_from_slice(&y);
        let peer = sec1(&xy);
        assert_eq!(
            reference_shared(&sk, &peer),
            None,
            "{name}: p256 accepted it"
        );
        out.push(Case {
            name: format!("x-{name}"),
            sk,
            peer,
            kind: Kind::Invalid,
            shared: [0; 32],
        });
    }
    out
}

/// `a + small`, big-endian; panics on overflow (p + 1 does not overflow).
fn add_small(a: &[u8; 32], small: u8) -> [u8; 32] {
    let mut s = [0u8; 32];
    s[31] = small;
    add_be(a, &s).expect("no overflow")
}

/// `a + b` big-endian, `None` on carry out of 256 bits.
fn add_be(a: &[u8; 32], b: &[u8; 32]) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let mut carry = 0u16;
    for i in (0..32).rev() {
        let s = u16::from(a[i]) + u16::from(b[i]) + carry;
        out[i] = s as u8;
        carry = s >> 8;
    }
    (carry == 0).then_some(out)
}

/// All cases, Wycheproof first.
pub fn cases() -> Vec<Case> {
    let mut v = wycheproof_cases();
    v.extend(extra_cases());
    v
}

fn bytes_lit(b: &[u8]) -> String {
    let mut s = String::from("b\"");
    for x in b {
        let _ = write!(s, "\\x{x:02x}");
    }
    s.push('"');
    s
}

/// The text of `vectors.rs`.
pub fn generate() -> String {
    let cases = cases();
    let mut s = String::new();
    s.push_str("//! GENERATED by fw-nrf/tools/p256-vectors (`cargo run`); do not edit.\n");
    s.push_str("//!\n//! Wycheproof `ecdh_secp256r1_ecpoint_test.json` (C2SP/wycheproof testvectors_v1, SHA-256\n");
    let _ = writeln!(
        s,
        "//! {WYCHEPROOF_SHA256}) plus hand-made vectors; expected outputs from RustCrypto p256."
    );
    s.push_str("\n/// What a case expects.\n#[derive(Clone, Copy, Debug, Eq, PartialEq)]\npub enum Kind {\n");
    s.push_str("    /// Valid point: the shared secret is `shared`.\n    Valid,\n");
    s.push_str("    /// Valid point that the LESC path refuses (X equal to the local public key's X, or the debug public key).\n    ValidButBleRejects,\n");
    s.push_str("    /// Invalid point: must be rejected.\n    Invalid,\n");
    s.push_str("    /// Rejecting or `shared` are both acceptable.\n    Either,\n}\n\n");
    s.push_str("/// One test case.\npub struct Case {\n    /// `wp-<tcId>` or `x-<name>`.\n    pub name: &'static str,\n");
    s.push_str("    /// Private key, big-endian.\n    pub sk: [u8; 32],\n");
    s.push_str(
        "    /// Peer point: SEC1 bytes (or `04 || x || y`).\n    pub peer: &'static [u8],\n",
    );
    s.push_str("    /// Expectation.\n    pub kind: Kind,\n    /// Expected shared secret (big-endian x).\n    pub shared: [u8; 32],\n}\n\n");
    let _ = writeln!(
        s,
        "/// The cases.\npub static CASES: [Case; {}] = [",
        cases.len()
    );
    for c in &cases {
        let _ = writeln!(
            s,
            "    Case {{ name: \"{}\", sk: *{}, peer: {}, kind: Kind::{:?}, shared: *{} }},",
            c.name,
            bytes_lit(&c.sk),
            bytes_lit(&c.peer),
            c.kind,
            bytes_lit(&c.shared)
        );
    }
    s.push_str("];\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECKED_IN: &str = include_str!("../../../src/bin/p256_selftest/vectors.rs");

    #[test]
    fn table_is_current() {
        assert!(
            CHECKED_IN == generate(),
            "fw-nrf/src/bin/p256_selftest/vectors.rs is stale: run `cargo run` in this crate to regenerate"
        );
    }

    #[test]
    fn wycheproof_file_is_the_recorded_one() {
        // A cheap guard against editing the data file without regenerating: the count.
        let v: Value = serde_json::from_str(WYCHEPROOF).expect("json");
        assert_eq!(v["numberOfTests"].as_u64(), Some(355));
        assert_eq!(wycheproof_cases().len(), 355);
    }

    #[test]
    fn constants_are_the_curve_parameters() {
        // n - 1 as a scalar encodes to N - 1; p256's modulus is N.
        let mut n_minus_1 = N;
        n_minus_1[31] -= 1;
        assert_eq!(<[u8; 32]>::from((-Scalar::ONE).to_bytes()), n_minus_1);
        // p: the field prime accepted as the *largest* x is rejected by the SEC1 decoder.
        let mut c = vec![4u8];
        c.extend_from_slice(&P);
        c.extend_from_slice(&[0; 32]);
        assert!(PublicKey::from_sec1_bytes(&c).is_err());
    }

    #[test]
    fn every_case_agrees_with_p256() {
        for c in cases() {
            let r = reference_shared(&c.sk, &c.peer);
            match c.kind {
                Kind::Valid | Kind::ValidButBleRejects => {
                    assert_eq!(r, Some(c.shared), "{}", c.name)
                }
                Kind::Invalid => assert_eq!(r, None, "{}", c.name),
                Kind::Either => assert!(r.is_none() || r == Some(c.shared), "{}", c.name),
            }
        }
    }

    #[test]
    fn negated_local_key_is_refused_by_lesc() {
        // Same X as the local key (peer = -G for secret 1, G for secret n-1): CVE-2020-26558.
        let cs = cases();
        for n in ["x-sk1-G", "x-sk1-negG", "x-skn-1-G", "x-skn-1-negG"] {
            let c = cs.iter().find(|c| c.name == n).expect("case");
            assert_eq!(c.kind, Kind::ValidButBleRejects, "{n}");
        }
        // A different X is still computed.
        let c = cs.iter().find(|c| c.name == "x-sk2-negG").expect("case");
        assert_eq!(c.kind, Kind::Valid);
    }

    #[test]
    fn range_keys_are_covered() {
        let cs = cases();
        for sk in ["1", "2", "n-2", "n-1"] {
            let n = cs
                .iter()
                .filter(|c| c.name.starts_with(&format!("x-sk{sk}-")))
                .count();
            assert_eq!(n, 5, "sk {sk}");
        }
        assert!(cs.iter().any(|c| c.kind == Kind::ValidButBleRejects));
    }
}
