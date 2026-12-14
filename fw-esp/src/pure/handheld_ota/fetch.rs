//! The update URL's download over HTTP/1.1: the request ([`write_request`]), the server's
//! response head ([`parse_head`]), and what the downloader does with it ([`first_answer`],
//! [`resume_answer`], [`Hops`]).
//!
//! The parser is strict and refuses what it does not fully understand, never cutting or
//! guessing:
//!
//! - the head ends at the first empty line, within [`HEAD_MAX`] bytes; every line ends in CR LF
//!   (a bare CR or LF, a NUL or another control byte is refused, so is a folded line);
//! - the status line is `HTTP/1.1` or `HTTP/1.0`, a three-digit code of 100 to 599 and an
//!   optional reason;
//! - `Location`, `Content-Length`, `Content-Range` and `ETag` may each appear once (a second
//!   one, even with the same value, is refused), and must be visible ASCII;
//! - `Content-Length` is a strict decimal (no list, sign or space inside);
//! - any `Transfer-Encoding` (chunked included) and any `Content-Encoding` but `identity` are
//!   refused: the request asks for the file as it is, and the image is written byte for byte.
//!
//! Nothing here logs. `Debug` on [`Head`] hides the `Location` (a redirect target may carry a
//! token).

use core::fmt::Write as _;

use super::json::Reason;
use super::parse_decimal;
use super::resume::{FirstResponse, ResumeError, Resumed, check_resume, strong_etag};
use super::url::{LOCATION_MAX, MAX_REDIRECTS, OtaUrl, UrlError, is_redirect};

/// Longest response head, the final empty line included.
pub const HEAD_MAX: usize = 8192;
/// Room for the longest request: the request line with a path of up to [`LOCATION_MAX`] bytes,
/// the host and the fixed headers, with a `Range` and an `If-Range`.
pub const REQUEST_MAX: usize = LOCATION_MAX + 512;
/// Most times one download resumes after a stall.
pub const MAX_RESUMES: u8 = 3;
/// Time without a byte after which a download counts as stalled, ms.
pub const STALL_MS: u64 = 15_000;
/// The `User-Agent` sent (no version: the server learns nothing it does not need).
pub const USER_AGENT: &str = "EmberMesh-OTA";
/// Longest `Content-Length` value, digits.
const LENGTH_DIGITS_MAX: usize = 20;

/// Why a response head was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadError {
    /// No empty line yet: read more.
    Incomplete,
    /// No empty line within [`HEAD_MAX`] bytes.
    TooLong,
    /// Not a well-formed HTTP/1.x head.
    Malformed,
    /// `Location`, `Content-Length`, `Content-Range` or `ETag` came twice.
    Duplicate,
    /// A `Transfer-Encoding`, or a `Content-Encoding` other than `identity`.
    Encoded,
    /// A `Content-Length` that is not one strict decimal.
    Length,
}

/// A parsed response head; the values borrow the input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Head<'a> {
    /// The status code.
    pub status: u16,
    /// Bytes of the head, the final empty line included: the body starts here.
    pub len: usize,
    /// The `Location` value.
    pub location: Option<&'a str>,
    /// The `Content-Length` value (a strict decimal, checked).
    pub content_length: Option<&'a str>,
    /// The `Content-Range` value (checked by [`resume_answer`]).
    pub content_range: Option<&'a str>,
    /// The `ETag` value (only a strong one is ever used).
    pub etag: Option<&'a str>,
}

impl Head<'_> {
    /// The `Content-Length` as a number.
    pub fn length(&self) -> Option<u64> {
        self.content_length
            .and_then(|v| parse_decimal(v.as_bytes()))
    }
}

impl core::fmt::Debug for Head<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Head")
            .field("status", &self.status)
            .field("len", &self.len)
            .field("location_len", &self.location.map(str::len))
            .field("content_length", &self.length())
            .field("content_range", &self.content_range.is_some())
            .field("etag", &self.etag.is_some())
            .finish()
    }
}

/// The position of the first CR LF CR LF in `b`.
fn find_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

/// A token character (RFC 9110 `tchar`).
const fn tchar(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// A byte allowed in a header value or a reason phrase: visible ASCII, space, tab, or a byte
/// over 127 (obsolete text, only kept in values the downloader does not read).
const fn value_byte(c: u8) -> bool {
    c == b'\t' || c == b' ' || c.is_ascii_graphic() || c >= 0x80
}

/// The status code of a status line.
fn status_line(line: &[u8]) -> Result<u16, HeadError> {
    let rest = line
        .strip_prefix(b"HTTP/1.1 ")
        .or_else(|| line.strip_prefix(b"HTTP/1.0 "))
        .ok_or(HeadError::Malformed)?;
    let (code, reason) = rest.split_at_checked(3).ok_or(HeadError::Malformed)?;
    let code = parse_decimal(code)
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| (100..=599).contains(c))
        .ok_or(HeadError::Malformed)?;
    match reason.split_first() {
        None => Ok(code),
        Some((b' ', text)) if text.iter().all(|&c| value_byte(c)) => Ok(code),
        _ => Err(HeadError::Malformed),
    }
}

