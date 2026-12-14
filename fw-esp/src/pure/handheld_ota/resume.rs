//! Resuming an interrupted download with a `Range` request, and checking the server's answer.
//!
//! A download resumes only when the first response carried a strong `ETag` ([`strong_etag`]);
//! the request then sends `Range: bytes=<offset>-` and `If-Range: <that ETag>`, so a server
//! whose file changed answers with the whole new file (200), which is not a resume. The answer
//! is accepted only when it is exactly the rest of the same file ([`check_resume`]): status 206,
//! `Content-Range: bytes <offset>-<total-1>/<total>` with the first response's total, and a
//! `Content-Length` of `total - offset`. Every number is a strict decimal with overflow checks.
//! Anything else restarts the download from the beginning.

use super::parse_decimal;

/// Longest `ETag` taken, quotes included.
pub const ETAG_MAX: usize = 128;

/// The value of an `ETag` header when it is a strong validator that is safe to send back as
/// `If-Range`: a quoted string of visible ASCII (no `"` or `\` inside, no space, no control
/// byte, so no CR or LF), at most [`ETAG_MAX`] bytes with the quotes. A weak validator (`W/"..."`)
/// or anything else is `None`: no resume.
pub fn strong_etag(value: &str) -> Option<&str> {
    let b = value.as_bytes();
    if b.len() < 2 || b.len() > ETAG_MAX || b[0] != b'"' || b[b.len() - 1] != b'"' {
        return None;
    }
    b[1..b.len() - 1]
        .iter()
        .all(|&c| c.is_ascii_graphic() && c != b'"' && c != b'\\')
        .then_some(value)
}

/// A parsed `Content-Range: bytes <start>-<end>/<total>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentRange {
    /// First byte.
    pub start: u64,
    /// Last byte (inclusive).
    pub end: u64,
    /// The whole file's length.
    pub total: u64,
}

/// Parses a `Content-Range` value of exactly the form `bytes <start>-<end>/<total>` (one space,
/// strict decimals, `start <= end < total`). `None` for anything else, an unknown total (`*`)
/// included.
pub fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let r = ContentRange {
        start: parse_decimal(start.as_bytes())?,
        end: parse_decimal(end.as_bytes())?,
        total: parse_decimal(total.as_bytes())?,
    };
    (r.start <= r.end && r.end < r.total).then_some(r)
}

/// Why a resumed response was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeError {
    /// The first response had no strong `ETag`, so nothing may be resumed.
    NoValidator,
    /// The requested offset is not inside the file.
    Offset,
    /// Not a 206 (a 200 means the file changed or the server ignored the range).
    Status,
    /// `Content-Range` missing, malformed, or not exactly the rest of the same file.
    ContentRange,
    /// `Content-Length` missing, malformed, or not `total - offset`.
    ContentLength,
    /// The response names a different `ETag`.
    Etag,
}

/// What the downloader knows about the file from its first response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstResponse<'a> {
    /// The first response's `Content-Length`: the file's length.
    pub total: u64,
    /// Its `ETag`, if it had one. Only a strong one ([`strong_etag`]) allows a resume;
    /// [`if_range`] and [`check_resume`] check it, so a raw header value is safe here.
    pub etag: Option<&'a str>,
}

/// The headers of a resumed response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resumed<'a> {
    /// The status code.
    pub status: u16,
    /// The `Content-Range` value.
    pub content_range: Option<&'a str>,
    /// The `Content-Length` value.
    pub content_length: Option<&'a str>,
    /// The `ETag` value, if any.
    pub etag: Option<&'a str>,
}

/// The `If-Range` value to send when resuming at `offset`: the first response's strong `ETag`,
/// checked again here with [`strong_etag`] whatever the caller put into [`FirstResponse`], so a
/// raw header value (with a CR or LF, say) can never reach a request line. `Err` when the
/// download may not resume (no strong `ETag`, or an offset not inside the file: 0 is a fresh
/// start, not a resume).
pub fn if_range<'a>(first: &FirstResponse<'a>, offset: u64) -> Result<&'a str, ResumeError> {
    let etag = first
        .etag
        .and_then(strong_etag)
        .ok_or(ResumeError::NoValidator)?;
    if offset == 0 || offset >= first.total {
        return Err(ResumeError::Offset);
    }
    Ok(etag)
}

