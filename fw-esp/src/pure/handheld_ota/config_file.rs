//! The handheld's update settings, `/handheld_ota` on the internal store.
//!
//! Text, at most [`FILE_MAX`] bytes, exactly:
//!
//! ```text
//! v=1
//! url=<url>
//! ```
//!
//! each line ending in `\n`. `<url>` is empty (no update URL set) or a URL [`parse_url`]
//! accepts. A file in any other form (another version, extra lines, CR, a URL that does not
//! parse) is refused as a whole; the caller then treats it as unset. The file is new with this
//! feature and is not one of the MeshCore-compatible files.

use heapless::Vec;

use super::url::{UrlError, parse_url};

/// The file's path on the store.
pub const PATH: &str = "/handheld_ota";
/// Largest file, in bytes.
pub const FILE_MAX: usize = 256;

const HEAD: &[u8] = b"v=1\nurl=";

/// Why the file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileError {
    /// Larger than [`FILE_MAX`].
    TooLarge,
    /// Not `v=1\nurl=...\n`.
    Format,
    /// The stored URL does not parse.
    Url(UrlError),
}

/// Writes the file for `url` (`""`: no URL) into `out`. The URL is checked first, so a file
/// written here always reads back.
pub fn encode(url: &str, out: &mut Vec<u8, FILE_MAX>) -> Result<(), FileError> {
    if !url.is_empty() {
        parse_url(url).map_err(FileError::Url)?;
    }
    out.clear();
    // The URL is at most 200 bytes, so the file is at most 209 and always fits.
    out.extend_from_slice(HEAD)
        .ok()
        .and_then(|()| out.extend_from_slice(url.as_bytes()).ok())
        .and_then(|()| out.push(b'\n').ok())
        .ok_or(FileError::TooLarge)
}

/// Reads the file: the stored URL, `None` when none is set.
pub fn decode(file: &[u8]) -> Result<Option<&str>, FileError> {
    if file.len() > FILE_MAX {
        return Err(FileError::TooLarge);
    }
    let url = file
        .strip_prefix(HEAD)
        .and_then(|r| r.strip_suffix(b"\n"))
        .ok_or(FileError::Format)?;
    if url.contains(&b'\n') || url.contains(&b'\r') {
        return Err(FileError::Format);
    }
    let url = core::str::from_utf8(url).map_err(|_| FileError::Format)?;
    if url.is_empty() {
        return Ok(None);
    }
    parse_url(url).map_err(FileError::Url)?;
    Ok(Some(url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pure::handheld_ota::url::URL_MAX;
    use std::format;

    #[test]
    fn round_trips() {
        let mut f = Vec::new();
        encode("https://example.org/t.ota", &mut f).unwrap();
        assert_eq!(&f[..], b"v=1\nurl=https://example.org/t.ota\n");
        assert_eq!(decode(&f), Ok(Some("https://example.org/t.ota")));
        encode("", &mut f).unwrap();
        assert_eq!(&f[..], b"v=1\nurl=\n");
        assert_eq!(decode(&f), Ok(None));
    }

    #[test]
    fn the_longest_url_fits() {
        let url = format!("https://h/{}", "p".repeat(URL_MAX - 10));
        assert_eq!(url.len(), URL_MAX);
        let mut f = Vec::new();
        encode(&url, &mut f).unwrap();
        assert!(f.len() <= FILE_MAX);
        assert_eq!(decode(&f), Ok(Some(url.as_str())));
    }

    #[test]
    fn encode_refuses_bad_urls_and_leaves_out_alone() {
        let mut f = Vec::new();
        encode("https://a/", &mut f).unwrap();
        assert_eq!(
            encode("https://u@h/", &mut f),
            Err(FileError::Url(UrlError::UserInfo))
        );
        assert_eq!(&f[..], b"v=1\nurl=https://a/\n");
        let long = format!("https://h/{}", "p".repeat(URL_MAX));
        assert_eq!(
            encode(&long, &mut f),
            Err(FileError::Url(UrlError::TooLong))
        );
    }

    #[test]
    fn decode_refuses_other_forms() {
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
}