/// A header line's name and value (surrounding spaces and tabs taken off the value).
fn header_line(line: &[u8]) -> Result<(&[u8], &[u8]), HeadError> {
    let colon = line
        .iter()
        .position(|&c| c == b':')
        .ok_or(HeadError::Malformed)?;
    let (name, value) = (&line[..colon], &line[colon + 1..]);
    // An empty name, a space before the colon, or a folded line (starting with a space).
    if name.is_empty() || !name.iter().all(|&c| tchar(c)) {
        return Err(HeadError::Malformed);
    }
    if !value.iter().all(|&c| value_byte(c)) {
        return Err(HeadError::Malformed);
    }
    let start = value
        .iter()
        .position(|&c| c != b' ' && c != b'\t')
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|&c| c != b' ' && c != b'\t')
        .map_or(start, |i| i + 1);
    Ok((name, &value[start..end]))
}

/// `value` as text when it is visible ASCII (spaces inside allowed).
fn ascii(value: &[u8]) -> Result<&str, HeadError> {
    if value.iter().all(|&c| c == b' ' || c.is_ascii_graphic()) {
        core::str::from_utf8(value).map_err(|_| HeadError::Malformed)
    } else {
        Err(HeadError::Malformed)
    }
}

/// Stores the first value of a header that may appear once.
fn once<'a>(slot: &mut Option<&'a str>, value: &'a [u8]) -> Result<(), HeadError> {
    if slot.is_some() {
        return Err(HeadError::Duplicate);
    }
    *slot = Some(ascii(value)?);
    Ok(())
}

/// Parses the response head at the start of `buf` (see the module docs).
///
/// # Errors
///
/// [`HeadError::Incomplete`] when more bytes are needed, else why the head is refused.
pub fn parse_head(buf: &[u8]) -> Result<Head<'_>, HeadError> {
    let window = &buf[..buf.len().min(HEAD_MAX)];
    let Some(end) = find_end(window) else {
        return Err(if buf.len() >= HEAD_MAX {
            HeadError::TooLong
        } else {
            HeadError::Incomplete
        });
    };
    let head = &buf[..end];
    let mut lines = head.split(|&c| c == b'\n').map(|l| {
        // Every line but the last ends in CR before the LF split; the last one's CR LF is
        // the end marker. A CR anywhere else is refused below.
        l.strip_suffix(b"\r").unwrap_or(l)
    });
    // Each LF must have had its CR (the split above takes one CR off each line).
    let lf = head.iter().filter(|&&c| c == b'\n').count();
    let crlf = head.windows(2).filter(|w| w == b"\r\n").count();
    if lf != crlf {
        return Err(HeadError::Malformed);
    }
    let status = status_line(lines.next().ok_or(HeadError::Malformed)?)?;
    let mut h = Head {
        status,
        len: end + 4,
        location: None,
        content_length: None,
        content_range: None,
        etag: None,
    };
    for line in lines {
        if line.contains(&b'\r') {
            return Err(HeadError::Malformed);
        }
        let (name, value) = header_line(line)?;
        if name.eq_ignore_ascii_case(b"location") {
            once(&mut h.location, value)?;
        } else if name.eq_ignore_ascii_case(b"content-length") {
            if h.content_length.is_some() {
                return Err(HeadError::Duplicate);
            }
            if value.len() > LENGTH_DIGITS_MAX || parse_decimal(value).is_none() {
                return Err(HeadError::Length);
            }
            h.content_length = Some(ascii(value)?);
        } else if name.eq_ignore_ascii_case(b"content-range") {
            once(&mut h.content_range, value)?;
        } else if name.eq_ignore_ascii_case(b"etag") {
            once(&mut h.etag, value)?;
        } else if name.eq_ignore_ascii_case(b"transfer-encoding")
            || (name.eq_ignore_ascii_case(b"content-encoding")
                && !value.eq_ignore_ascii_case(b"identity"))
        {
            return Err(HeadError::Encoded);
        }
    }
    Ok(h)
}

/// A `fmt::Write` over a byte slice that fails instead of cutting.
struct Cursor<'b> {
    out: &'b mut [u8],
    at: usize,
}

impl core::fmt::Write for Cursor<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.at.checked_add(s.len()).ok_or(core::fmt::Error)?;
        let dst = self.out.get_mut(self.at..end).ok_or(core::fmt::Error)?;
        dst.copy_from_slice(s.as_bytes());
        self.at = end;
        Ok(())
    }
}

