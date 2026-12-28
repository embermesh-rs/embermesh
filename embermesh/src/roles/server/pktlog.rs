//! The packet log file of the repeater and the room server (`log start`, `log`, `log erase`).
//!
//! Upstream MeshCore appends one line per received or sent packet to `/packet_log`, with no size
//! limit. This keeps its line format and bounds the file: two segments of 8 KiB take turns (the
//! file system has no rename), and lines are batched in RAM so flash is written rarely.
//!
//! A line holds metadata only: the time, the length, the packet type, the route, the payload
//! length, the signal readings and, for four packet types, the one-byte destination and source
//! hashes. No other payload byte, no key and no text is ever written.

use core::fmt::Write as _;

use heapless::{String, Vec};
use meshcore::consts::{
    PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG,
};
use meshcore::packet::Packet;

use crate::cli::util::gmtime;
use crate::role::DumpSink;
use crate::storage::{SliceSource, Storage, StoreError};

/// The two segments; the log is the older one followed by the newer one.
pub const PKTLOG_PATHS: [&str; 2] = ["/packet_log", "/packet_log.1"];
/// A segment never grows past this many bytes.
pub const PKTLOG_SEGMENT_MAX: u32 = 8 * 1024;
/// The buffered lines are written once they reach this many bytes.
pub const PKTLOG_FLUSH_BYTES: usize = 768;
/// The buffered lines are written this long after the first of them.
pub const PKTLOG_FLUSH_MS: u32 = 60_000;

/// Least time between two timed or size-triggered flushes, so traffic in range cannot make the
/// node rewrite flash faster than this. `log stop`, `log erase`, `log` and a halt are not held.
pub const PKTLOG_MIN_GAP_MS: u32 = 30_000;
/// Free blocks the log leaves on the volume. The smallest `/lfs` is the nRF54L15's 23 blocks
/// of 4 KiB (the nRF52840 has 32), of which the log may fill about 5 for its two segments; the
/// rest is for the files that matter more, each rewritten with a spare copy.
pub const PKTLOG_RESERVE_BLOCKS: u32 = 8;

/// Size of the RAM line buffer.
const BUF_LEN: usize = 1024;
/// Longest line: the date, the longest RX line and both hashes fit well inside.
const LINE_LEN: usize = 160;
/// Room for `"\r\n  -> "`, the `log` reply and `"\r\n"`.
const TAIL_LEN: usize = 24;
/// Bytes read from a segment per call while dumping.
const DUMP_CHUNK: usize = 64;

/// The kinds of line.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// `logRx`, with the signal readings.
    Rx { score: f32 },
    /// `logTx`.
    Tx,
    /// `logTxFail`.
    TxFail,
}

/// The packet log: a RAM line buffer in front of two file segments.
///
/// Every field is zero in the blank state, so a role holding one can sit in `.bss`.
#[derive(Debug)]
pub struct PacketLog {
    /// `log start` was given (never saved: logging is off after every boot).
    on: bool,
    /// Lines not yet written.
    buf: Vec<u8, BUF_LEN>,
    /// The segment lines are appended to, 0 or 1.
    active: u8,
    /// `active` was chosen from the files (done once, on first use).
    resolved: bool,
    /// Millisecond clock when the first buffered line was added; only meaningful while `buf` is
    /// not empty.
    first_unflushed_ms: u32,
    /// Write the buffer at the next step (`log stop`).
    flush_now: bool,
    /// Millisecond clock at the last flush; only meaningful once `flushed_before` is set.
    last_flush_ms: u32,
    flushed_before: bool,
    /// `log erase` was given: the next save removes both segments.
    erase_pending: bool,
    /// `log` was given: the role holds back its reply for the dump.
    dump_requested: bool,
    /// The framed `log` reply, written after the file.
    tail: Vec<u8, TAIL_LEN>,
    /// Lines lost to a full buffer or a failed write.
    dropped: u32,
    /// Wall clock for the lines of the current poll, Unix seconds.
    epoch: u32,
    /// Millisecond clock for the current poll.
    now_ms: u32,
    /// RSSI of the frame being logged (`getLastRSSI`), from `log_rx_raw`.
    last_rssi: i16,
}

impl Default for PacketLog {
    fn default() -> Self {
        Self::new()
    }
}

impl PacketLog {
    /// A log that is off, with nothing buffered.
    pub const fn new() -> Self {
        Self {
            on: false,
            buf: Vec::new(),
            active: 0,
            resolved: false,
            first_unflushed_ms: 0,
            flush_now: false,
            last_flush_ms: 0,
            flushed_before: false,
            erase_pending: false,
            dump_requested: false,
            tail: Vec::new(),
            dropped: 0,
            epoch: 0,
            now_ms: 0,
            last_rssi: 0,
        }
    }

    /// `log start` and `log stop`. Stopping writes what is buffered at the next step.
    pub fn set_on(&mut self, on: bool) {
        self.on = on;
        // Only when something is waiting: a flag left set on an empty buffer would write the
        // first line of the next run at once.
        if !on && !self.buf.is_empty() {
            self.flush_now = true;
        }
    }

    /// Whether lines are being logged.
    #[cfg(test)]
    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Hands in the clocks before each mesh poll: the lines the poll produces carry `epoch`, and
    /// the flush timer starts from `now_ms`.
    pub fn set_clock(&mut self, epoch: u32, now_ms: u32) {
        self.epoch = epoch;
        self.now_ms = now_ms;
    }

    /// Keeps the RSSI of the frame whose `log_rx` follows (`log_rx_raw`).
    pub fn note_rssi(&mut self, rssi: f32) {
        // A saturating float to integer cast, like the C `(int)` of a reading in range.
        self.last_rssi = rssi as i16;
    }

