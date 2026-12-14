//! The handheld's update settings, `/handheld_ota` on the internal store.
//!
//! Text, at most [`FILE_MAX`] bytes, exactly:
//!
//! ```text
//! v=1
//! url=<url>
//! sha=<64 lower-case hex digits>
//! ```
//!
//! each line ending in `\n`. `<url>` is empty (no update URL set) or a URL [`parse_url`]
//! accepts. The `sha=` line is there only when an expected SHA-256 is saved: the image hash a
//! package fetched from the URL must carry before the device offers to install it unsigned or
//! signed by another key. A file in any other form (another version, extra or missing lines, CR,
//! upper-case hex, a URL that does not parse) is refused as a whole; the caller then treats it
//! as unset. The file is new with this feature and is not one of the MeshCore-compatible files.
//!
//! [`FILE_MAX`] is the mesh loop's limit for a platform file, so a URL of the full
//! [`URL_MAX`](super::url::URL_MAX) bytes cannot be saved together with an expected SHA-256
//! ([`URL_MAX_WITH_SHA`]): [`encode`] refuses that with [`FileError::TooLarge`].

use heapless::Vec;

use super::url::{UrlError, parse_url};

/// The file's path on the store.
pub const PATH: &str = "/handheld_ota";
/// Largest file, in bytes (the mesh loop's platform file limit).
pub const FILE_MAX: usize = 256;

const HEAD: &[u8] = b"v=1\nurl=";
const SHA_KEY: &[u8] = b"sha=";
/// Bytes of the `sha=` line, its newline included.
const SHA_LINE: usize = SHA_KEY.len() + 64 + 1;
/// Longest URL that still fits next to an expected SHA-256.
pub const URL_MAX_WITH_SHA: usize = FILE_MAX - HEAD.len() - 1 - SHA_LINE;

/// The stored settings, borrowing the URL from the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings<'a> {
    /// The update URL, `None` when none is set.
    pub url: Option<&'a str>,
    /// The expected image SHA-256, `None` when none is saved.
    pub sha: Option<[u8; 32]>,
}

/// Why the file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileError {
    /// Larger than [`FILE_MAX`] (or, to [`encode`], a URL too long to sit next to a SHA-256).
    TooLarge,
    /// Not `v=1\nurl=...\n[sha=...\n]`.
    Format,
    /// The stored URL does not parse.
    Url(UrlError),
}

/// Writes the file for `url` (`""`: no URL) and `sha` into `out`. The URL is checked first, so
/// a file written here always reads back. `out` is left alone on an error.
pub fn encode(
    url: &str,
    sha: Option<&[u8; 32]>,
    out: &mut Vec<u8, FILE_MAX>,
) -> Result<(), FileError> {
    if !url.is_empty() {
        parse_url(url).map_err(FileError::Url)?;
    }
    let len = HEAD.len() + url.len() + 1 + if sha.is_some() { SHA_LINE } else { 0 };
    if len > FILE_MAX {
        return Err(FileError::TooLarge);
    }
    out.clear();
    // Fits: the length was checked above.
    let mut put = |b: &[u8]| out.extend_from_slice(b).map_err(|_| FileError::TooLarge);
    put(HEAD)?;
    put(url.as_bytes())?;
    put(b"\n")?;
    if let Some(h) = sha {
        put(SHA_KEY)?;
        for b in h {
            put(&[hex_digit(b >> 4), hex_digit(b & 0xf)])?;
        }
        put(b"\n")?;
    }
    Ok(())
}

const fn hex_digit(n: u8) -> u8 {
    match n {
        0..=9 => b'0' + n,
        _ => b'a' + n - 10,
    }
}

/// A lower-case hex digit's value.
const fn hex_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// Parses exactly 64 lower-case hex digits.
pub fn parse_sha_hex(s: &[u8]) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (o, pair) in out.iter_mut().zip(s.as_chunks::<2>().0) {
        *o = (hex_value(pair[0])? << 4) | hex_value(pair[1])?;
    }
    Some(out)
}