/// Writes the `GET` request for `url` into `out`, with `Range: bytes=<offset>-` and
/// `If-Range: <etag>` when `resume` is given; the request's length, or `None` when it does not
/// fit or the `ETag` is not a strong one ([`strong_etag`]: nothing unchecked reaches a request
/// line). The URL's parts were checked by its parser (visible ASCII, no CR or LF).
pub fn write_request(
    out: &mut [u8],
    url: &OtaUrl<'_>,
    resume: Option<(u64, &str)>,
) -> Option<usize> {
    let mut c = Cursor { out, at: 0 };
    write!(c, "GET {} HTTP/1.1\r\nHost: {}", url.path, url.host).ok()?;
    if url.port != url.default_port() {
        write!(c, ":{}", url.port).ok()?;
    }
    write!(
        c,
        "\r\nUser-Agent: {USER_AGENT}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n"
    )
    .ok()?;
    if let Some((offset, etag)) = resume {
        let etag = strong_etag(etag)?;
        write!(c, "Range: bytes={offset}-\r\nIf-Range: {etag}\r\n").ok()?;
    }
    c.write_str("\r\n").ok()?;
    Some(c.at)
}

/// Counts the redirects of one request: at most [`MAX_REDIRECTS`], so a loop ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hops(u8);

impl Hops {
    /// No redirect followed yet.
    pub const fn new() -> Self {
        Self(0)
    }

    /// Redirects followed.
    pub const fn count(self) -> u8 {
        self.0
    }

    /// Counts one more redirect.
    ///
    /// # Errors
    ///
    /// [`Failure::Redirects`] past [`MAX_REDIRECTS`].
    pub fn follow(&mut self) -> Result<(), Failure> {
        if self.0 >= MAX_REDIRECTS {
            return Err(Failure::Redirects);
        }
        self.0 += 1;
        Ok(())
    }
}

/// What a response to a request asks the downloader to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer<'a> {
    /// Follow the redirect to this `Location` value.
    Redirect(&'a str),
    /// The body follows.
    Body,
}

/// Why a download stopped (the network side; the package's own checks come after).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// No update URL is saved.
    NoUrl,
    /// No WiFi name is saved, or the WiFi did not come up.
    NoWifi,
    /// The host name did not resolve.
    Dns,
    /// The TCP connection failed, or the server did not answer in time.
    Connect,
    /// The TLS handshake failed.
    Tls,
    /// A fetch from a public URL was led to a local address (a redirect, or a name that
    /// resolves to one): refused, so a server cannot make the device reach its own network.
    Local,
    /// The server answered with this status where it should not.
    Status(u16),
    /// A response head was refused.
    Head(HeadError),
    /// A redirect without a `Location`.
    NoLocation,
    /// A `200` without a `Content-Length`.
    NoLength,
    /// More than [`MAX_REDIRECTS`] redirects (a loop, or a chain too long).
    Redirects,
    /// A `Location` that does not resolve to a URL the downloader takes.
    Location(UrlError),
    /// No byte for [`STALL_MS`] (or the connection closed early) and no resume possible.
    Stalled,
    /// The server did not resume as asked.
    ResumeRefused,
    /// The file on the server changed during the download.
    Changed,
}

impl Failure {
    /// The update controller's reason.
    pub const fn reason(self) -> Reason {
        match self {
            Self::NoUrl => Reason::NoUrl,
            Self::NoWifi => Reason::NoWifi,
            Self::Dns => Reason::Dns,
            Self::Connect | Self::Local => Reason::Network,
            Self::Tls => Reason::Tls,
            Self::Status(_)
            | Self::Head(_)
            | Self::NoLocation
            | Self::NoLength
            | Self::Redirects
            | Self::Location(_) => Reason::Http,
            Self::Stalled => Reason::Stalled,
            Self::ResumeRefused => Reason::ResumeRefused,
            Self::Changed => Reason::Changed,
        }
    }

    /// The server's status, when that is the reason.
    pub const fn http_status(self) -> Option<u16> {
        match self {
            Self::Status(s) => Some(s),
            _ => None,
        }
    }
}

/// What to do with the response to a plain `GET`: follow a redirect, or read the body of a
/// `200` with a `Content-Length`.
///
/// # Errors
///
/// [`Failure::NoLocation`], [`Failure::NoLength`], or [`Failure::Status`] for any other status
/// (a `206` to a request without a range included).
pub fn first_answer<'a>(h: &Head<'a>) -> Result<Answer<'a>, Failure> {
    if is_redirect(h.status) {
        return h.location.map(Answer::Redirect).ok_or(Failure::NoLocation);
    }
    if h.status != 200 {
        return Err(Failure::Status(h.status));
    }
    if h.length().is_none() {
        return Err(Failure::NoLength);
    }
    Ok(Answer::Body)
}