    /// The RSSI of the frame last received ([`note_rssi`](Self::note_rssi)).
    pub(crate) const fn last_rssi(&self) -> i16 {
        self.last_rssi
    }

    /// `log erase`: both segments go at the next save.
    pub fn request_erase(&mut self) {
        self.erase_pending = true;
    }

    /// `log` (local only): the role dumps the file before it prints the reply.
    pub fn request_dump(&mut self) {
        self.dump_requested = true;
    }

    /// Called by the role after a CLI command. When `log` asked for a dump, keeps the framed
    /// `reply` for [`dump`](Self::dump) and returns true: the role must not print it. Returns
    /// false (print as usual) when no dump was asked or the reply does not fit.
    pub fn hold_reply(&mut self, reply: &str) -> bool {
        if !core::mem::take(&mut self.dump_requested) {
            return false;
        }
        self.tail.clear();
        let ok = self.tail.extend_from_slice(b"  -> ").is_ok()
            && self.tail.extend_from_slice(reply.as_bytes()).is_ok()
            && self.tail.extend_from_slice(b"\r\n").is_ok();
        if !ok {
            self.tail.clear();
        }
        ok
    }

    /// Lines lost to a full buffer or a failed write since boot.
    #[cfg(test)]
    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    /// Bytes waiting in the RAM buffer.
    #[cfg(test)]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Logs a received packet (`logRx`).
    pub fn push_rx(&mut self, p: &Packet, len: usize, score: f32) {
        self.push(Kind::Rx { score }, p, len);
    }

    /// Logs a sent packet (`logTx`).
    pub fn push_tx(&mut self, p: &Packet, len: usize) {
        self.push(Kind::Tx, p, len);
    }

    /// Logs a failed send (`logTxFail`).
    pub fn push_tx_fail(&mut self, p: &Packet, len: usize) {
        self.push(Kind::TxFail, p, len);
    }

