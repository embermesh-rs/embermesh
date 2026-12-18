//! The age v1 header: the generic stanza grammar, the header MAC, and the scrypt stanza.

use alloc::vec::Vec;

use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::AgeError;
use crate::base64;

/// The first header line, without its newline.
pub(crate) const VERSION_LINE: &[u8] = b"age-encryption.org/v1";
/// Stanza lines start with this.
const STANZA_PREFIX: &[u8] = b"-> ";
/// The MAC line starts with this; the MAC covers the header through these three dashes.
const MAC_PREFIX: &[u8] = b"---";
/// Columns of a full stanza body line.
pub(crate) const BODY_COLUMNS: usize = 64;
/// Bytes of the file key.
pub(crate) const FILE_KEY_LEN: usize = 16;
/// Bytes of the header MAC (HMAC-SHA-256).
pub(crate) const MAC_LEN: usize = 32;

/// The file key that every recipient stanza wraps.
pub(crate) type FileKey = Zeroizing<[u8; FILE_KEY_LEN]>;

/// One recipient stanza, borrowed from the file except for its decoded body.
#[derive(Debug)]
pub(crate) struct Stanza<'a> {
    /// The arguments; the first is the stanza type. Never empty.
    pub args: Vec<&'a [u8]>,
    /// The decoded body.
    pub body: Vec<u8>,
}

/// A parsed header.
#[derive(Debug)]
pub(crate) struct Header<'a> {
    /// The recipient stanzas, in file order. At least one.
    pub stanzas: Vec<Stanza<'a>>,
    /// The bytes the MAC covers: from the start of the file through `---`.
    pub mac_input: &'a [u8],
    /// The MAC from the `---` line.
    pub mac: [u8; MAC_LEN],
    /// Everything after the header's final newline (payload nonce and chunks).
    pub rest: &'a [u8],
}

/// Splits one LF-terminated line off `input` at `*pos`, without the LF, and advances `*pos`
/// past it. A missing LF (a truncated header) is a format error.
fn next_line<'a>(input: &'a [u8], pos: &mut usize) -> Result<&'a [u8], AgeError> {
    let rest = input.get(*pos..).ok_or(AgeError::Format)?;
    let len = rest
        .iter()
        .position(|&b| b == b'\n')
        .ok_or(AgeError::Format)?;
    *pos += len + 1;
    Ok(&rest[..len])
}

/// Whether `arg` is a valid stanza argument: one or more visible ASCII characters.
fn is_arg(arg: &[u8]) -> bool {
    !arg.is_empty() && arg.iter().all(|&c| (0x21..=0x7e).contains(&c))
}

/// Parses the header at the start of `file` by the generic grammar (any stanza types).
///
/// Every syntax error is [`AgeError::Format`]. The MAC is not checked here.
pub(crate) fn parse(file: &[u8]) -> Result<Header<'_>, AgeError> {
    let mut pos = 0;
    if next_line(file, &mut pos)? != VERSION_LINE {
        return Err(AgeError::Format);
    }
    let mut stanzas = Vec::new();
    loop {
        let line_start = pos;
        let line = next_line(file, &mut pos)?;
        if let Some(args) = line.strip_prefix(STANZA_PREFIX) {
            let args: Vec<&[u8]> = args.split(|&c| c == b' ').collect();
            if !args.iter().all(|a| is_arg(a)) {
                return Err(AgeError::Format);
            }
            let mut body = Vec::new();
            loop {
                let body_line = next_line(file, &mut pos)?;
                if body_line.len() > BODY_COLUMNS || !base64::is_alphabet(body_line) {
                    return Err(AgeError::Format);
                }
                // A full line decodes on its own (64 is a multiple of 4). The first short line,
                // possibly empty, ends the body.
                base64::decode_append(body_line, &mut body).ok_or(AgeError::Format)?;
                if body_line.len() < BODY_COLUMNS {
                    break;
                }
            }
            stanzas.push(Stanza { args, body });
        } else if let Some(mac) = line.strip_prefix(MAC_PREFIX) {
            let mac = mac.strip_prefix(b" ").ok_or(AgeError::Format)?;
            let mac = base64::decode_exact::<MAC_LEN>(mac).ok_or(AgeError::Format)?;
            if stanzas.is_empty() {
                return Err(AgeError::Format);
            }
            return Ok(Header {
                stanzas,
                mac_input: &file[..line_start + MAC_PREFIX.len()],
                mac,
                rest: &file[pos..],
            });
        } else {
            return Err(AgeError::Format);
        }
    }
}

/// HKDF-SHA-256 with `ikm` = file key, the given salt and label, to 32 bytes.
pub(crate) fn derive(
    file_key: &[u8; FILE_KEY_LEN],
    salt: &[u8],
    info: &[u8],
) -> Zeroizing<[u8; 32]> {
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(salt), file_key)
        .expand(info, out.as_mut())
        .expect("32 bytes is a valid HKDF-SHA-256 output length");
    out
}