/// Reads the file.
pub fn decode(file: &[u8]) -> Result<Settings<'_>, FileError> {
    if file.len() > FILE_MAX {
        return Err(FileError::TooLarge);
    }
    let rest = file.strip_prefix(HEAD).ok_or(FileError::Format)?;
    let nl = rest
        .iter()
        .position(|&b| b == b'\n')
        .ok_or(FileError::Format)?;
    let (url, tail) = (&rest[..nl], &rest[nl + 1..]);
    if url.contains(&b'\r') {
        return Err(FileError::Format);
    }
    let sha = if tail.is_empty() {
        None
    } else {
        let hex = tail
            .strip_prefix(SHA_KEY)
            .and_then(|t| t.strip_suffix(b"\n"))
            .ok_or(FileError::Format)?;
        Some(parse_sha_hex(hex).ok_or(FileError::Format)?)
    };
    let url = core::str::from_utf8(url).map_err(|_| FileError::Format)?;
    if url.is_empty() {
        return Ok(Settings { url: None, sha });
    }
    parse_url(url).map_err(FileError::Url)?;
    Ok(Settings {
        url: Some(url),
        sha,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pure::handheld_ota::url::URL_MAX;
    use std::format;

    const SHA: [u8; 32] = [
        0x00, 0x01, 0xab, 0xcd, 0xef, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xa0,
        0xb0, 0xc0, 0xd0, 0xe0, 0xf0, 0xff, 0xfe, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf1,
        0x23, 0x45,
    ];

    fn none(url: Option<&str>) -> Settings<'_> {
        Settings { url, sha: None }
    }

    #[test]
    fn round_trips() {
        let mut f = Vec::new();
        encode("https://example.org/t.ota", None, &mut f).unwrap();
        assert_eq!(&f[..], b"v=1\nurl=https://example.org/t.ota\n");
        assert_eq!(decode(&f), Ok(none(Some("https://example.org/t.ota"))));
        encode("", None, &mut f).unwrap();
        assert_eq!(&f[..], b"v=1\nurl=\n");
        assert_eq!(decode(&f), Ok(none(None)));
    }

    #[test]
    fn round_trips_with_a_sha() {
        let mut f = Vec::new();
        encode("https://example.org/t.ota", Some(&SHA), &mut f).unwrap();
        assert_eq!(
            &f[..],
            &b"v=1\nurl=https://example.org/t.ota\n\
               sha=0001abcdef102030405060708090a0b0c0d0e0f0fffe123456789abcdef12345\n"[..]
        );
        assert_eq!(
            decode(&f),
            Ok(Settings {
                url: Some("https://example.org/t.ota"),
                sha: Some(SHA)
            })
        );
        // A hash with no URL reads back too (it does nothing until a URL is set).
        encode("", Some(&SHA), &mut f).unwrap();
        assert_eq!(
            decode(&f),
            Ok(Settings {
                url: None,
                sha: Some(SHA)
            })
        );
    }

    #[test]
    fn the_longest_url_fits_alone_and_the_shorter_one_with_a_sha() {
        let url = format!("https://h/{}", "p".repeat(URL_MAX - 10));
        assert_eq!(url.len(), URL_MAX);
        let mut f = Vec::new();
        encode(&url, None, &mut f).unwrap();
        assert!(f.len() <= FILE_MAX);
        assert_eq!(decode(&f), Ok(none(Some(url.as_str()))));
        // Too long to sit next to a hash: refused, the file left alone.
        assert_eq!(encode(&url, Some(&SHA), &mut f), Err(FileError::TooLarge));
        assert_eq!(decode(&f), Ok(none(Some(url.as_str()))));
        let url = format!("https://h/{}", "p".repeat(URL_MAX_WITH_SHA - 10));
        encode(&url, Some(&SHA), &mut f).unwrap();
        assert_eq!(f.len(), FILE_MAX);
        assert_eq!(decode(&f).map(|s| s.sha), Ok(Some(SHA)));
        let url = format!("https://h/{}", "p".repeat(URL_MAX_WITH_SHA - 9));
        assert_eq!(encode(&url, Some(&SHA), &mut f), Err(FileError::TooLarge));
    }

    #[test]
    fn encode_refuses_bad_urls_and_leaves_out_alone() {
        let mut f = Vec::new();
        encode("https://a/", None, &mut f).unwrap();
        assert_eq!(
            encode("https://u@h/", None, &mut f),
            Err(FileError::Url(UrlError::UserInfo))
        );
        assert_eq!(&f[..], b"v=1\nurl=https://a/\n");
        let long = format!("https://h/{}", "p".repeat(URL_MAX));
        assert_eq!(
            encode(&long, None, &mut f),
            Err(FileError::Url(UrlError::TooLong))
        );
    }

    #[test]
    fn decode_refuses_other_forms() {
        let good_sha = "0001abcdef102030405060708090a0b0c0d0e0f0fffe123456789abcdef12345";
        let upper = format!("v=1\nurl=\nsha={}\n", good_sha.to_uppercase());
        let short = format!("v=1\nurl=\nsha={}\n", &good_sha[..63]);
        let long = format!("v=1\nurl=\nsha={good_sha}0\n");
        let no_nl = format!("v=1\nurl=\nsha={good_sha}");
        let extra = format!("v=1\nurl=\nsha={good_sha}\nx=1\n");
        let crlf = format!("v=1\nurl=\nsha={good_sha}\r\n");
        let twice = format!("v=1\nurl=\nsha={good_sha}\nsha={good_sha}\n");
        for bad in [
            &b""[..],
            b"v=1\n",
            b"v=1\nurl=",
            b"v=2\nurl=\n",
            b"v=1\r\nurl=\n",
            b"v=1\nurl=\r\n",
            b"v=1\nurl=https://a/\nx=1\n",
            b"v=1\nurl=https://a/\n\n",
            b"url=https://a/\nv=1\n",
            b" v=1\nurl=\n",
            b"v=1\nURL=\n",
            b"v=1\nurl=\xff\n",
            b"v=1\nurl=\nsha=\n",
            upper.as_bytes(),
            short.as_bytes(),
            long.as_bytes(),
            no_nl.as_bytes(),
            extra.as_bytes(),
            crlf.as_bytes(),
            twice.as_bytes(),
        ] {
            assert_eq!(decode(bad), Err(FileError::Format), "{bad:?}");
        }
        assert_eq!(
            decode(b"v=1\nurl=ftp://a/\n"),
            Err(FileError::Url(UrlError::Scheme))
        );
        let big = [b'a'; FILE_MAX + 1];
        assert_eq!(decode(&big), Err(FileError::TooLarge));
        // At the limit it is the form, not the size, that is wrong.
        assert_eq!(decode(&big[..FILE_MAX]), Err(FileError::Format));
    }

    #[test]
    fn sha_hex_is_strict() {
        assert_eq!(parse_sha_hex(&[b'0'; 64]), Some([0; 32]));
        assert_eq!(parse_sha_hex(&[b'f'; 64]), Some([0xff; 32]));
        assert_eq!(parse_sha_hex(&[b'0'; 63]), None);
        assert_eq!(parse_sha_hex(&[b'0'; 65]), None);
        assert_eq!(parse_sha_hex(&[b'F'; 64]), None);
        assert_eq!(parse_sha_hex(&[b'g'; 64]), None);
        assert_eq!(parse_sha_hex(b""), None);
    }
}