/// What to do with the response to a resumed request at `offset`: follow a redirect (the
/// resume walks the redirects again from the saved URL, as their targets may have expired), or
/// read the rest of the same file. Returns the bytes still to come.
///
/// # Errors
///
/// [`Failure::Changed`] when the server names another `ETag` (on a `206`, or on a `200` with a
/// strong `ETag` other than the first one: `If-Range` sent the whole new file);
/// [`Failure::NoLocation`]; [`Failure::ResumeRefused`] for anything else that is not exactly
/// the rest of the file (a `200` that ignored the range, another status, a wrong range or
/// length).
pub fn resume_answer<'a>(
    first: &FirstResponse<'_>,
    offset: u64,
    h: &Head<'a>,
) -> Result<Result<Answer<'a>, u64>, Failure> {
    if is_redirect(h.status) {
        return h
            .location
            .map(|l| Ok(Answer::Redirect(l)))
            .ok_or(Failure::NoLocation);
    }
    let r = Resumed {
        status: h.status,
        content_range: h.content_range,
        content_length: h.content_length,
        etag: h.etag,
    };
    match check_resume(first, offset, &r) {
        Ok(rest) => Ok(Err(rest)),
        Err(ResumeError::Etag) => Err(Failure::Changed),
        Err(ResumeError::Status)
            if h.status == 200
                && h.etag.and_then(strong_etag).is_some()
                && h.etag != first.etag.and_then(strong_etag) =>
        {
            Err(Failure::Changed)
        }
        Err(_) => Err(Failure::ResumeRefused),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pure::handheld_ota::url::{parse_hop, parse_url};
    use std::format;
    use std::string::String;
    use std::vec::Vec;

    fn head(s: &str) -> Result<Head<'_>, HeadError> {
        parse_head(s.as_bytes())
    }

    #[test]
    fn parses_a_plain_200() {
        let raw =
            "HTTP/1.1 200 OK\r\nContent-Length: 1234\r\nETag: \"abc\"\r\nServer: x\r\n\r\nBODY";
        let h = head(raw).unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(&raw[h.len..], "BODY");
        assert_eq!(h.length(), Some(1234));
        assert_eq!(h.etag, Some("\"abc\""));
        assert_eq!(h.location, None);
        assert_eq!(first_answer(&h), Ok(Answer::Body));
    }

    #[test]
    fn names_are_case_insensitive_and_values_trimmed() {
        let h =
            head("HTTP/1.0 302 Found\r\nLOCATION: \t/next \r\ncontent-LENGTH:0\r\n\r\n").unwrap();
        assert_eq!(h.location, Some("/next"));
        assert_eq!(h.length(), Some(0));
        assert_eq!(first_answer(&h), Ok(Answer::Redirect("/next")));
    }

    #[test]
    fn status_lines() {
        assert_eq!(head("HTTP/1.1 404\r\n\r\n").unwrap().status, 404);
        assert_eq!(head("HTTP/1.1 404 \r\n\r\n").unwrap().status, 404);
        assert_eq!(head("HTTP/1.1 599 x y z\r\n\r\n").unwrap().status, 599);
        for bad in [
            "HTTP/2 200 OK\r\n\r\n",
            "HTTP/1.1 20 OK\r\n\r\n",
            "HTTP/1.1 2000 OK\r\n\r\n",
            "HTTP/1.1 099 x\r\n\r\n",
            "HTTP/1.1 600 x\r\n\r\n",
            "HTTP/1.1  200 OK\r\n\r\n",
            "HTTP/1.1 +20 OK\r\n\r\n",
            "http/1.1 200 OK\r\n\r\n",
            "HTTP/1.1 200OK\r\n\r\n",
            "HTTP/1.1 200 O\x01K\r\n\r\n",
            "ICY 200 OK\r\n\r\n",
            "\r\n\r\n",
        ] {
            assert_eq!(head(bad), Err(HeadError::Malformed), "{bad:?}");
        }
    }

    #[test]
    fn incomplete_until_the_empty_line_and_refused_past_the_limit() {
        assert_eq!(head(""), Err(HeadError::Incomplete));
        assert_eq!(head("HTTP/1.1 200 OK\r\n"), Err(HeadError::Incomplete));
        assert_eq!(
            head("HTTP/1.1 200 OK\r\nA: b\r\n\r"),
            Err(HeadError::Incomplete)
        );
        // At the limit: fine. One over: refused, never cut.
        let pad = |n: usize| {
            let start = "HTTP/1.1 200 OK\r\nX: ";
            let fill = n - start.len() - 4;
            format!("{start}{}\r\n\r\n", "a".repeat(fill))
        };
        let at = pad(HEAD_MAX);
        assert_eq!(at.len(), HEAD_MAX);
        assert_eq!(head(&at).unwrap().len, HEAD_MAX);
        let over = pad(HEAD_MAX + 1);
        assert_eq!(head(&over), Err(HeadError::TooLong));
        // Bytes past the head do not count against it.
        let mut more = at.clone();
        more.push_str(&"b".repeat(5000));
        assert_eq!(head(&more).unwrap().len, HEAD_MAX);
        // A buffer full of anything but a head end.
        assert_eq!(parse_head(&[b'x'; HEAD_MAX]), Err(HeadError::TooLong));
    }

    #[test]
    fn bare_cr_or_lf_controls_and_folding_are_refused() {
        for bad in [
            "HTTP/1.1 200 OK\nContent-Length: 1\r\n\r\n",
            "HTTP/1.1 200 OK\r\nA: b\nC: d\r\n\r\n",
            "HTTP/1.1 200 OK\r\nA: b\rC: d\r\n\r\n",
            "HTTP/1.1 200 OK\r\nA: b\x00\r\n\r\n",
            "HTTP/1.1 200 OK\r\nA: b\x7f\r\n\r\n",
            "HTTP/1.1 200 OK\r\nA: b\r\n continued\r\n\r\n",
            "HTTP/1.1 200 OK\r\nA: b\r\n\tcontinued\r\n\r\n",
            "HTTP/1.1 200 OK\r\nno colon\r\n\r\n",
            "HTTP/1.1 200 OK\r\n: no name\r\n\r\n",
            "HTTP/1.1 200 OK\r\nBad Name: x\r\n\r\n",
            "HTTP/1.1 200 OK\r\nName : x\r\n\r\n",
            "HTTP/1.1 200 OK\r\nLocation: /caf\u{e9}\r\n\r\n",
        ] {
            assert_eq!(head(bad), Err(HeadError::Malformed), "{bad:?}");
        }
        // Obsolete text in a header the downloader does not read is kept out of the way.
        assert!(head("HTTP/1.1 200 OK\r\nX-Name: caf\u{e9}\r\nContent-Length: 1\r\n\r\n").is_ok());
    }

    #[test]
    fn duplicates_are_refused_even_when_equal() {
        for name in ["Location", "Content-Range", "ETag"] {
            let raw = format!("HTTP/1.1 200 OK\r\n{name}: a\r\n{name}: a\r\n\r\n");
            assert_eq!(head(&raw), Err(HeadError::Duplicate), "{name}");
            let raw = format!(
                "HTTP/1.1 200 OK\r\n{name}: a\r\n{}: b\r\n\r\n",
                name.to_lowercase()
            );
            assert_eq!(head(&raw), Err(HeadError::Duplicate), "{name}");
        }
        assert_eq!(
            head("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\n"),
            Err(HeadError::Duplicate)
        );
        // Other headers may repeat.
        assert!(head("HTTP/1.1 200 OK\r\nSet-Cookie: a\r\nSet-Cookie: b\r\n\r\n").is_ok());
    }

    #[test]
    fn content_length_is_one_strict_decimal() {
        for bad in [
            "5, 5",
            "-1",
            "+5",
            "0x10",
            "5 5",
            "",
            "1.0",
            "123456789012345678901",
        ] {
            let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {bad}\r\n\r\n");
            assert_eq!(head(&raw), Err(HeadError::Length), "{bad:?}");
        }
        let max = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", u64::MAX);
        assert_eq!(head(&max).unwrap().length(), Some(u64::MAX));
        let over = "HTTP/1.1 200 OK\r\nContent-Length: 18446744073709551616\r\n\r\n";
        assert_eq!(head(over), Err(HeadError::Length));
        // Leading zeros are a decimal still.
        assert_eq!(
            head("HTTP/1.1 200 OK\r\nContent-Length: 007\r\n\r\n")
                .unwrap()
                .length(),
            Some(7)
        );
    }

    #[test]
    fn encodings_are_refused() {
        for raw in [
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.1 200 OK\r\ntransfer-encoding: identity\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Encoding: identity, gzip\r\n\r\n",
        ] {
            assert_eq!(head(raw), Err(HeadError::Encoded), "{raw:?}");
        }
        assert!(
            head("HTTP/1.1 200 OK\r\nContent-Encoding: Identity\r\nContent-Length: 5\r\n\r\n")
                .is_ok()
        );
    }

    #[test]
    fn answers_to_a_plain_get() {
        let h = head("HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\n").unwrap();
        assert_eq!(first_answer(&h), Err(Failure::Status(404)));
        let h = head("HTTP/1.1 302 Found\r\n\r\n").unwrap();
        assert_eq!(first_answer(&h), Err(Failure::NoLocation));
        let h = head("HTTP/1.1 200 OK\r\n\r\n").unwrap();
        assert_eq!(first_answer(&h), Err(Failure::NoLength));
        let h = head("HTTP/1.1 206 Partial\r\nContent-Length: 5\r\n\r\n").unwrap();
        assert_eq!(first_answer(&h), Err(Failure::Status(206)));
        let h = head("HTTP/1.1 300 Choices\r\nLocation: /x\r\n\r\n").unwrap();
        assert_eq!(first_answer(&h), Err(Failure::Status(300)));
        for s in [301, 302, 303, 307, 308] {
            let raw = format!("HTTP/1.1 {s} R\r\nLocation: https://b.example/f\r\n\r\n");
            let h = head(&raw).unwrap();
            assert_eq!(
                first_answer(&h),
                Ok(Answer::Redirect("https://b.example/f"))
            );
        }
    }

    #[test]
    fn redirects_are_bounded() {
        let mut hops = Hops::new();
        for _ in 0..MAX_REDIRECTS {
            assert_eq!(hops.follow(), Ok(()));
        }
        assert_eq!(hops.count(), MAX_REDIRECTS);
        assert_eq!(hops.follow(), Err(Failure::Redirects));
        assert_eq!(hops.count(), MAX_REDIRECTS);
    }

    /// Walks a scripted server: `next(url)` is the response head to a GET of `url`. Returns
    /// the final URL and the number of hops, or the failure, as the firmware's loop does.
    fn walk(start: &str, next: impl Fn(&str) -> String) -> Result<(String, u8), Failure> {
        use crate::pure::handheld_ota::url::resolve_location;
        let mut bufs = [
            heapless::String::<LOCATION_MAX>::new(),
            heapless::String::<LOCATION_MAX>::new(),
        ];
        let _ = bufs[0].push_str(start);
        let mut cur = 0;
        let mut hops = Hops::new();
        loop {
            let (a, b) = bufs.split_at_mut(1);
            let (here, there) = if cur == 0 {
                (&a[0], &mut b[0])
            } else {
                (&b[0], &mut a[0])
            };
            let url = parse_hop(here.as_str()).map_err(Failure::Location)?;
            let raw = next(here.as_str());
            let h = parse_head(raw.as_bytes()).map_err(Failure::Head)?;
            match first_answer(&h)? {
                Answer::Body => return Ok((here.as_str().into(), hops.count())),
                Answer::Redirect(loc) => {
                    hops.follow()?;
                    resolve_location(&url, loc, there).map_err(Failure::Location)?;
                    cur = 1 - cur;
                }
            }
        }
    }

    const OK200: &str = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n";

    #[test]
    fn one_and_two_hop_chains_reach_the_file() {
        let r = walk("http://a.example/f", |u| match u {
            "http://a.example/f" => "HTTP/1.1 302 F\r\nLocation: /g\r\n\r\n".into(),
            "http://a.example/g" => OK200.into(),
            _ => "HTTP/1.1 404 N\r\n\r\n".into(),
        });
        assert_eq!(r, Ok(("http://a.example/g".into(), 1)));
        let r = walk("http://a.example/f", |u| match u {
            "http://a.example/f" => "HTTP/1.1 301 M\r\nLocation: http://b.example/g\r\n\r\n".into(),
            "http://b.example/g" => "HTTP/1.1 307 T\r\nLocation: //c.example/h\r\n\r\n".into(),
            "http://c.example/h" => OK200.into(),
            _ => "HTTP/1.1 404 N\r\n\r\n".into(),
        });
        assert_eq!(r, Ok(("http://c.example/h".into(), 2)));
    }

    #[test]
    fn a_redirect_loop_ends_after_the_limit() {
        let r = walk("http://a.example/f", |u| match u {
            "http://a.example/f" => "HTTP/1.1 302 F\r\nLocation: /g\r\n\r\n".into(),
            _ => "HTTP/1.1 302 F\r\nLocation: /f\r\n\r\n".into(),
        });
        assert_eq!(r, Err(Failure::Redirects));
        // A redirect to itself, too.
        let r = walk("http://a.example/f", |_| {
            "HTTP/1.1 302 F\r\nLocation: /f\r\n\r\n".into()
        });
        assert_eq!(r, Err(Failure::Redirects));
    }

    #[test]
    fn bad_redirect_targets_are_refused() {
        let over = format!("Location: /{}", "p".repeat(LOCATION_MAX));
        for (loc, want) in [
            ("Location: g", Failure::Location(UrlError::Relative)),
            ("Location: ftp://x/", Failure::Location(UrlError::Relative)),
            (
                "Location: http://u@x/",
                Failure::Location(UrlError::UserInfo),
            ),
            (over.as_str(), Failure::Location(UrlError::TooLong)),
        ] {
            let raw = format!("HTTP/1.1 302 F\r\n{loc}\r\n\r\n");
            let r = walk("http://a.example/f", |_| raw.clone());
            assert_eq!(r, Err(want), "{loc:?}");
        }
        // https never goes back to http.
        let r = walk("https://a.example/f", |_| {
            "HTTP/1.1 302 F\r\nLocation: http://b.example/\r\n\r\n".into()
        });
        assert_eq!(r, Err(Failure::Location(UrlError::Downgrade)));
    }

    fn req(url: &str, resume: Option<(u64, &str)>) -> Option<String> {
        let u = parse_url(url).unwrap();
        let mut out = [0u8; REQUEST_MAX];
        let n = write_request(&mut out, &u, resume)?;
        Some(String::from_utf8(out[..n].to_vec()).unwrap())
    }

    #[test]
    fn requests() {
        assert_eq!(
            req("http://h.example/f.ota?x=1", None).unwrap(),
            "GET /f.ota?x=1 HTTP/1.1\r\nHost: h.example\r\nUser-Agent: EmberMesh-OTA\r\n\
             Accept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
        );
        let r = req("https://h.example:8443/f", Some((65536, "\"e1\""))).unwrap();
        assert!(
            r.starts_with("GET /f HTTP/1.1\r\nHost: h.example:8443\r\n"),
            "{r}"
        );
        assert!(
            r.ends_with("Range: bytes=65536-\r\nIf-Range: \"e1\"\r\n\r\n"),
            "{r}"
        );
        // The default port is not written.
        assert!(
            req("https://h.example:443/", None)
                .unwrap()
                .contains("Host: h.example\r\n")
        );
    }

    #[test]
    fn a_request_never_carries_an_unchecked_etag_and_never_overflows() {
        for bad in ["W/\"e\"", "\"a\r\nX: y\"", "e", ""] {
            assert_eq!(req("http://h/", Some((1, bad))), None, "{bad:?}");
        }
        let u = parse_url("http://h.example/f").unwrap();
        let mut small = [0u8; 40];
        assert_eq!(write_request(&mut small, &u, None), None);
        // The longest hop URL fits with a resume.
        let long = format!("http://h/{}", "p".repeat(LOCATION_MAX - 9));
        let mut buf = heapless::String::<LOCATION_MAX>::new();
        let base = parse_url("http://h/").unwrap();
        let u = crate::pure::handheld_ota::url::resolve_location(&base, &long, &mut buf).unwrap();
        let etag = format!("\"{}\"", "e".repeat(126));
        let mut out = [0u8; REQUEST_MAX];
        let n = write_request(&mut out, &u, Some((u64::MAX - 1, &etag))).unwrap();
        assert!(n <= REQUEST_MAX);
    }

    fn first() -> FirstResponse<'static> {
        FirstResponse {
            total: 1000,
            etag: Some("\"v1\""),
        }
    }

    #[test]
    fn a_resume_takes_exactly_the_rest_of_the_same_file() {
        let h = head(
            "HTTP/1.1 206 P\r\nContent-Range: bytes 400-999/1000\r\nContent-Length: 600\r\nETag: \"v1\"\r\n\r\n",
        )
        .unwrap();
        assert_eq!(resume_answer(&first(), 400, &h), Ok(Err(600)));
        let h = head("HTTP/1.1 302 F\r\nLocation: /again\r\n\r\n").unwrap();
        assert_eq!(
            resume_answer(&first(), 400, &h),
            Ok(Ok(Answer::Redirect("/again")))
        );
        let h = head("HTTP/1.1 302 F\r\n\r\n").unwrap();
        assert_eq!(resume_answer(&first(), 400, &h), Err(Failure::NoLocation));
    }

    #[test]
    fn a_resume_that_is_not_the_rest_is_refused_or_changed() {
        let cases = [
            // The range ignored: the whole file again.
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nETag: \"v1\"\r\n\r\n",
                Failure::ResumeRefused,
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n",
                Failure::ResumeRefused,
            ),
            // If-Range did its job: a new file.
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 1200\r\nETag: \"v2\"\r\n\r\n",
                Failure::Changed,
            ),
            (
                "HTTP/1.1 206 P\r\nContent-Range: bytes 400-999/1000\r\nContent-Length: 600\r\nETag: \"v2\"\r\n\r\n",
                Failure::Changed,
            ),
            (
                "HTTP/1.1 206 P\r\nContent-Range: bytes 0-999/1000\r\nContent-Length: 1000\r\n\r\n",
                Failure::ResumeRefused,
            ),
            (
                "HTTP/1.1 206 P\r\nContent-Range: bytes 400-999/1000\r\nContent-Length: 599\r\n\r\n",
                Failure::ResumeRefused,
            ),
            (
                "HTTP/1.1 206 P\r\nContent-Length: 600\r\n\r\n",
                Failure::ResumeRefused,
            ),
            ("HTTP/1.1 416 R\r\n\r\n", Failure::ResumeRefused),
            ("HTTP/1.1 404 N\r\n\r\n", Failure::ResumeRefused),
        ];
        for (raw, want) in cases {
            let h = head(raw).unwrap();
            assert_eq!(resume_answer(&first(), 400, &h), Err(want), "{raw:?}");
        }
        // Without a strong ETag at the start, nothing resumes.
        let weak = FirstResponse {
            total: 1000,
            etag: Some("W/\"v1\""),
        };
        let h = head(
            "HTTP/1.1 206 P\r\nContent-Range: bytes 400-999/1000\r\nContent-Length: 600\r\n\r\n",
        )
        .unwrap();
        assert_eq!(resume_answer(&weak, 400, &h), Err(Failure::ResumeRefused));
    }

    #[test]
    fn failures_map_to_the_controllers_reasons() {
        assert_eq!(Failure::Dns.reason(), Reason::Dns);
        assert_eq!(Failure::Tls.reason(), Reason::Tls);
        assert_eq!(Failure::Connect.reason(), Reason::Network);
        assert_eq!(Failure::Local.reason(), Reason::Network);
        assert_eq!(Failure::Local.http_status(), None);
        assert_eq!(Failure::Stalled.reason(), Reason::Stalled);
        assert_eq!(Failure::ResumeRefused.reason(), Reason::ResumeRefused);
        assert_eq!(Failure::Changed.reason(), Reason::Changed);
        assert_eq!(Failure::NoUrl.reason(), Reason::NoUrl);
        assert_eq!(Failure::NoWifi.reason(), Reason::NoWifi);
        assert_eq!(Failure::Status(404).reason(), Reason::Http);
        assert_eq!(Failure::Status(404).http_status(), Some(404));
        for f in [
            Failure::Head(HeadError::Malformed),
            Failure::NoLocation,
            Failure::NoLength,
            Failure::Redirects,
            Failure::Location(UrlError::TooLong),
        ] {
            assert_eq!(f.reason(), Reason::Http, "{f:?}");
            assert_eq!(f.http_status(), None);
        }
    }

    #[test]
    fn debug_hides_the_location() {
        let h =
            head("HTTP/1.1 302 F\r\nLocation: https://x.example/t?token=SECRET\r\n\r\n").unwrap();
        let d = format!("{h:?}");
        assert!(!d.contains("SECRET") && !d.contains("x.example"), "{d}");
    }

    /// Random and mutated heads never panic, and what parses keeps its promises.
    #[test]
    fn fuzzed_heads_never_panic() {
        let seeds: [&[u8]; 4] = [
            b"HTTP/1.1 200 OK\r\nContent-Length: 1234\r\nETag: \"abc\"\r\n\r\nbody",
            b"HTTP/1.1 302 Found\r\nLocation: https://a.example/x?y=z\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 206 P\r\nContent-Range: bytes 1-2/3\r\nContent-Length: 2\r\n\r\n",
            b"HTTP/1.0 404 Not Found\r\nServer: s\r\n\r\n",
        ];
        // A small xorshift, fixed seed: the same cases every run.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let alphabet = b"\r\n :\t\"/HTTP1.0123456789abcxyz\x00\x7f\xff";
        for i in 0..20_000 {
            let mut v: Vec<u8> = seeds[i % seeds.len()].to_vec();
            for _ in 0..(rnd() % 6) {
                let at = (rnd() as usize) % (v.len() + 1);
                match rnd() % 3 {
                    0 if at < v.len() => v[at] = alphabet[(rnd() as usize) % alphabet.len()],
                    1 => v.insert(at, alphabet[(rnd() as usize) % alphabet.len()]),
                    _ if at < v.len() => {
                        v.remove(at);
                    }
                    _ => {}
                }
            }
            if let Ok(h) = parse_head(&v) {
                assert!(h.len <= v.len() && h.len <= HEAD_MAX);
                assert!((100..=599).contains(&h.status));
                for s in [h.location, h.content_length, h.content_range, h.etag]
                    .into_iter()
                    .flatten()
                {
                    assert!(
                        s.bytes().all(|c| c == b' ' || c.is_ascii_graphic()),
                        "{s:?}"
                    );
                }
                let _ = first_answer(&h);
                let _ = resume_answer(&first(), 1, &h);
            }
        }
    }
}
