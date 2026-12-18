//! A strict HTTP/1.x request-head parser and a response-head writer for the OTA hotspot. Pure,
//! `no_std`, no heap. The input is untrusted (any station on the open access point), so the
//! parser only accepts a narrow, unambiguous subset and never panics.
//!
//! Accepted: `METHOD SP /path SP HTTP/1.0|1.1 CRLF`, then `name: value CRLF` lines, then an empty
//! line. All of it ASCII, at most [`MAX_HEAD`] bytes. Anything else is [`HeadError::Malformed`]
//! (bare CR or LF, control bytes, non-ASCII, header lines without a colon, folded lines, bad
//! numbers), so a request that two parsers might read differently is refused, not guessed at.
//!
//! The caller owns the body: [`Head::head_len`] is where it starts, and bytes after the head in
//! the buffer (a body, or pipelined junk) are neither read nor validated here.

use core::fmt::{self, Write};

/// The largest request head accepted, request line and blank line included, bytes.
pub const MAX_HEAD: usize = 1024;

/// The request method. Only the two the OTA page uses are told apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
    /// Any other well-formed method token.
    Other,
}

/// A parsed request head, borrowing from the input buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head<'a> {
    /// The request method.
    pub method: Method,
    /// The request target, always starts with `/`, printable ASCII without spaces.
    pub path: &'a str,
    /// The `Content-Length` value, if the header is present.
    pub content_length: Option<u32>,
    /// Whether any `Transfer-Encoding` header is present (whatever its value): a caller that
    /// does not implement transfer codings must refuse the request.
    pub transfer_encoding: bool,
    /// Whether `Transfer-Encoding` lists `chunked`. A caller that does not support chunked bodies
    /// must refuse the request; one that sees both this and `content_length` should refuse it too
    /// (request smuggling).
    pub chunked: bool,
    /// Bytes the head takes in the buffer, the blank line included.
    pub head_len: usize,
}

/// Why a head did not parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadError {
    /// No complete head yet; read more and try again.
    Incomplete,
    /// The head is longer than [`MAX_HEAD`].
    TooLong,
    /// The head breaks the grammar above.
    Malformed,
    /// More than one `Content-Length` header (equal or not).
    DuplicateLength,
}

/// Parses the request head at the start of `buf`.
///
/// Header names are matched case-insensitively. Returns [`HeadError::Incomplete`] while the blank
/// line has not arrived and fewer than [`MAX_HEAD`] bytes are buffered; a malformed prefix is
/// reported as soon as it is seen, even before the head is complete.
pub fn parse_head(buf: &[u8]) -> Result<Head<'_>, HeadError> {
    let window = &buf[..buf.len().min(MAX_HEAD)];
    let Some(end) = find_blank_line(window) else {
        check_bytes(window)?;
        return Err(if buf.len() >= MAX_HEAD {
            HeadError::TooLong
        } else {
            HeadError::Incomplete
        });
    };
    let head_len = end + 4;
    check_bytes(&window[..head_len])?;
    // The lines, without the final CRLF CRLF.
    let mut lines = Lines(&window[..end]);

    let request_line = lines.next().ok_or(HeadError::Malformed)?;
    let (method, path) = parse_request_line(request_line)?;

    let mut content_length = None;
    let mut chunked = false;
    let mut transfer_encoding = false;
    for line in lines {
        if line.first().is_some_and(|b| matches!(b, b' ' | b'\t')) {
            return Err(HeadError::Malformed); // obsolete line folding
        }
        let colon = line
            .iter()
            .position(|&b| b == b':')
            .ok_or(HeadError::Malformed)?;
        let (name, value) = (&line[..colon], trim(&line[colon + 1..]));
        if name.is_empty() || !name.iter().all(|&b| is_tchar(b)) {
            return Err(HeadError::Malformed);
        }
        if name.eq_ignore_ascii_case(b"content-length") {
            let n = parse_u32(value).ok_or(HeadError::Malformed)?;
            if content_length.replace(n).is_some() {
                return Err(HeadError::DuplicateLength);
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            transfer_encoding = true;
            chunked |= value
                .split(|&b| b == b',')
                .any(|tok| trim(tok).eq_ignore_ascii_case(b"chunked"));
        }
    }
    Ok(Head {
        method,
        path,
        content_length,
        transfer_encoding,
        chunked,
        head_len,
    })
}

