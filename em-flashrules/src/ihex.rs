//! Intel HEX: record types 00 to 05, checksums checked, an end-of-file record required. Returns
//! the flash the data records cover. Segment (02) and linear (04) base records both set the base
//! the next data records add their offset to. Under segment addressing a record that runs past
//! the end of its 64 KiB segment is refused: tools disagree on whether it wraps.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::bytes::merge;
use crate::{MAX_SPANS, Region};

/// The merged, sorted spans the data records write.
pub(crate) fn spans(image: &[u8]) -> Result<Vec<Region>, String> {
    let mut spans: Vec<Region> = Vec::new();
    let mut base: u64 = 0;
    let mut segmented = false;
    let mut eof_at: Option<usize> = None;
    let mut at = 0usize;
    let mut record = [0u8; 255 + 5];
    for raw in image.split(|b| *b == b'\n') {
        let line_at = at;
        at = at.saturating_add(raw.len()).saturating_add(1);
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(e) = eof_at {
            return Err(format!(
                "data at byte {line_at} after the end-of-file record at byte {e}"
            ));
        }
        let rec = decode(line, &mut record)
            .map_err(|why| format!("the record at byte {line_at}: {why}"))?;
        let (count, offset, ty, data) = rec;
        let bad = |what: &str| Err(format!("the record at byte {line_at}: {what}"));
        match ty {
            0 => {
                let addr = base + u64::from(offset);
                let (Ok(addr), Ok(len)) = (u32::try_from(addr), u32::try_from(count)) else {
                    return bad("address past 4 GiB");
                };
                let r = Region::new(addr, len);
                if r.end() > u64::from(u32::MAX) + 1 {
                    return bad("data past 4 GiB");
                }
                if segmented && usize::from(offset) + count > 0x1_0000 {
                    return bad("data runs past the end of its 64 KiB segment");
                }
                if count == 0 {
                    continue;
                }
                // Consecutive records are joined at once, so a large file keeps few spans.
                let full = spans.len() >= MAX_SPANS;
                match spans.last_mut() {
                    Some(last) if last.end() == u64::from(addr) && last.len <= u32::MAX - len => {
                        last.len += len;
                    }
                    _ if full => {
                        return bad(&format!("more than {MAX_SPANS} separate spans"));
                    }
                    _ => spans.push(r),
                }
            }
            1 if count == 0 => eof_at = Some(line_at),
            2 | 4 if count == 2 => {
                let v = u64::from(u16::from_be_bytes([
                    *data.first().unwrap_or(&0),
                    *data.get(1).unwrap_or(&0),
                ]));
                segmented = ty == 2;
                base = if segmented { v << 4 } else { v << 16 };
            }
            3 | 5 if count == 4 => {}
            1..=5 => return bad("wrong length for its type"),
            _ => return Err(format!("the record at byte {line_at}: type {ty:#04x}")),
        }
    }
    if eof_at.is_none() {
        return Err("no end-of-file record".into());
    }
    if spans.is_empty() {
        return Err("no data records".into());
    }
    merge(spans).map_err(|(a, b)| format!("records at {a} and {b} overlap"))
}

/// Decodes one `:`-led record into `buf`: byte count, address, type and data, after checking
/// the length and the checksum.
fn decode<'b>(line: &[u8], buf: &'b mut [u8; 260]) -> Result<(usize, u16, u8, &'b [u8]), String> {
    let Some(hex) = line.strip_prefix(b":") else {
        return Err("it does not start with ':'".into());
    };
    if hex.len() % 2 != 0 || hex.len() < 10 || hex.len() > buf.len() * 2 {
        return Err(format!("{} hex digits", hex.len()));
    }
    let mut n = 0usize;
    for (pair, out) in hex.as_chunks::<2>().0.iter().zip(buf.iter_mut()) {
        let [h, l] = *pair;
        let (Some(hi), Some(lo)) = (nibble(h), nibble(l)) else {
            return Err("a character that is not a hex digit".into());
        };
        *out = hi << 4 | lo;
        n += 1;
    }
    let bytes = buf.get(..n).unwrap_or(&[]);
    let (Some(&count), Some(&a0), Some(&a1), Some(&ty)) =
        (bytes.first(), bytes.get(1), bytes.get(2), bytes.get(3))
    else {
        return Err("too short".into());
    };
    let count = usize::from(count);
    if count + 5 != n {
        return Err(format!("byte count {count} for {n} bytes"));
    }
    if bytes.iter().fold(0u8, |s, b| s.wrapping_add(*b)) != 0 {
        return Err("bad checksum".into());
    }
    let data = bytes.get(4..4 + count).unwrap_or(&[]);
    Ok((count, u16::from_be_bytes([a0, a1]), ty, data))
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_decode() {
        let mut b = [0u8; 260];
        assert!(decode(b":00000001FF", &mut b).is_ok());
        assert!(decode(b":00000001FE", &mut b).is_err(), "checksum");
        assert!(decode(b":0000000", &mut b).is_err());
        assert!(decode(b":01000001FF", &mut b).is_err(), "count");
        assert!(decode(b":0G000001FF", &mut b).is_err());
        assert!(decode(b"00000001FF", &mut b).is_err());
        let long = [b'0'; 600];
        let mut l = alloc::vec![b':'];
        l.extend_from_slice(&long);
        assert!(decode(&l, &mut b).is_err());
    }

    #[test]
    fn eof_is_required_and_final() {
        assert!(spans(b":0100000000FF\n").is_err());
        assert_eq!(
            spans(b":0100000000FF\r\n:00000001FF\r\n\r\n"),
            Ok(alloc::vec![Region::new(0, 1)])
        );
        assert!(spans(b":00000001FF\n:0100000000FF\n").is_err());
        assert!(spans(b":00000001FF\n").is_err(), "no data");
    }
}
