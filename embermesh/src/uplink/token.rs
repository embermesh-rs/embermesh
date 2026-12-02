//! The authentication token a role signs with its identity key for token-login brokers.
//!
//! The role builds the whole message; the network side can only ask for a token for a slot.
//!
//! # Format
//!
//! Pinned from `@michaelhart/meshcore-decoder` 0.2.1 (`createAuthToken` and `verifyAuthToken`, the
//! library the pinned `meshcore-mqtt-broker` calls), see `test-vectors/uplink-token/`:
//!
//! ```text
//! b64url(HEADER) "." b64url(CLAIMS) "." HEX(SIG)
//! HEADER = {"alg":"Ed25519","typ":"JWT"}                     (compact, this key order)
//! CLAIMS = {"publicKey":"<64 UPPERCASE hex>","aud":"<aud>","iat":<n>,"exp":<n>}
//! SIG    = Ed25519 over the ASCII bytes of  b64url(HEADER) "." b64url(CLAIMS)   (no hashing)
//! ```
//!
//! `b64url` is the URL-safe alphabet without padding. `HEX(SIG)` is the 64-byte signature as 128
//! UPPERCASE hex digits (the verifier accepts either case; the minter emits upper). The signature
//! is the orlp/ed25519 one that `LocalIdentity::sign` produces from the expanded key, which is what
//! the verifier's WASM orlp code checks.
//!
//! The verifier does not bound the lifetime and does not check `iat` against the clock; it rejects
//! a missing or zero `iat`, and rejects a token once `now > exp` (an `exp` of zero means "never
//! expires" to it, so callers must not pass zero). The broker may also require `aud` to equal its
//! configured audience, and compares the `publicKey` claim with the user name `v1_<PUBKEY>`.
//!
//! # Audience escaping
//!
//! `aud` is written exactly as `JSON.stringify` writes a string, so a broker that reads the claim
//! back gets the same text: `"` and `\` are backslash-escaped, `\b \f \n \r \t` use their short
//! forms, other control characters below U+0020 become `\u00xx` (lower-case hex), and everything
//! else, including `/`, U+007F and non-ASCII text, is copied as raw UTF-8. Nothing is rejected;
//! an `aud` that does not fit gives [`Truncated`].

use meshcore::identity::LocalIdentity;
use zeroize::Zeroize;

use super::TOKEN_MAX;

/// The token did not fit in [`TOKEN_MAX`] bytes (or the signer is not available yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Truncated;

const HEADER_JSON: &[u8] = br#"{"alg":"Ed25519","typ":"JWT"}"#;
const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
/// The signature as hex digits.
const SIG_HEX: usize = 128;

/// Appends bytes to a buffer; every push reports [`Truncated`] instead of overflowing.
struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Out<'_> {
    fn push(&mut self, b: u8) -> Result<(), Truncated> {
        *self.buf.get_mut(self.len).ok_or(Truncated)? = b;
        self.len += 1;
        Ok(())
    }
}

/// Base64url (no padding) encoder over an [`Out`]: at most two input bytes wait in `pend`.
struct B64Sink<'a, 'b> {
    out: &'a mut Out<'b>,
    pend: [u8; 2],
    n: usize,
}

impl<'a, 'b> B64Sink<'a, 'b> {
    fn new(out: &'a mut Out<'b>) -> Self {
        Self {
            out,
            pend: [0; 2],
            n: 0,
        }
    }

    fn byte(&mut self, b: u8) -> Result<(), Truncated> {
        if self.n < 2 {
            self.pend[self.n] = b;
            self.n += 1;
            return Ok(());
        }
        let [a, c] = self.pend;
        self.n = 0;
        for i in [
            a >> 2,
            (a & 3) << 4 | c >> 4,
            (c & 15) << 2 | b >> 6,
            b & 63,
        ] {
            self.out.push(B64[usize::from(i)])?;
        }
        Ok(())
    }

    fn bytes(&mut self, s: &[u8]) -> Result<(), Truncated> {
        s.iter().try_for_each(|&b| self.byte(b))
    }

    /// Writes `s` as the body of a JSON string (no surrounding quotes), as `JSON.stringify`.
    fn json_str(&mut self, s: &str) -> Result<(), Truncated> {
        for &b in s.as_bytes() {
            match b {
                b'"' => self.bytes(b"\\\"")?,
                b'\\' => self.bytes(b"\\\\")?,
                0x08 => self.bytes(b"\\b")?,
                0x0c => self.bytes(b"\\f")?,
                b'\n' => self.bytes(b"\\n")?,
                b'\r' => self.bytes(b"\\r")?,
                b'\t' => self.bytes(b"\\t")?,
                0..0x20 => {
                    self.bytes(b"\\u00")?;
                    self.byte(HEX_LOWER[usize::from(b >> 4)])?;
                    self.byte(HEX_LOWER[usize::from(b & 15)])?;
                }
                // UTF-8 continuation and lead bytes pass through unchanged, byte by byte.
                _ => self.byte(b)?,
            }
        }
        Ok(())
    }