/// The index of the first CRLF CRLF.
fn find_blank_line(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Rejects bare CR, bare LF, control bytes and non-ASCII. A CR as the very last byte is allowed:
/// its LF may not have arrived.
fn check_bytes(b: &[u8]) -> Result<(), HeadError> {
    for (i, &c) in b.iter().enumerate() {
        let ok = match c {
            b'\r' => i + 1 == b.len() || b[i + 1] == b'\n',
            b'\n' => i > 0 && b[i - 1] == b'\r',
            b'\t' => true,
            0x20..=0x7E => true,
            _ => false,
        };
        if !ok {
            return Err(HeadError::Malformed);
        }
    }
    Ok(())
}

/// Splits on CRLF. Only used on text `check_bytes` accepted, so every LF follows a CR.
struct Lines<'a>(&'a [u8]);

impl<'a> Iterator for Lines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.0.is_empty() {
            return None;
        }
        match self.0.windows(2).position(|w| w == b"\r\n") {
            Some(i) => {
                let line = &self.0[..i];
                self.0 = &self.0[i + 2..];
                Some(line)
            }
            None => Some(core::mem::take(&mut self.0)),
        }
    }
}

fn parse_request_line(line: &[u8]) -> Result<(Method, &str), HeadError> {
    let mut parts = line.split(|&b| b == b' ');
    let (Some(method), Some(path), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HeadError::Malformed);
    };
    if method.is_empty() || !method.iter().all(|&b| is_tchar(b)) {
        return Err(HeadError::Malformed);
    }
    if path.first() != Some(&b'/') || !path.iter().all(|b| b.is_ascii_graphic()) {
        return Err(HeadError::Malformed);
    }
    if version != b"HTTP/1.1" && version != b"HTTP/1.0" {
        return Err(HeadError::Malformed);
    }
    let method = match method {
        b"GET" => Method::Get,
        b"POST" => Method::Post,
        _ => Method::Other,
    };
    let path = core::str::from_utf8(path).map_err(|_| HeadError::Malformed)?;
    Ok((method, path))
}

/// RFC 9110 token character.
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// Strips leading and trailing spaces and tabs.
fn trim(mut s: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = s {
        s = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = s {
        s = rest;
    }
    s
}

/// Decimal digits only (no sign, no empty string); `None` on overflow of `u32`.
fn parse_u32(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    s.iter().try_fold(0u32, |acc, &b| {
        if !b.is_ascii_digit() {
            return None;
        }
        acc.checked_mul(10)?.checked_add(u32::from(b - b'0'))
    })
}

/// Writes the head of an HTTP/1.1 response into `out`: the status line, `Content-Type`,
/// `Content-Length: body_len`, `Connection: close`, the `extra` headers, and the blank line. The
/// body is the caller's to send. Returns the bytes written, or 0 (and writes nothing the caller
/// should use) if `out` is too small, `status` is not 100..=999, or `ctype` or an extra header
/// holds a CR, LF or NUL (header injection).
pub fn write_response(
    out: &mut [u8],
    status: u16,
    ctype: &str,
    body_len: usize,
    extra: &[(&str, &str)],
) -> usize {
    let clean = |s: &str| !s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0));
    if !(100..=999).contains(&status)
        || !clean(ctype)
        || !extra
            .iter()
            .all(|(k, v)| !k.is_empty() && clean(k) && clean(v))
    {
        return 0;
    }
    let mut w = SliceWriter { buf: out, len: 0 };
    let res = (|| {
        write!(
            w,
            "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nContent-Length: {body_len}\r\nConnection: close\r\n",
            reason(status)
        )?;
        for (k, v) in extra {
            write!(w, "{k}: {v}\r\n")?;
        }
        w.write_str("\r\n")
    })();
    if res.is_ok() { w.len } else { 0 }
}