    fn push(&mut self, kind: Kind, p: &Packet, len: usize) {
        if !self.on {
            return;
        }
        let mut line = String::<LINE_LEN>::new();
        let _ = self.format_line(&mut line, kind, p, len);
        if line.len() > BUF_LEN - self.buf.len() {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        if self.buf.is_empty() {
            self.first_unflushed_ms = self.now_ms;
        }
        // The check above guarantees the line fits.
        let _ = self.buf.extend_from_slice(line.as_bytes());
    }

    /// `getLogDateTime` and the `printf` of `logRx`, `logTx` and `logTxFail`.
    fn format_line(
        &self,
        out: &mut String<LINE_LEN>,
        kind: Kind,
        p: &Packet,
        len: usize,
    ) -> core::fmt::Result {
        let t = gmtime(self.epoch);
        write!(
            out,
            "{:02}:{:02}:{:02} - {}/{}/{} U: ",
            t.hour, t.min, t.sec, t.day, t.month, t.year
        )?;
        out.write_str(match kind {
            Kind::Rx { .. } => "RX",
            Kind::Tx => "TX",
            Kind::TxFail => "TX FAIL!",
        })?;
        write!(
            out,
            ", len={len} (type={}, route={}, payload_len={})",
            p.payload_type(),
            if p.is_route_direct() { 'D' } else { 'F' },
            p.payload_len
        )?;
        if let Kind::Rx { score } = kind {
            // `(int)` truncates toward zero, as `as` does.
            write!(
                out,
                " SNR={} RSSI={} score={}",
                p.snr() as i32,
                self.last_rssi,
                (score * 1000.0) as i32
            )?;
        }
        // The destination hash comes first in the payload, then the source hash.
        let hashes = matches!(
            p.payload_type(),
            PAYLOAD_TYPE_PATH | PAYLOAD_TYPE_REQ | PAYLOAD_TYPE_RESPONSE | PAYLOAD_TYPE_TXT_MSG
        );
        if kind != Kind::TxFail
            && hashes
            && p.payload_len >= 2
            && let [dst, src, ..] = p.payload
        {
            write!(out, " [{src:02X} -> {dst:02X}]")?;
        }
        out.write_char('\n')
    }

    /// Whether the buffer should be written now: it holds [`PKTLOG_FLUSH_BYTES`], its first
    /// line is [`PKTLOG_FLUSH_MS`] old, or `log stop` was given.
    pub fn flush_due(&self, now_ms: u32) -> bool {
        if self.buf.is_empty() {
            return false;
        }
        // Unsigned: the last flush is always in the past, and the log can have been off for more
        // than half of the millisecond clock's 49.7 days, which a signed gap reads as negative.
        let spaced =
            !self.flushed_before || now_ms.wrapping_sub(self.last_flush_ms) >= PKTLOG_MIN_GAP_MS;
        self.flush_now
            || (spaced
                && (self.buf.len() >= PKTLOG_FLUSH_BYTES
                    || (now_ms.wrapping_sub(self.first_unflushed_ms) as i32)
                        >= PKTLOG_FLUSH_MS as i32))
    }

    /// Whether the role should add `SaveMask::PKTLOG` now: a flush is due, an erase is waiting,
    /// or the node is about to halt with lines in the buffer.
    pub fn save_wanted(&self, now_ms: u32, halting: bool) -> bool {
        self.erase_pending || self.flush_due(now_ms) || (halting && !self.buf.is_empty())
    }

    /// When the next flush falls due, if lines are buffered: the age flush, or for a buffer that
    /// is already large, the end of the minimum gap. Never earlier than `flush_due` allows,
    /// since the age is longer than the gap.
    pub fn next_deadline(&self) -> Option<u32> {
        if self.buf.is_empty() {
            return None;
        }
        Some(
            if self.flushed_before && self.buf.len() >= PKTLOG_FLUSH_BYTES {
                self.last_flush_ms.wrapping_add(PKTLOG_MIN_GAP_MS)
            } else {
                self.first_unflushed_ms.wrapping_add(PKTLOG_FLUSH_MS)
            },
        )
    }

    /// Picks the segment to append to, once, from the files left by the last run.
    async fn resolve<S: Storage>(&mut self, s: &mut S) {
        if core::mem::replace(&mut self.resolved, true) {
            return;
        }
        let a = segment(s, 0).await.ok();
        let b = segment(s, 1).await.ok();
        // A segment that was left behind ends with an empty line (see `append`), which no other
        // segment does, so the one without it is the active one. This does not look at the
        // clock. If neither or both are closed (a power cut at the wrong moment), the shorter.
        self.active = match (a, b) {
            (Some((la, ca)), Some((lb, cb))) => match (ca, cb) {
                (true, false) => 1,
                (false, true) => 0,
                _ => u8::from(lb < la),
            },
            (None, Some(_)) => 1,
            _ => 0,
        };
    }

    /// The save step: removes both segments when `log erase` asked, then writes the buffer.
    ///
    /// # Errors
    ///
    /// The error of the write that failed. The buffered lines are dropped and counted then.
    pub async fn save<S: Storage>(&mut self, s: &mut S) -> Result<(), StoreError> {
        if self.erase_pending {
            self.erase(s).await;
        }
        self.flush(s).await
    }

    /// Appends the buffer to the active segment. A line that would pass the cap goes to the
    /// other segment, which is removed first.
    ///
    /// # Errors
    ///
    /// The storage error ([`StoreError::NoSpace`] when the volume is full). The buffered lines
    /// are dropped and added to [`dropped`](Self::dropped), so a failing volume never blocks
    /// another save or grows the buffer.
    pub async fn flush<S: Storage>(&mut self, s: &mut S) -> Result<(), StoreError> {
        self.flush_now = false;
        if self.buf.is_empty() {
            return Ok(());
        }
        self.last_flush_ms = self.now_ms;
        self.flushed_before = true;
        let r = self.append(s).await;
        if r.is_err() {
            let lines = self.buf.iter().filter(|&&b| b == b'\n').count();
            self.dropped = self.dropped.saturating_add(lines as u32);
        }
        self.buf.clear();
        r
    }

    async fn append<S: Storage>(&mut self, s: &mut S) -> Result<(), StoreError> {
        self.resolve(s).await;
        let seg = match segment(s, usize::from(self.active)).await {
            Ok(x) => Some(x),
            Err(StoreError::NotFound) => None,
            Err(e) => return Err(e),
        };
        let (used, closed) = seg.unwrap_or((0, false));
        let mut len = seg.map(|x| x.0);
        // One byte is kept for the closing empty line.
        if used > 0 && used as usize + self.buf.len() + 1 > PKTLOG_SEGMENT_MAX as usize {
            let other = 1 - self.active;
            remove_seg(s, usize::from(other)).await?;
            // Mark the old segment as closed so a boot can tell which one is newer without
            // trusting the clock. Skipped when an earlier, interrupted rotation did it.
            if !closed {
                write_seg(s, usize::from(self.active), Some(used), b"\n").await?;
            }
            self.active = other;
            len = None;
        }
        let idx = usize::from(self.active);
        self.check_room(s, idx).await?;
        write_seg(s, idx, len, &self.buf).await
    }

    /// Refuses the write when it would leave fewer than [`PKTLOG_RESERVE_BLOCKS`] blocks free
    /// on the volume: prefs, the ACL and the identity must always be able to save. The new
    /// bytes may need a fresh block, and the file system a spare one while it rewrites the
    /// tail, hence the `+ 1`.
    async fn check_room<S: Storage>(&self, s: &mut S, idx: usize) -> Result<(), StoreError> {
        let Some(f) = s.free_blocks(PKTLOG_PATHS[idx]).await? else {
            return Ok(());
        };
        let need = (self.buf.len() as u32).div_ceil(f.block_size.max(1)) + 1;
        if f.free < need.saturating_add(PKTLOG_RESERVE_BLOCKS) {
            return Err(StoreError::NoSpace);
        }
        Ok(())
    }

    /// Removes both segments and forgets the buffered lines (`log erase`). Files that are not
    /// there are fine.
    pub async fn erase<S: Storage>(&mut self, s: &mut S) {
        for idx in 0..PKTLOG_PATHS.len() {
            let _ = remove_seg(s, idx).await;
        }
        self.buf.clear();
        self.active = 0;
        self.resolved = true;
        self.flush_now = false;
        self.erase_pending = false;
    }

    /// Streams the log to `out`: the full segment first (the role saves the buffered lines
    /// before it asks for the dump), then the active one, then the held `log` reply. One loop
    /// and one `emit` call serve all three, which keeps the code small.
    pub async fn dump<S: Storage, K: DumpSink + ?Sized>(&mut self, s: &mut S, out: &mut K) {
        self.resolve(s).await;
        let newer = usize::from(self.active);
        let mut buf = [0u8; DUMP_CHUNK];
        for part in 0..3 {
            let mut at = 0u32;
            loop {
                let n = match part {
                    0 | 1 => read_seg(s, if part == 0 { 1 - newer } else { newer }, at, &mut buf)
                        .await
                        .unwrap_or(0),
                    // The held reply fits one chunk.
                    _ if at == 0 => {
                        let n = self.tail.len().min(DUMP_CHUNK);
                        buf[..n].copy_from_slice(&self.tail[..n]);
                        n
                    }
                    _ => 0,
                };
                if n == 0 {
                    break;
                }
                if !emit(out, &buf[..n]).await {
                    self.tail.clear();
                    return;
                }
                at = at.saturating_add(n as u32);
            }
        }
        self.tail.clear();
    }
}

/// Each storage call has one call site, because the volume code behind it is large.
async fn remove_seg<S: Storage>(s: &mut S, idx: usize) -> Result<(), StoreError> {
    match s.remove(PKTLOG_PATHS[idx]).await {
        Err(StoreError::NotFound) => Ok(()),
        r => r,
    }
}

async fn read_seg<S: Storage>(
    s: &mut S,
    idx: usize,
    at: u32,
    buf: &mut [u8],
) -> Result<usize, StoreError> {
    s.read(PKTLOG_PATHS[idx], at, buf).await
}

/// Appends `data` at `at`, or creates the segment with `data` when `at` is `None`.
async fn write_seg<S: Storage>(
    s: &mut S,
    idx: usize,
    at: Option<u32>,
    data: &[u8],
) -> Result<(), StoreError> {
    let path = PKTLOG_PATHS[idx];
    if at.is_none() {
        // `write_atomic` is already in the image for the other stores; `write_in_place` would
        // be a second copy of the file-writing code for this one use.
        s.write_atomic(path, &mut SliceSource::new(&[])).await?;
    }
    s.write_at(path, at.unwrap_or(0), data).await
}

/// Length of segment `idx` and whether a rotation closed it (its last two bytes are `"\n\n"`).
async fn segment<S: Storage>(s: &mut S, idx: usize) -> Result<(u32, bool), StoreError> {
    let path = PKTLOG_PATHS[idx];
    let len = s.len(path).await?;
    let mut tail = [0u8; 2];
    let closed = match len.checked_sub(2) {
        Some(at) => matches!(read_seg(s, idx, at, &mut tail).await, Ok(2)) && tail == *b"\n\n",
        None => false,
    };
    Ok((len, closed))
}

/// Writes all of `data` to `out`, waiting whenever the sink is full. False when the sink gave up.
async fn emit<K: DumpSink + ?Sized>(out: &mut K, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = out.write(data).min(data.len());
        data = &data[n..];
        if n == 0 && !out.wait().await {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::string::String as StdString;
    use std::vec::Vec as StdVec;
    use std::{format, vec};

    use meshcore::consts::{PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_GRP_TXT};

    use super::*;
    use crate::storage::ram::{RamStorage, block_on};

    type Ram = RamStorage<4, 16384>;

    /// 2024-05-15 11:12:31 UTC.
    const T0: u32 = 1_715_771_551;

    fn log_on() -> PacketLog {
        let mut l = PacketLog::new();
        l.set_on(true);
        l.set_clock(T0, 1_000);
        l
    }

    fn pkt(kind: u8, direct: bool, payload: &[u8]) -> Packet {
        let mut p = Packet::new();
        p.header = (kind << 2) | if direct { 2 } else { 1 };
        p.payload_len = payload.len() as u8;
        p.payload[..payload.len()].copy_from_slice(payload);
        p
    }

    fn text(l: &PacketLog) -> StdString {
        StdString::from_utf8(l.buf.to_vec()).expect("ascii")
    }

    fn dump_all(l: &mut PacketLog, s: &mut Ram) -> StdVec<u8> {
        // The role saves before it dumps.
        let _ = block_on(l.save(s));
        let mut got = StdVec::new();
        block_on(l.dump(s, &mut |b: &[u8]| got.extend_from_slice(b)));
        got
    }

    #[test]
    fn rx_line_for_the_four_addressed_types() {
        let mut l = log_on();
        l.note_rssi(-97.4);
        for (t, name) in [
            (PAYLOAD_TYPE_PATH, "8"),
            (PAYLOAD_TYPE_REQ, "0"),
            (PAYLOAD_TYPE_RESPONSE, "1"),
            (PAYLOAD_TYPE_TXT_MSG, "2"),
        ] {
            let mut p = pkt(t, false, &[0xBB, 0xAA, 1, 2, 3]);
            p.snr_q4 = -26; // -6.5 dB, truncated to -6
            l.push_rx(&p, 40, 0.8765);
            let want = format!(
                "11:12:31 - 15/5/2024 U: RX, len=40 (type={name}, route=F, payload_len=5) SNR=-6 RSSI=-97 score=876 [AA -> BB]\n"
            );
            assert_eq!(text(&l), want);
            l.buf.clear();
        }
    }

    #[test]
    fn rx_line_without_hashes_for_other_types() {
        let mut l = log_on();
        l.note_rssi(-80.0);
        let mut p = pkt(PAYLOAD_TYPE_ADVERT, true, &[9; 100]);
        p.snr_q4 = 22;
        l.push_rx(&p, 107, 1.0);
        assert_eq!(
            text(&l),
            "11:12:31 - 15/5/2024 U: RX, len=107 (type=4, route=D, payload_len=100) SNR=5 RSSI=-80 score=1000\n"
        );
        l.buf.clear();
        l.push_rx(&pkt(PAYLOAD_TYPE_GRP_TXT, false, &[1, 2, 3]), 9, 0.0);
        assert!(!text(&l).contains('['));
    }

    #[test]
    fn tx_and_tx_fail_lines() {
        let mut l = log_on();
        l.push_tx(&pkt(PAYLOAD_TYPE_TXT_MSG, true, &[0x01, 0x02, 7]), 12);
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 20);
        l.push_tx_fail(&pkt(PAYLOAD_TYPE_TXT_MSG, true, &[0x01, 0x02, 7]), 12);
        assert_eq!(
            text(&l),
            "11:12:31 - 15/5/2024 U: TX, len=12 (type=2, route=D, payload_len=3) [02 -> 01]\n\
             11:12:31 - 15/5/2024 U: TX, len=20 (type=4, route=F, payload_len=4)\n\
             11:12:31 - 15/5/2024 U: TX FAIL!, len=12 (type=2, route=D, payload_len=3)\n"
        );
    }

    #[test]
    fn a_short_payload_has_no_hash_part() {
        let mut l = log_on();
        l.push_tx(&pkt(PAYLOAD_TYPE_REQ, false, &[0x11]), 5);
        assert!(!text(&l).contains('['));
    }

    #[test]
    fn no_payload_byte_beyond_the_two_hashes() {
        let mut l = log_on();
        let mut payload = [0xEEu8; 60];
        payload[0] = 0x10;
        payload[1] = 0x20;
        for t in [PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_TXT_MSG, PAYLOAD_TYPE_ADVERT] {
            l.push_rx(&pkt(t, false, &payload), 70, 0.5);
            l.push_tx(&pkt(t, false, &payload), 70);
        }
        let t = text(&l);
        assert!(t.contains("[20 -> 10]"));
        assert!(!t.contains("EE") && !t.contains("ee"));
        // The line holds only the fields of the format: no run of payload as hex or text.
        assert!(t.is_ascii());
    }

    #[test]
    fn off_logs_nothing_and_starts_off() {
        let mut l = PacketLog::new();
        assert!(!l.is_on());
        l.push_rx(&pkt(PAYLOAD_TYPE_REQ, false, &[1, 2]), 5, 0.5);
        l.push_tx(&pkt(PAYLOAD_TYPE_REQ, false, &[1, 2]), 5);
        l.push_tx_fail(&pkt(PAYLOAD_TYPE_REQ, false, &[1, 2]), 5);
        assert_eq!(l.buffered(), 0);
        assert_eq!(l.next_deadline(), None);
    }

    #[test]
    fn flush_triggers() {
        let mut l = log_on();
        let p = pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]);
        assert!(!l.flush_due(1_000));
        l.push_tx(&p, 10);
        // Age: 60 s after the first unflushed line.
        assert_eq!(l.next_deadline(), Some(1_000 + PKTLOG_FLUSH_MS));
        assert!(!l.flush_due(1_000 + PKTLOG_FLUSH_MS - 1));
        assert!(l.flush_due(1_000 + PKTLOG_FLUSH_MS));
        // Wrap-safe.
        let mut w = PacketLog::new();
        w.set_on(true);
        w.set_clock(T0, u32::MAX - 10);
        w.push_tx(&p, 10);
        assert!(!w.flush_due(u32::MAX));
        assert!(w.flush_due(PKTLOG_FLUSH_MS - 11));
        // Size: 768 bytes.
        let mut l = log_on();
        while l.buffered() < PKTLOG_FLUSH_BYTES {
            assert!(!l.flush_due(1_000));
            l.push_tx(&p, 10);
        }
        assert!(l.flush_due(1_000));
        // `log stop` writes at once, and only when something is buffered.
        let mut l = log_on();
        l.set_on(false);
        assert!(!l.flush_due(1_000));
        let mut l = log_on();
        l.push_tx(&p, 10);
        l.set_on(false);
        assert!(l.flush_due(1_000));
        // A halt with lines in the buffer, an erase, and nothing to do.
        let mut l = log_on();
        assert!(!l.save_wanted(1_000, true));
        l.push_tx(&p, 10);
        assert!(!l.save_wanted(1_000, false));
        assert!(l.save_wanted(1_000, true));
        let mut l = log_on();
        l.request_erase();
        assert!(l.save_wanted(1_000, false));
    }

    #[test]
    fn flushes_are_spaced_and_a_full_buffer_drops() {
        let p = pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]);
        let mut l = log_on();
        let mut s = Ram::new();
        while l.buffered() < PKTLOG_FLUSH_BYTES {
            l.push_tx(&p, 1);
        }
        assert!(l.flush_due(1_000), "the first flush is not held");
        block_on(l.flush(&mut s)).expect("flush");
        // Traffic fills the buffer again right away: no flush inside the gap.
        l.set_clock(T0, 2_000);
        while l.buffered() < PKTLOG_FLUSH_BYTES {
            l.push_tx(&p, 1);
        }
        assert!(!l.flush_due(2_000));
        assert!(!l.flush_due(1_000 + PKTLOG_MIN_GAP_MS - 1));
        assert_eq!(l.next_deadline(), Some(1_000 + PKTLOG_MIN_GAP_MS));
        assert!(l.flush_due(1_000 + PKTLOG_MIN_GAP_MS));
        // Meanwhile a full buffer drops new lines and counts them.
        for _ in 0..20 {
            l.push_tx(&p, 1);
        }
        assert!(l.buffered() <= BUF_LEN && l.dropped() > 0);
        // A halt, `log stop` and a dump are not held back.
        assert!(l.save_wanted(2_000, true));
        l.set_on(false);
        assert!(l.flush_due(2_000));
        block_on(l.save(&mut s)).expect("save");
        assert_eq!(l.buffered(), 0);
        // The age limit is longer than the gap, so a deadline is never already past.
        const _: () = assert!(PKTLOG_FLUSH_MS > PKTLOG_MIN_GAP_MS);
    }

    /// `log stop`, a pause, `log start`: the lines reach flash again however long the pause was,
    /// also between half a wrap of the millisecond clock (24.9 days) and a whole one (49.7).
    #[test]
    fn flushes_resume_after_a_pause_of_any_length() {
        const DAY_MS: u64 = 86_400_000;
        let p = pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]);
        for days in [1, 24, 25, 30, 40, 49, 50, 60, 80] {
            let mut l = log_on();
            let mut s = Ram::new();
            l.push_tx(&p, 1);
            l.set_on(false);
            block_on(l.save(&mut s)).expect("save");
            let start = (1_000 + days * DAY_MS) as u32;
            l.set_clock(T0, start);
            l.set_on(true);
            l.push_tx(&p, 1);
            assert!(!l.flush_due(start), "{days} days: batched");
            let at = l.next_deadline().expect("lines are waiting");
            assert_eq!(at, start.wrapping_add(PKTLOG_FLUSH_MS), "{days} days");
            assert!(l.flush_due(at), "{days} days: due at the deadline");
            while l.buffered() < PKTLOG_FLUSH_BYTES {
                l.push_tx(&p, 1);
            }
            assert!(l.flush_due(start), "{days} days: due when full");
        }
    }

    #[test]
    fn full_buffer_drops_and_counts() {
        let mut l = log_on();
        let p = pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]);
        for _ in 0..40 {
            l.push_tx(&p, 10);
        }
        assert!(l.buffered() <= BUF_LEN);
        assert!(l.dropped() > 0);
        let kept = text(&l).lines().count() as u32;
        assert_eq!(kept + l.dropped(), 40);
    }

    #[test]
    fn flush_appends_and_dump_reads_it_back() {
        let mut l = log_on();
        let mut s = Ram::new();
        let p = pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]);
        l.push_tx(&p, 1);
        block_on(l.flush(&mut s)).expect("first flush creates the file");
        l.push_tx(&p, 2);
        block_on(l.flush(&mut s)).expect("second flush appends");
        assert_eq!(l.buffered(), 0);
        let file = s.get(PKTLOG_PATHS[0]).expect("segment 0");
        let t = StdString::from_utf8(file.to_vec()).expect("ascii");
        assert_eq!(t.lines().count(), 2);
        assert!(t.contains("len=1 ") && t.contains("len=2 "));
        assert!(s.get(PKTLOG_PATHS[1]).is_none());
    }

    #[test]
    fn dump_after_the_save_ends_with_the_held_reply() {
        let mut l = log_on();
        let mut s = Ram::new();
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 7);
        l.request_dump();
        assert!(l.hold_reply("   EOF"));
        let got = dump_all(&mut l, &mut s);
        let t = StdString::from_utf8(got).expect("ascii");
        let (lines, tail) = t.split_at(t.find("  -> ").expect("reply"));
        assert!(lines.contains("TX, len=7"));
        assert_eq!(tail, "  ->    EOF\r\n");
        // The reply is printed once.
        assert!(dump_all(&mut l, &mut s).ends_with(b"\n"));
    }

    #[test]
    fn hold_reply_only_after_a_dump_request() {
        let mut l = log_on();
        assert!(!l.hold_reply("   EOF"));
        l.request_dump();
        assert!(!l.hold_reply("a reply that is much too long to be framed in the tail"));
        // The request is consumed even when the reply could not be held.
        assert!(!l.hold_reply("   EOF"));
    }

    #[test]
    fn empty_log_dumps_only_the_reply() {
        let mut l = log_on();
        let mut s = Ram::new();
        l.request_dump();
        assert!(l.hold_reply("   EOF"));
        assert_eq!(dump_all(&mut l, &mut s), b"  ->    EOF\r\n");
    }

    /// Fills the log until it has rotated, then checks order and the cap.
    fn fill(l: &mut PacketLog, s: &mut Ram, lines: u32) {
        for i in 0..lines {
            l.set_clock(T0 + i, 1_000);
            l.push_tx(
                &pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]),
                (i % 200) as usize,
            );
            if l.buffered() >= PKTLOG_FLUSH_BYTES {
                block_on(l.flush(s)).expect("flush");
            }
        }
        block_on(l.flush(s)).expect("final flush");
    }

    #[test]
    fn rotation_keeps_segments_under_the_cap_and_dump_is_in_order() {
        let mut l = log_on();
        let mut s = Ram::new();
        fill(&mut l, &mut s, 400);
        let a = s.get(PKTLOG_PATHS[0]).map_or(0, <[u8]>::len);
        let b = s.get(PKTLOG_PATHS[1]).map_or(0, <[u8]>::len);
        assert!(a > 0 && b > 0, "both segments in use: {a} {b}");
        assert!(a <= PKTLOG_SEGMENT_MAX as usize && b <= PKTLOG_SEGMENT_MAX as usize);
        let t = StdString::from_utf8(dump_all(&mut l, &mut s)).expect("ascii");
        // Seconds count up through the date, so the order of lines is checkable: the timestamps
        // never go backwards across the two segments.
        let secs: StdVec<u32> = t
            .lines()
            .filter(|ln| !ln.is_empty())
            .map(|ln| {
                let hms = &ln[..8];
                let h: u32 = hms[..2].parse().expect("h");
                let m: u32 = hms[3..5].parse().expect("m");
                let sec: u32 = hms[6..8].parse().expect("s");
                h * 3600 + m * 60 + sec
            })
            .collect();
        assert!(secs.len() > 100);
        assert!(secs.windows(2).all(|w| w[1] == w[0] + 1), "{secs:?}");
        // The newest line is the last one.
        assert_eq!(secs.last().copied(), Some((T0 + 399) % 86_400));
    }

    #[test]
    fn rotation_removes_the_older_segment() {
        let mut l = log_on();
        let mut s = Ram::new();
        fill(&mut l, &mut s, 400);
        let first_before = s.get(PKTLOG_PATHS[0]).expect("seg 0").to_vec();
        // Keep writing until segment 1 fills and the log turns back to segment 0.
        fill(&mut l, &mut s, 400);
        fill(&mut l, &mut s, 400);
        let first_after = s.get(PKTLOG_PATHS[0]).expect("seg 0").to_vec();
        assert_ne!(first_before, first_after);
        let total: usize = PKTLOG_PATHS
            .iter()
            .map(|p| s.get(p).map_or(0, <[u8]>::len))
            .sum();
        assert!(total <= 2 * PKTLOG_SEGMENT_MAX as usize);
    }

    #[test]
    fn boot_picks_the_segment_under_the_cap_or_the_smaller() {
        let full = vec![b'x'; PKTLOG_SEGMENT_MAX as usize];
        let part = vec![b'y'; 100];
        let more = vec![b'z'; 200];
        let pick = |a: Option<&[u8]>, b: Option<&[u8]>| {
            let mut s = Ram::new();
            if let Some(a) = a {
                s.put(PKTLOG_PATHS[0], a).expect("put");
            }
            if let Some(b) = b {
                s.put(PKTLOG_PATHS[1], b).expect("put");
            }
            let mut l = log_on();
            block_on(l.resolve(&mut s));
            l.active
        };
        assert_eq!(pick(None, None), 0);
        assert_eq!(pick(Some(&part), None), 0);
        assert_eq!(pick(None, Some(&part)), 1);
        assert_eq!(pick(Some(&full), Some(&part)), 1);
        assert_eq!(pick(Some(&part), Some(&full)), 0);
        assert_eq!(pick(Some(&part), Some(&more)), 0);
        assert_eq!(pick(Some(&more), Some(&part)), 1);
    }

    #[test]
    fn rotation_closes_the_old_segment_with_an_empty_line() {
        let mut l = log_on();
        let mut s = Ram::new();
        fill(&mut l, &mut s, 400);
        let old = s.get(PKTLOG_PATHS[usize::from(1 - l.active)]).expect("old");
        let new = s.get(PKTLOG_PATHS[usize::from(l.active)]).expect("new");
        assert!(old.ends_with(b"\n\n"));
        assert!(!new.ends_with(b"\n\n"));
        assert!(old.len() <= PKTLOG_SEGMENT_MAX as usize);
    }

    #[test]
    fn boot_after_a_rotation_ignores_a_clock_that_went_backwards() {
        // Both segments are nearly full, and the newer one holds the earlier dates: the node
        // booted without a clock after the rotation.
        let mut l = log_on();
        let mut s = Ram::new();
        fill(&mut l, &mut s, 400);
        let active = l.active;
        let old_before = s
            .get(PKTLOG_PATHS[usize::from(1 - active)])
            .expect("old")
            .to_vec();
        let new_before = s
            .get(PKTLOG_PATHS[usize::from(active)])
            .expect("new")
            .to_vec();
        for len in [0usize, 7_300, 7_800] {
            // Grow the active segment to `len` bytes of whole lines, so both sit above any
            // size threshold, then boot with the clock at 1970.
            let mut s = Ram::new();
            s.put(PKTLOG_PATHS[usize::from(1 - active)], &old_before)
                .expect("put");
            let path = PKTLOG_PATHS[usize::from(active)];
            let mut cur = new_before.clone();
            while cur.len() < len {
                cur.extend_from_slice(
                    b"00:00:01 - 1/1/1970 U: TX, len=1 (type=4, route=F, payload_len=4)\n",
                );
            }
            s.put(path, &cur).expect("put");
            let mut l2 = PacketLog::new();
            l2.set_on(true);
            l2.set_clock(5, 0);
            block_on(l2.resolve(&mut s));
            assert_eq!(l2.active, active, "len {len}");
            l2.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 1);
            block_on(l2.flush(&mut s)).expect("flush");
            assert_eq!(
                s.get(PKTLOG_PATHS[usize::from(1 - active)]).expect("old"),
                &old_before[..],
                "the older data is untouched"
            );
        }
    }

    #[test]
    fn boot_with_neither_or_both_closed_picks_the_shorter() {
        let mut s = Ram::new();
        s.put(PKTLOG_PATHS[0], b"a\n\n").expect("put");
        s.put(PKTLOG_PATHS[1], b"bbbb\n\n").expect("put");
        let mut l = log_on();
        block_on(l.resolve(&mut s));
        assert_eq!(l.active, 0);
    }

    #[test]
    fn stopping_an_empty_log_leaves_no_stale_flush() {
        let mut l = log_on();
        l.set_on(false);
        l.set_on(true);
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 1);
        assert!(!l.flush_due(1_000));
        assert!(!l.save_wanted(1_000, false));
    }

    /// A volume that reports a fixed number of free blocks.
    struct Tight {
        inner: Ram,
        free: u32,
    }

    impl Storage for Tight {
        async fn read(&mut self, p: &str, o: u32, b: &mut [u8]) -> Result<usize, StoreError> {
            self.inner.read(p, o, b).await
        }
        async fn len(&mut self, p: &str) -> Result<u32, StoreError> {
            self.inner.len(p).await
        }
        async fn write_atomic<W: crate::storage::WriteSource>(
            &mut self,
            p: &str,
            w: &mut W,
        ) -> Result<(), StoreError> {
            self.inner.write_atomic(p, w).await
        }
        async fn write_in_place<W: crate::storage::WriteSource>(
            &mut self,
            p: &str,
            w: &mut W,
        ) -> Result<(), StoreError> {
            self.inner.write_in_place(p, w).await
        }
        async fn write_at(&mut self, p: &str, o: u32, d: &[u8]) -> Result<(), StoreError> {
            self.inner.write_at(p, o, d).await
        }
        async fn free_blocks(
            &mut self,
            _p: &str,
        ) -> Result<Option<crate::storage::FreeBlocks>, StoreError> {
            Ok(Some(crate::storage::FreeBlocks {
                free: self.free,
                block_size: 4096,
            }))
        }
        async fn remove(&mut self, p: &str) -> Result<(), StoreError> {
            self.inner.remove(p).await
        }
        async fn format(&mut self) -> Result<(), StoreError> {
            self.inner.format().await
        }
    }

    #[test]
    fn the_log_leaves_a_reserve_of_free_blocks() {
        let mut l = log_on();
        let p = pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]);
        // Needs one block for 100 bytes and one spare, on top of the reserve.
        let enough = PKTLOG_RESERVE_BLOCKS + 2;
        let mut s = Tight {
            inner: Ram::new(),
            free: enough - 1,
        };
        l.push_tx(&p, 1);
        l.push_tx(&p, 2);
        assert_eq!(block_on(l.flush(&mut s)), Err(StoreError::NoSpace));
        assert_eq!(l.dropped(), 2);
        assert!(s.inner.get(PKTLOG_PATHS[0]).is_none(), "nothing written");
        s.free = enough;
        l.push_tx(&p, 3);
        block_on(l.flush(&mut s)).expect("room again");
        assert!(s.inner.get(PKTLOG_PATHS[0]).is_some());
    }

    /// A sink that takes `room` bytes per round and refills after each wait.
    struct Slow {
        got: StdVec<u8>,
        room: usize,
        left: usize,
        waits: u32,
        give_up_after: u32,
    }

    impl DumpSink for Slow {
        fn write(&mut self, data: &[u8]) -> usize {
            let n = data.len().min(self.left);
            self.got.extend_from_slice(&data[..n]);
            self.left -= n;
            n
        }
        async fn wait(&mut self) -> bool {
            self.waits += 1;
            self.left = self.room;
            self.waits <= self.give_up_after
        }
    }

    #[test]
    fn a_slow_sink_gets_the_whole_log_in_order_then_the_reply() {
        let mut l = log_on();
        let mut s = Ram::new();
        fill(&mut l, &mut s, 400);
        l.request_dump();
        assert!(l.hold_reply("   EOF"));
        let mut slow = Slow {
            got: StdVec::new(),
            room: 50,
            left: 50,
            waits: 0,
            give_up_after: u32::MAX,
        };
        block_on(l.dump(&mut s, &mut slow));
        let fast = {
            let mut l2 = log_on();
            l2.request_dump();
            assert!(l2.hold_reply("   EOF"));
            dump_all(&mut l2, &mut s)
        };
        assert!(slow.waits > 100);
        assert_eq!(slow.got, fast);
        assert!(slow.got.ends_with(b"  ->    EOF\r\n"));
    }

    #[test]
    fn a_sink_that_gives_up_ends_the_dump_without_the_reply() {
        let mut l = log_on();
        let mut s = Ram::new();
        fill(&mut l, &mut s, 100);
        l.request_dump();
        assert!(l.hold_reply("   EOF"));
        let mut slow = Slow {
            got: StdVec::new(),
            room: 10,
            left: 10,
            waits: 0,
            give_up_after: 3,
        };
        block_on(l.dump(&mut s, &mut slow));
        assert_eq!(slow.got.len(), 40);
        assert!(!slow.got.ends_with(b"\r\n"));
        // The held reply is dropped, not printed by a later dump.
        assert_eq!(
            dump_all(&mut l, &mut s)
                .iter()
                .filter(|&&b| b == b'>')
                .count(),
            0
        );
    }

    #[test]
    fn appends_continue_in_the_segment_boot_picked() {
        let mut s = Ram::new();
        s.put(PKTLOG_PATHS[0], &vec![b'x'; PKTLOG_SEGMENT_MAX as usize])
            .expect("put");
        s.put(PKTLOG_PATHS[1], b"old line\n").expect("put");
        let mut l = log_on();
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 3);
        block_on(l.flush(&mut s)).expect("flush");
        assert_eq!(s.get(PKTLOG_PATHS[0]).map(<[u8]>::len), Some(8192));
        let seg1 = s.get(PKTLOG_PATHS[1]).expect("seg 1");
        assert!(seg1.starts_with(b"old line\n") && seg1.len() > 9);
    }

    #[test]
    fn erase_removes_both_segments_and_the_buffer() {
        let mut l = log_on();
        let mut s = Ram::new();
        fill(&mut l, &mut s, 400);
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 1);
        l.request_erase();
        block_on(l.save(&mut s)).expect("save");
        assert!(s.get(PKTLOG_PATHS[0]).is_none() && s.get(PKTLOG_PATHS[1]).is_none());
        assert_eq!(l.buffered(), 0);
        assert!(!l.save_wanted(1_000, true));
        // Erasing an absent log is fine, and the log keeps working afterwards.
        block_on(l.erase(&mut s));
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 2);
        block_on(l.flush(&mut s)).expect("flush");
        assert!(s.get(PKTLOG_PATHS[0]).is_some());
    }

    #[test]
    fn no_space_drops_the_lines_and_counts_them() {
        let mut l = log_on();
        // A volume of 64 bytes cannot hold even one line.
        let mut s = RamStorage::<4, 64>::new();
        let p = pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]);
        l.push_tx(&p, 1);
        l.push_tx(&p, 2);
        assert_eq!(block_on(l.flush(&mut s)), Err(StoreError::NoSpace));
        assert_eq!(l.buffered(), 0);
        assert_eq!(l.dropped(), 2);
        // The next lines are accepted again.
        l.push_tx(&p, 3);
        assert!(l.buffered() > 0);
    }

    #[test]
    fn io_error_drops_the_lines_too() {
        let mut l = log_on();
        let mut s = Ram::new();
        s.fail_writes = 1;
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 1);
        assert_eq!(block_on(l.flush(&mut s)), Err(StoreError::Io));
        assert_eq!(l.dropped(), 1);
        assert_eq!(l.buffered(), 0);
    }

    #[test]
    fn flush_of_an_empty_buffer_touches_nothing() {
        let mut l = log_on();
        let mut s = Ram::new();
        block_on(l.flush(&mut s)).expect("nothing to do");
        assert_eq!(s.writes, 0);
    }

    #[test]
    fn date_wraps_like_gmtime() {
        let mut l = PacketLog::new();
        l.set_on(true);
        l.set_clock(0, 0);
        l.push_tx(&pkt(PAYLOAD_TYPE_ADVERT, false, &[0; 4]), 1);
        assert!(text(&l).starts_with("00:00:00 - 1/1/1970 U: TX"));
    }
}