    fn json_u32(&mut self, v: u32) -> Result<(), Truncated> {
        let mut digits = [0u8; 10];
        let mut i = digits.len();
        let mut v = v;
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.bytes(&digits[i..])
    }

    /// Flushes the last one or two input bytes.
    fn finish(self) -> Result<(), Truncated> {
        let [a, c] = self.pend;
        match self.n {
            1 => {
                self.out.push(B64[usize::from(a >> 2)])?;
                self.out.push(B64[usize::from((a & 3) << 4)])
            }
            2 => {
                self.out.push(B64[usize::from(a >> 2)])?;
                self.out.push(B64[usize::from((a & 3) << 4 | c >> 4)])?;
                self.out.push(B64[usize::from((c & 15) << 2)])
            }
            _ => Ok(()),
        }
    }
}

/// Writes `b64url(header) "." b64url(claims) "." hex(signature)` for audience `aud`, issued at
/// `iat` and expiring at `exp` (Unix seconds), into `out` and returns its length. See the module
/// docs for the exact format and the escaping of `aud`.
///
/// The caller supplies a trusted clock: `iat` and `exp` must be non-zero (the verifier rejects a
/// zero `iat` and treats a zero `exp` as no expiry). No heap is used. The signature scratch is
/// zeroized, and on error `out` is zeroized too, so no partial token is left behind.
///
/// # Errors
///
/// [`Truncated`] if the token does not fit in `out`.
pub fn write_token(
    out: &mut [u8; TOKEN_MAX],
    id: &LocalIdentity,
    aud: &str,
    iat: u32,
    exp: u32,
) -> Result<usize, Truncated> {
    let r = build(out, id, aud, iat, exp);
    if r.is_err() {
        out.zeroize();
    }
    r
}