/// Checks a resumed response against the request at `offset`: 206, `Content-Range` of exactly
/// `offset` to the file's last byte with the first response's total, `Content-Length` of
/// `total - offset`, and the same `ETag` if it sends one. Returns the bytes still to come.
pub fn check_resume(
    first: &FirstResponse<'_>,
    offset: u64,
    r: &Resumed<'_>,
) -> Result<u64, ResumeError> {
    let etag = if_range(first, offset)?;
    if r.status != 206 {
        return Err(ResumeError::Status);
    }
    let cr = r
        .content_range
        .and_then(parse_content_range)
        .ok_or(ResumeError::ContentRange)?;
    if cr.start != offset || cr.total != first.total || cr.end != first.total - 1 {
        return Err(ResumeError::ContentRange);
    }
    let rest = first.total - offset;
    let len = r
        .content_length
        .and_then(|v| parse_decimal(v.as_bytes()))
        .ok_or(ResumeError::ContentLength)?;
    if len != rest {
        return Err(ResumeError::ContentLength);
    }
    if r.etag.is_some_and(|e| e != etag) {
        return Err(ResumeError::Etag);
    }
    Ok(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    const TOTAL: u64 = 1_900_000;

    fn first() -> FirstResponse<'static> {
        FirstResponse {
            total: TOTAL,
            etag: Some("\"abc-123\""),
        }
    }

    fn resumed<'a>(cr: &'a str, cl: &'a str) -> Resumed<'a> {
        Resumed {
            status: 206,
            content_range: Some(cr),
            content_length: Some(cl),
            etag: None,
        }
    }

    #[test]
    fn strong_etags_only() {
        assert_eq!(strong_etag("\"abc\""), Some("\"abc\""));
        assert_eq!(strong_etag("\"\""), Some("\"\""));
        let at = format!("\"{}\"", "e".repeat(ETAG_MAX - 2));
        assert_eq!(strong_etag(&at), Some(at.as_str()));
        let over = format!("\"{}\"", "e".repeat(ETAG_MAX - 1));
        assert_eq!(strong_etag(&over), None);
        for bad in [
            "W/\"abc\"",
            "w/\"abc\"",
            "abc",
            "\"abc",
            "abc\"",
            "\"",
            "",
            "\"a b\"",
            "\"a\"b\"",
            "\"a\\b\"",
            "\"a\r\nX: y\"",
            "\"a\nb\"",
            "\"a\tb\"",
            "\"\u{e9}\"",
            " \"abc\"",
        ] {
            assert_eq!(strong_etag(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn content_range_is_strict() {
        assert_eq!(
            parse_content_range("bytes 100-1899999/1900000"),
            Some(ContentRange {
                start: 100,
                end: 1_899_999,
                total: 1_900_000
            })
        );
        for bad in [
            "bytes 100-1899999/*",
            "bytes */1900000",
            "bytes  100-1899999/1900000",
            "Bytes 100-1899999/1900000",
            "bytes 100-1899999/1900000 ",
            "bytes 100 -1899999/1900000",
            "bytes -1899999/1900000",
            "bytes 100-/1900000",
            "bytes 100-1899999/",
            "bytes 200-100/1900000",
            "bytes 100-1900000/1900000",
            "bytes +100-1899999/1900000",
            "bytes 100-1899999/18446744073709551616",
            "bytes 0x10-1899999/1900000",
            "items 100-1899999/1900000",
            "",
        ] {
            assert_eq!(parse_content_range(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn accepts_exactly_the_rest_of_the_same_file() {
        let r = resumed("bytes 65536-1899999/1900000", "1834464");
        assert_eq!(check_resume(&first(), 65536, &r), Ok(1_834_464));
        let mut same = r;
        same.etag = Some("\"abc-123\"");
        assert_eq!(check_resume(&first(), 65536, &same), Ok(1_834_464));
        // The last byte alone.
        let r = resumed("bytes 1899999-1899999/1900000", "1");
        assert_eq!(check_resume(&first(), 1_899_999, &r), Ok(1));
        assert_eq!(if_range(&first(), 65536), Ok("\"abc-123\""));
    }

    #[test]
    fn refuses_every_mismatch() {
        let f = first();
        let ok = resumed("bytes 65536-1899999/1900000", "1834464");
        let cases: [(Resumed<'_>, ResumeError); 9] = [
            (Resumed { status: 200, ..ok }, ResumeError::Status),
            (Resumed { status: 416, ..ok }, ResumeError::Status),
            (
                resumed("bytes 65535-1899999/1900000", "1834465"),
                ResumeError::ContentRange,
            ),
            (
                resumed("bytes 65536-1899998/1900000", "1834463"),
                ResumeError::ContentRange,
            ),
            (
                resumed("bytes 65536-1999999/2000000", "1934464"),
                ResumeError::ContentRange,
            ),
            (
                Resumed {
                    content_range: None,
                    ..ok
                },
                ResumeError::ContentRange,
            ),
            (
                resumed("bytes 65536-1899999/1900000", "1834465"),
                ResumeError::ContentLength,
            ),
            (
                Resumed {
                    content_length: Some("01834464 "),
                    ..ok
                },
                ResumeError::ContentLength,
            ),
            (
                Resumed {
                    etag: Some("\"other\""),
                    ..ok
                },
                ResumeError::Etag,
            ),
        ];
        for (r, e) in cases {
            assert_eq!(check_resume(&f, 65536, &r), Err(e), "{r:?}");
        }
        let no_len = Resumed {
            content_length: None,
            ..ok
        };
        assert_eq!(
            check_resume(&f, 65536, &no_len),
            Err(ResumeError::ContentLength)
        );
    }

    #[test]
    fn no_strong_etag_or_bad_offset_never_resumes() {
        let weak = FirstResponse {
            total: TOTAL,
            etag: None,
        };
        let r = resumed("bytes 65536-1899999/1900000", "1834464");
        assert_eq!(
            check_resume(&weak, 65536, &r),
            Err(ResumeError::NoValidator)
        );
        assert_eq!(if_range(&weak, 65536), Err(ResumeError::NoValidator));
        for off in [0, TOTAL, TOTAL + 1, u64::MAX] {
            assert_eq!(if_range(&first(), off), Err(ResumeError::Offset), "{off}");
            assert_eq!(check_resume(&first(), off, &r), Err(ResumeError::Offset));
        }
    }

    #[test]
    fn a_raw_etag_with_crlf_never_reaches_if_range() {
        let r = resumed("bytes 65536-1899999/1900000", "1834464");
        for raw in [
            "\"abc\"\r\nX-Evil: 1",
            "\"abc\r\nX-Evil: 1\"",
            "\"a\nb\"",
            "W/\"abc\"",
            "abc",
        ] {
            let f = FirstResponse {
                total: TOTAL,
                etag: Some(raw),
            };
            assert_eq!(
                if_range(&f, 65536),
                Err(ResumeError::NoValidator),
                "{raw:?}"
            );
            assert_eq!(
                check_resume(&f, 65536, &r),
                Err(ResumeError::NoValidator),
                "{raw:?}"
            );
        }
    }
}