/// The reason phrase of the statuses the OTA server uses.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        // The handheld's web page only (a staged upload, a refused request).
        #[cfg(any(feature = "handheld-ota", not(target_os = "none")))]
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        #[cfg(any(feature = "handheld-ota", not(target_os = "none")))]
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

struct SliceWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(fmt::Error)?;
        self.buf
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn ok(s: &str) -> Head<'_> {
        parse_head(s.as_bytes()).expect("valid head")
    }

    fn err(s: &[u8]) -> HeadError {
        parse_head(s).expect_err("invalid head")
    }

    #[test]
    fn simple_get() {
        let h = ok("GET /index.html HTTP/1.1\r\nHost: 192.168.100.1\r\n\r\n");
        assert_eq!(h.method, Method::Get);
        assert_eq!(h.path, "/index.html");
        assert_eq!(h.content_length, None);
        assert!(!h.chunked);
        assert_eq!(h.head_len, 49);
    }

    #[test]
    fn post_with_length_case_insensitive() {
        let h = ok("POST /upload HTTP/1.0\r\ncONTENT-lENGTH:   4096 \t\r\n\r\n");
        assert_eq!(h.method, Method::Post);
        assert_eq!(h.content_length, Some(4096));
        let h = ok("PUT / HTTP/1.1\r\n\r\n");
        assert_eq!(h.method, Method::Other);
        let h = ok("get / HTTP/1.1\r\n\r\n");
        assert_eq!(h.method, Method::Other, "methods are case-sensitive");
    }

    #[test]
    fn body_and_pipelined_junk_are_left_alone() {
        let s = "POST /u HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET / HTTP/1.1\r\n\r\n\x00\x7f";
        let h = ok(s);
        assert_eq!(&s[h.head_len..h.head_len + 3], "abc");
        let junk = b"GET / HTTP/1.1\r\n\r\n\xff\x00\r\nGARBAGE";
        let h = parse_head(junk).unwrap();
        assert_eq!(h.head_len, 18);
    }

    #[test]
    fn truncated_is_incomplete_at_every_cut() {
        let full = b"POST /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\n";
        for n in 0..full.len() {
            assert_eq!(
                parse_head(&full[..n]),
                Err(HeadError::Incomplete),
                "cut {n}"
            );
        }
        assert!(parse_head(full).is_ok());
    }

    #[test]
    fn oversized() {
        let mut v = Vec::from(&b"GET / HTTP/1.1\r\nX: "[..]);
        v.resize(MAX_HEAD - 1, b'a');
        assert_eq!(err(&v), HeadError::Incomplete);
        v.push(b'a');
        assert_eq!(err(&v), HeadError::TooLong);
        v.extend_from_slice(b"\r\n\r\n");
        assert_eq!(err(&v), HeadError::TooLong);
        // A head of exactly MAX_HEAD bytes is fine.
        let mut v = Vec::from(&b"GET / HTTP/1.1\r\nX: "[..]);
        v.resize(MAX_HEAD - 4, b'a');
        v.extend_from_slice(b"\r\n\r\n");
        assert_eq!(v.len(), MAX_HEAD);
        assert_eq!(parse_head(&v).unwrap().head_len, MAX_HEAD);
        // One more byte of head is too long.
        let mut v = Vec::from(&b"GET / HTTP/1.1\r\nX: "[..]);
        v.resize(MAX_HEAD - 3, b'a');
        v.extend_from_slice(b"\r\n\r\n");
        assert_eq!(err(&v), HeadError::TooLong);
    }

    #[test]
    fn duplicate_length() {
        assert_eq!(
            err(b"POST / HTTP/1.1\r\nContent-Length: 5\r\ncontent-length: 6\r\n\r\n"),
            HeadError::DuplicateLength
        );
        assert_eq!(
            err(b"POST / HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\n"),
            HeadError::DuplicateLength
        );
    }

    #[test]
    fn other_duplicate_headers_are_fine() {
        let h = ok("GET / HTTP/1.1\r\nX-A: 1\r\nX-A: 2\r\nHost: a\r\nHost: b\r\n\r\n");
        assert_eq!(h.content_length, None);
    }

    #[test]
    fn chunked() {
        let h = ok("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n");
        assert!(h.chunked && h.transfer_encoding);
        assert_eq!(h.content_length, None);
        let h = ok("POST / HTTP/1.1\r\ntransfer-encoding: gzip , ChUnKeD\r\n\r\n");
        assert!(h.chunked);
        let h = ok("POST / HTTP/1.1\r\nTransfer-Encoding: identity\r\n\r\n");
        assert!(!h.chunked && h.transfer_encoding);
        let h = ok("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n");
        assert!(h.chunked && h.content_length == Some(4));
    }

    #[test]
    fn missing_length() {
        let h = ok("POST /upload HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(h.content_length, None);
        assert!(!h.chunked && !h.transfer_encoding);
    }

    #[test]
    fn bad_content_length_values() {
        for v in [
            "-1",
            "+5",
            "",
            " ",
            "1 2",
            "0x10",
            "5, 5",
            "1.0",
            "4294967296",
            "99999999999999999999999999",
        ] {
            let s = std::format!("POST / HTTP/1.1\r\nContent-Length: {v}\r\n\r\n");
            assert_eq!(err(s.as_bytes()), HeadError::Malformed, "{v:?}");
        }
        let h = ok("POST / HTTP/1.1\r\nContent-Length: 4294967295\r\n\r\n");
        assert_eq!(h.content_length, Some(u32::MAX));
        let h = ok("POST / HTTP/1.1\r\nContent-Length: 0000000000000000000000012\r\n\r\n");
        assert_eq!(h.content_length, Some(12));
    }

    #[test]
    fn malformed() {
        let cases: &[&[u8]] = &[
            b"\r\n\r\n",
            b"\r\nGET / HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nNoColon\r\n\r\n",
            b"GET / HTTP/1.1\r\n: value\r\n\r\n",
            b"GET / HTTP/1.1\r\nBad Name: v\r\n\r\n",
            b"GET / HTTP/1.1\r\n folded: v\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\r\n\tfold\r\n\r\n",
            b"GET / HTTP/1.1\nHost: x\n\n",
            b"GET / HTTP/1.1\r\nHost: x\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\rY: z\r\n\r\n",
            b"GET / HTTP/1.1\r\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: \x00\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: \xc3\xa9\r\n\r\n",
            b"GET /\xc3\xa9 HTTP/1.1\r\n\r\n",
            b"GET  / HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1 \r\n\r\n",
            b"GET / HTTP/1.1 x\r\n\r\n",
            b"GET /\r\n\r\n",
            b"GET HTTP/1.1\r\n\r\n",
            b"GET index HTTP/1.1\r\n\r\n",
            b"GET / HTTP/2.0\r\n\r\n",
            b"GET / http/1.1\r\n\r\n",
            b"G(T / HTTP/1.1\r\n\r\n",
            b" GET / HTTP/1.1\r\n\r\n",
            b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03",
        ];
        for c in cases {
            assert_eq!(
                err(c),
                HeadError::Malformed,
                "{:?}",
                core::str::from_utf8(c)
            );
        }
    }

    #[test]
    fn malformed_is_reported_before_the_head_completes() {
        assert_eq!(err(b"GET / HTTP/1.1\nHo"), HeadError::Malformed);
        assert_eq!(err(b"GET / HTTP/1.1\r\nA: \x01"), HeadError::Malformed);
        // A trailing CR may still get its LF.
        assert_eq!(err(b"GET / HTTP/1.1\r\nA: b\r"), HeadError::Incomplete);
        assert_eq!(err(b"GET / HTTP/1.1\r\n\r"), HeadError::Incomplete);
    }

    #[test]
    fn response_head() {
        let mut out = [0u8; 256];
        let n = write_response(&mut out, 200, "text/plain", 2, &[("X-Ota", "done")]);
        assert_eq!(
            &out[..n],
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\nX-Ota: done\r\n\r\n"
        );
        let n = write_response(&mut out, 409, "text/html", 0, &[]);
        assert!(out[..n].starts_with(b"HTTP/1.1 409 Conflict\r\n"));
        assert!(out[..n].ends_with(b"Connection: close\r\n\r\n"));
        let n = write_response(&mut out, 299, "text/html", 0, &[]);
        assert!(out[..n].starts_with(b"HTTP/1.1 299 Status\r\n"));
    }

    #[test]
    fn response_refuses_what_it_cannot_write_safely() {
        let mut out = [0u8; 256];
        assert_eq!(write_response(&mut out, 99, "a/b", 0, &[]), 0);
        assert_eq!(write_response(&mut out, 1000, "a/b", 0, &[]), 0);
        assert_eq!(write_response(&mut out, 200, "a/b\r\nX: y", 0, &[]), 0);
        assert_eq!(write_response(&mut out, 200, "a/b", 0, &[("A\n", "b")]), 0);
        assert_eq!(
            write_response(&mut out, 200, "a/b", 0, &[("A", "b\r\nC: d")]),
            0
        );
        assert_eq!(write_response(&mut out, 200, "a/b", 0, &[("", "b")]), 0);
    }

    #[test]
    fn response_overflow_at_every_size() {
        let mut big = [0u8; 256];
        let full = write_response(&mut big, 200, "text/plain", usize::MAX, &[("A", "b")]);
        assert!(full > 0);
        for cap in 0..full {
            let mut out = std::vec![0u8; cap];
            assert_eq!(
                write_response(&mut out, 200, "text/plain", usize::MAX, &[("A", "b")]),
                0,
                "cap {cap}"
            );
        }
        let mut out = std::vec![0u8; full];
        assert_eq!(
            write_response(&mut out, 200, "text/plain", usize::MAX, &[("A", "b")]),
            full
        );
    }

    /// xorshift64*, seeded; no dependencies.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn random_input_never_panics_and_results_are_consistent() {
        let seeds: [&[u8]; 3] = [
            b"POST /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nbody",
            b"GET / HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"",
        ];
        let mut rng = Rng(0x00C0_FFEE_1234_5678);
        let mut parsed = 0;
        for i in 0..200_000 {
            let mut v: Vec<u8> = seeds[i % seeds.len()].to_vec();
            match rng.below(3) {
                // Pure noise.
                0 => {
                    v.clear();
                    let n = rng.below(1300);
                    v.extend((0..n).map(|_| rng.next() as u8));
                }
                // Mutations of a valid request, biased toward HTTP punctuation.
                1 => {
                    for _ in 0..1 + rng.below(6) {
                        let b = b"\r\n: ,\t/-09aZ\x00\xff"[rng.below(14)];
                        match rng.below(3) {
                            0 if !v.is_empty() => {
                                let p = rng.below(v.len());
                                v[p] = b;
                            }
                            1 => {
                                let p = rng.below(v.len() + 1);
                                v.insert(p, b);
                            }
                            _ if !v.is_empty() => {
                                let p = rng.below(v.len());
                                v.truncate(p);
                            }
                            _ => {}
                        }
                    }
                }
                // Long input.
                _ => {
                    let n = rng.below(3000);
                    v.extend((0..n).map(|_| b"abc:\r\n "[rng.below(7)]));
                }
            }
            match parse_head(&v) {
                Ok(h) => {
                    parsed += 1;
                    assert!(h.head_len <= MAX_HEAD.min(v.len()));
                    assert!(v[..h.head_len].ends_with(b"\r\n\r\n"));
                    assert!(h.path.starts_with('/'));
                }
                Err(HeadError::TooLong) => assert!(v.len() >= MAX_HEAD),
                Err(HeadError::Incomplete) => assert!(v.len() < MAX_HEAD),
                Err(_) => {}
            }
        }
        assert!(
            parsed > 100,
            "the generator must reach the Ok path ({parsed})"
        );
    }
}