fn build(
    out: &mut [u8; TOKEN_MAX],
    id: &LocalIdentity,
    aud: &str,
    iat: u32,
    exp: u32,
) -> Result<usize, Truncated> {
    let mut o = Out {
        buf: &mut out[..],
        len: 0,
    };

    let mut h = B64Sink::new(&mut o);
    h.bytes(HEADER_JSON)?;
    h.finish()?;
    o.push(b'.')?;

    let mut c = B64Sink::new(&mut o);
    c.bytes(br#"{"publicKey":""#)?;
    for b in id.identity().pub_key {
        c.byte(HEX_UPPER[usize::from(b >> 4)])?;
        c.byte(HEX_UPPER[usize::from(b & 15)])?;
    }
    c.bytes(br#"","aud":""#)?;
    c.json_str(aud)?;
    c.bytes(br#"","iat":"#)?;
    c.json_u32(iat)?;
    c.bytes(br#","exp":"#)?;
    c.json_u32(exp)?;
    c.byte(b'}')?;
    c.finish()?;

    let signed = o.len;
    if TOKEN_MAX - signed < 1 + SIG_HEX {
        return Err(Truncated);
    }
    let mut sig = id.sign(&out[..signed]);
    let mut o = Out {
        buf: &mut out[..],
        len: signed,
    };
    o.push(b'.')?;
    for b in sig {
        o.push(HEX_UPPER[usize::from(b >> 4)])?;
        o.push(HEX_UPPER[usize::from(b & 15)])?;
    }
    sig.zeroize();
    Ok(o.len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::format;
    use std::string::String;
    use std::vec::Vec;

    const VECTORS: &str = include_str!("../../test-vectors/uplink-token/vectors.json");

    fn id_from_seed(hex: &str) -> LocalIdentity {
        let mut seed = [0u8; 32];
        for (i, b) in seed.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
        LocalIdentity::from_seed(&seed)
    }

    fn token(id: &LocalIdentity, aud: &str, iat: u32, exp: u32) -> Result<String, Truncated> {
        let mut out = [0u8; TOKEN_MAX];
        let n = write_token(&mut out, id, aud, iat, exp)?;
        Ok(String::from_utf8(out[..n].to_vec()).unwrap())
    }

    /// Every vector was minted and verified by the upstream decoder library (`gen.mjs`).
    #[test]
    fn matches_upstream_vectors_byte_for_byte() {
        let vectors: Vec<Value> = serde_json::from_str(VECTORS).unwrap();
        assert!(vectors.len() >= 8);
        let mut fit = 0;
        let mut too_long = 0;
        for v in &vectors {
            let name = v["name"].as_str().unwrap();
            let id = id_from_seed(v["seed"].as_str().unwrap());
            let pk: String = id
                .identity()
                .pub_key
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect();
            assert_eq!(pk, v["public_key"].as_str().unwrap(), "{name}: key");
            assert_eq!(v["upstream_verified"], Value::Bool(true), "{name}");
            let want = v["token"].as_str().unwrap();
            let got = token(
                &id,
                v["aud"].as_str().unwrap(),
                v["iat"].as_u64().unwrap().try_into().unwrap(),
                v["exp"].as_u64().unwrap().try_into().unwrap(),
            );
            if want.len() > TOKEN_MAX {
                assert_eq!(got, Err(Truncated), "{name}");
                too_long += 1;
            } else {
                assert_eq!(got.as_deref(), Ok(want), "{name}");
                fit += 1;
            }
        }
        assert_eq!((fit, too_long), (8, 1));
    }

    #[test]
    fn exactly_token_max_fits_and_one_more_does_not() {
        let vectors: Vec<Value> = serde_json::from_str(VECTORS).unwrap();
        let v = vectors.iter().find(|v| v["name"] == "fit_max").unwrap();
        let id = id_from_seed(v["seed"].as_str().unwrap());
        let aud = v["aud"].as_str().unwrap();
        assert_eq!(
            token(&id, aud, 1_700_000_000, 1_700_003_600).unwrap().len(),
            TOKEN_MAX
        );
        let longer = format!("{aud}h");
        assert_eq!(
            token(&id, &longer, 1_700_000_000, 1_700_003_600),
            Err(Truncated)
        );
    }

    #[test]
    fn truncated_wipes_the_buffer() {
        let id = id_from_seed(&"42".repeat(32));
        let mut out = [0xAAu8; TOKEN_MAX];
        let aud = "h".repeat(400);
        assert_eq!(write_token(&mut out, &id, &aud, 1, 2), Err(Truncated));
        assert!(out.iter().all(|&b| b == 0));
    }

    #[test]
    fn escapes_follow_json_stringify() {
        let id = id_from_seed(&"42".repeat(32));
        let t = token(&id, "q\"b\\s/\u{8}\u{c}\n\r\t\u{1}\u{1f}\u{7f}", 5, 6).unwrap();
        let claims = t.split('.').nth(1).unwrap();
        let json = String::from_utf8(unb64(claims)).unwrap();
        assert!(json.contains("\"aud\":\"q\\\"b\\\\s/\\b\\f\\n\\r\\t\\u0001\\u001f\u{7f}\""));
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            v["aud"].as_str().unwrap(),
            "q\"b\\s/\u{8}\u{c}\n\r\t\u{1}\u{1f}\u{7f}"
        );
        assert_eq!((v["iat"].as_u64(), v["exp"].as_u64()), (Some(5), Some(6)));
    }

    #[test]
    fn signature_verifies_over_the_signing_input() {
        let id = id_from_seed(&"07".repeat(32));
        let t = token(&id, "mqtt.example.test", 1_700_000_000, 1_700_003_600).unwrap();
        let (signed, sig_hex) = t.rsplit_once('.').unwrap();
        assert_eq!(sig_hex.len(), 128);
        assert!(
            sig_hex
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F'))
        );
        let mut sig = [0u8; 64];
        for (i, b) in sig.iter_mut().enumerate() {
            *b = u8::from_str_radix(&sig_hex[2 * i..2 * i + 2], 16).unwrap();
        }
        assert!(id.identity().verify(&sig, signed.as_bytes()));
        let mut bad = signed.as_bytes().to_vec();
        bad[40] ^= 1;
        assert!(!id.identity().verify(&sig, &bad));
        assert!(!t.contains('=') && !t.contains('+') && !t.contains('/'));
        assert_eq!(t.split('.').count(), 3);
    }

    #[test]
    fn integer_claims_have_no_padding_or_sign() {
        let id = id_from_seed(&"42".repeat(32));
        for (iat, exp, want) in [
            (1, 2, r#""iat":1,"exp":2}"#),
            (10, 100, r#""iat":10,"exp":100}"#),
            (u32::MAX, u32::MAX, r#""iat":4294967295,"exp":4294967295}"#),
        ] {
            let t = token(&id, "", iat, exp).unwrap();
            let json = String::from_utf8(unb64(t.split('.').nth(1).unwrap())).unwrap();
            assert!(json.ends_with(want), "{json}");
        }
    }

    /// Prints tokens made by `write_token` for the upstream verifier:
    /// `cargo test -p embermesh print_for_upstream_verify -- --ignored --nocapture |
    /// grep '^TOKEN ' | cut -d' ' -f2- | test-vectors/uplink-token/run.sh verify`
    #[test]
    #[ignore = "prints input for test-vectors/uplink-token/run.sh verify"]
    fn print_for_upstream_verify() {
        let id = id_from_seed(&"07".repeat(32));
        for aud in ["mqtt.example.test", "", "q\"\\\n\u{1}\u{e9}\u{1F600}"] {
            let t = token(&id, aud, 1_800_000_000, 1_800_003_600).unwrap();
            let pk: String = id
                .identity()
                .pub_key
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect();
            std::println!("TOKEN {pk} 1800000000 {t}");
        }
    }

    /// Test-only base64url decoder.
    fn unb64(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0);
        for c in s.bytes() {
            let v = B64.iter().position(|&x| x == c).unwrap() as u32;
            acc = acc << 6 | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        out
    }
}