/// The header MAC over `mac_input` under `file_key`.
fn mac_state(file_key: &[u8; FILE_KEY_LEN], mac_input: &[u8]) -> Hmac<Sha256> {
    let key = derive(file_key, &[], b"header");
    let mut mac =
        <Hmac<Sha256> as KeyInit>::new_from_slice(key.as_ref()).expect("HMAC takes any key length");
    mac.update(mac_input);
    mac
}

/// Computes the header MAC.
pub(crate) fn compute_mac(file_key: &[u8; FILE_KEY_LEN], mac_input: &[u8]) -> [u8; MAC_LEN] {
    mac_state(file_key, mac_input)
        .finalize()
        .into_bytes()
        .into()
}

/// Checks the header MAC in constant time. A mismatch is [`AgeError::Corrupt`].
pub(crate) fn verify_mac(
    file_key: &[u8; FILE_KEY_LEN],
    header: &Header<'_>,
) -> Result<(), AgeError> {
    mac_state(file_key, header.mac_input)
        .verify_slice(&header.mac)
        .map_err(|_| AgeError::Corrupt)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n";

    fn file(stanzas: &str) -> alloc::string::String {
        alloc::format!("age-encryption.org/v1\n{stanzas}{MAC}payload")
    }

    #[test]
    fn parses_generic_stanzas() {
        let f = file("-> a b c\nZm9v\n-> x\n\n");
        let h = parse(f.as_bytes()).expect("valid header");
        assert_eq!(h.stanzas.len(), 2);
        assert_eq!(h.stanzas[0].args, [&b"a"[..], b"b", b"c"]);
        assert_eq!(h.stanzas[0].body, b"foo");
        assert!(h.stanzas[1].body.is_empty());
        assert_eq!(h.rest, b"payload");
        assert!(h.mac_input.ends_with(b"\n---"));
    }

    #[test]
    fn multi_line_body() {
        let full = "A".repeat(64);
        let f = file(&alloc::format!("-> a\n{full}\nAA\n"));
        assert_eq!(
            parse(f.as_bytes()).expect("valid").stanzas[0].body.len(),
            49
        );
        // A full line must be followed by a short one, even if empty.
        let f = file(&alloc::format!("-> a\n{full}\n\n"));
        assert_eq!(
            parse(f.as_bytes()).expect("valid").stanzas[0].body.len(),
            48
        );
        let f = file(&alloc::format!("-> a\n{full}\n"));
        assert_eq!(parse(f.as_bytes()).unwrap_err(), AgeError::Format);
    }

    #[test]
    fn rejects_bad_grammar() {
        for bad in [
            "-> \n\n",        // no arguments
            "->\n\n",         // no space
            "-> a  b\n\n",    // empty argument
            "-> a\tb\n\n",    // invalid character
            "-> a\nZm9v=\n",  // padding
            "-> a\nZh\n",     // non-canonical
            "-> a\r\nZm9v\n", // CR
            "",               // no stanza
            "x a\n\n",        // bad line start
        ] {
            assert_eq!(
                parse(file(bad).as_bytes()).unwrap_err(),
                AgeError::Format,
                "{bad:?}"
            );
        }
        assert_eq!(parse(b"").unwrap_err(), AgeError::Format);
        assert_eq!(
            parse(b"age-encryption.org/v2\n").unwrap_err(),
            AgeError::Format
        );
        let f = "age-encryption.org/v1\n-> a\n\n--- AAAA\n";
        assert_eq!(parse(f.as_bytes()).unwrap_err(), AgeError::Format);
        let f = "age-encryption.org/v1\n-> a\n\n---AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n";
        assert_eq!(parse(f.as_bytes()).unwrap_err(), AgeError::Format);
    }

    #[test]
    fn truncated_header_at_every_byte() {
        let f = file("-> a b\nZm9v\n");
        let f = f.as_bytes();
        let header_len = f.len() - b"payload".len();
        for cut in 0..header_len {
            assert_eq!(
                parse(&f[..cut]).unwrap_err(),
                AgeError::Format,
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn mac_round_trip() {
        let key = [7u8; FILE_KEY_LEN];
        let mut f = alloc::vec::Vec::from(&b"age-encryption.org/v1\n-> a\n\n---"[..]);
        let mac = compute_mac(&key, &f);
        let mut enc = [0u8; 43];
        base64::encode_into(&mac, &mut enc);
        f.push(b' ');
        f.extend_from_slice(&enc);
        f.push(b'\n');
        let h = parse(&f).expect("valid");
        assert_eq!(verify_mac(&key, &h), Ok(()));
        assert_eq!(verify_mac(&[8u8; FILE_KEY_LEN], &h), Err(AgeError::Corrupt));
    }
}
