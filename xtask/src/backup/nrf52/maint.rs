//! The host side of the `maint` protocol: a client over any byte link, and the serial link.
//!
//! The device is untrusted input. Replies are matched on the sequence number, every wait has a
//! deadline, and INFO is checked against the layout the host expects before anything is sized
//! from it. Payload bytes are never printed.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use em_maint::args::{FLAG_WRITE_DISABLED, Info, ReadArgs, ShaArgs, WriteArgs};
use em_maint::frame::encode_request;
use em_maint::{
    Cmd, DecodeError, MAX_DATA, MAX_FRAME, PROTOCOL_VERSION, Receiver, Region, SECTOR_LEN, Status,
};

use crate::backup::hash::sha256_hex;
use crate::backup::layout::{Layout, Space};
use crate::flash::run_bounded;
use crate::{Error, Result};

/// Most stale bytes read before a request, and the longest time spent reading them.
const DRAIN_BYTES: usize = 64 * 1024;
const DRAIN_TIME: Duration = Duration::from_millis(100);

/// A byte link to the device.
pub trait Link {
    /// Sends all of `data`, or fails.
    fn send(&mut self, data: &[u8]) -> Result<()>;
    /// Receives at least one byte into `buf` and returns how many, or `Ok(0)` if none came
    /// within `wait`.
    fn recv(&mut self, buf: &mut [u8], wait: Duration) -> Result<usize>;
}

/// How long the client waits for each kind of reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// INFO, READ, and SHA256 of an internal region.
    pub reply: Duration,
    /// WRITE_SECTOR: an erase, a program and a read-back.
    pub write: Duration,
    /// SHA256 of the external flash, which the device computes before it answers.
    pub ext_sha: Duration,
    /// Tries for a request that got no reply.
    pub tries: u32,
    /// The line counts as idle after this long without a byte (the device then starts afresh
    /// after a bad frame).
    pub gap: Duration,
}

impl Timeouts {
    /// The limits used with a real device.
    pub const DEVICE: Timeouts = Timeouts {
        reply: Duration::from_secs(3),
        write: Duration::from_secs(6),
        ext_sha: Duration::from_secs(20),
        tries: 3,
        gap: Duration::from_millis(60),
    };
}

/// Why a request did not give a reply payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// No valid reply came in time. For a write this means the sector state is unknown.
    NoReply,
    /// The device answered with a status other than OK.
    Status(Status),
    /// The link failed.
    Link(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::NoReply => f.write_str("no reply from the device"),
            CallError::Status(s) => write!(f, "the device answered {s:?}"),
            CallError::Link(e) => write!(f, "link error: {e}"),
        }
    }
}

impl From<CallError> for Error {
    fn from(e: CallError) -> Error {
        Error::from(e.to_string())
    }
}

/// The 32 bytes of a SHA-256 as 64 lowercase hex digits.
fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// A client of one device.
pub struct Client<L: Link> {
    link: L,
    rx: Box<Receiver>,
    seq: u8,
    t: Timeouts,
}

impl<L: Link> Client<L> {
    /// A client over `link`.
    pub fn new(link: L, t: Timeouts) -> Client<L> {
        Client {
            link,
            rx: Box::new(Receiver::new()),
            seq: 0,
            t,
        }
    }

    /// Takes the link back (to close it).
    #[cfg(test)]
    pub fn into_link(self) -> L {
        self.link
    }

    /// Sends one request and waits for the reply with its sequence number. Frames with another
    /// sequence number (late replies to earlier tries) and damaged frames are skipped.
    fn call_once(
        &mut self,
        cmd: Cmd,
        payload: &[u8],
        wait: Duration,
    ) -> std::result::Result<Vec<u8>, CallError> {
        let link_err = |e: Error| CallError::Link(e.to_string());
        // Anything still in flight from an earlier call is stale. A device that never stops
        // sending must not hold the tool here: the drain ends after DRAIN_BYTES or DRAIN_TIME.
        let mut scratch = [0u8; 256];
        let (mut drained, drain_end) = (0usize, Instant::now() + DRAIN_TIME);
        loop {
            let n = self
                .link
                .recv(&mut scratch, Duration::ZERO)
                .map_err(link_err)?;
            if n == 0 {
                break;
            }
            drained += n;
            if drained > DRAIN_BYTES || Instant::now() >= drain_end {
                return Err(CallError::Link(
                    "the device keeps sending without being asked".into(),
                ));
            }
        }
        self.rx.clear();
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let mut out = vec![0u8; MAX_FRAME];
        let n = encode_request(&mut out, cmd, seq, payload)
            .map_err(|e| CallError::Link(e.to_string()))?;
        let sent = self.link.send(&out[..n]);
        // The frame may hold a whole sector.
        out.fill(0);
        sent.map_err(link_err)?;
        let end = Instant::now() + wait;
        let mut buf = [0u8; 512];
        loop {
            let now = Instant::now();
            if now >= end {
                return Err(CallError::NoReply);
            }
            let slice = (end - now).min(self.t.gap);
            let got = self.link.recv(&mut buf, slice).map_err(link_err)?;
            if got == 0 {
                // A quiet line ends the discarding that a bad frame began.
                self.rx.gap();
                continue;
            }
            let mut left = &buf[..got];
            while !left.is_empty() {
                let took = self.rx.push(left);
                left = &left[took..];
                let mut progressed = took > 0;
                while let Some(next) = self.rx.next_response() {
                    progressed = true;
                    match next {
                        Ok(r) if r.seq == seq => {
                            return match r.status {
                                Status::Ok => Ok(r.payload.to_vec()),
                                s => Err(CallError::Status(s)),
                            };
                        }
                        Ok(_) | Err(DecodeError::UnknownStatus { .. }) => {}
                        Err(_) => break,
                    }
                }
                if !progressed {
                    self.rx.clear();
                    break;
                }
            }
        }
    }

    /// A request that is safe to repeat: tried again if there is no reply.
    fn call_idempotent(
        &mut self,
        cmd: Cmd,
        payload: &[u8],
        wait: Duration,
    ) -> std::result::Result<Vec<u8>, CallError> {
        let mut last = CallError::NoReply;
        for _ in 0..self.t.tries.max(1) {
            match self.call_once(cmd, payload, wait) {
                Err(CallError::NoReply) => last = CallError::NoReply,
                other => return other,
            }
        }
        Err(last)
    }

    /// INFO. The caller must check it with [`check_info`] before it trusts anything in it.
    ///
    /// # Errors
    ///
    /// No reply, a status, or a payload that does not decode.
    pub fn info(&mut self) -> Result<Info> {
        let p = self.call_idempotent(Cmd::Info, &[], self.t.reply)?;
        Info::decode(&p).map_err(|e| Error::from(format!("INFO reply: {e}")))
    }

    /// READ of `len` bytes (at most 4096).
    ///
    /// # Errors
    ///
    /// No reply, a status, or a reply of another length.
    pub fn read(&mut self, region: Region, offset: u32, len: u16) -> Result<Vec<u8>> {
        let args = ReadArgs {
            region,
            offset,
            len,
        };
        let p = self.call_idempotent(Cmd::Read, &args.encode(), self.t.reply)?;
        if p.len() != usize::from(len) {
            return Err(Error::from(format!(
                "READ {region} at {offset:#x}: {} bytes came back, {len} were asked for",
                p.len()
            )));
        }
        Ok(p)
    }

    /// Reads `len` bytes of a region in READ frames, calling `progress(done)` after each.
    ///
    /// # Errors
    ///
    /// As [`Client::read`].
    pub fn read_region(
        &mut self,
        region: Region,
        len: u32,
        mut progress: impl FnMut(u32),
    ) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(len as usize);
        let mut at = 0u32;
        while at < len {
            let n = (len - at).min(MAX_DATA as u32) as u16;
            out.extend_from_slice(&self.read(region, at, n)?);
            at += u32::from(n);
            progress(at);
        }
        Ok(out)
    }

    /// SHA-256 of `len` bytes at `offset`, as hex.
    ///
    /// # Errors
    ///
    /// No reply, a status, or a digest of another length.
    pub fn sha(&mut self, region: Region, offset: u32, len: u32) -> Result<String> {
        let args = ShaArgs {
            region,
            offset,
            len,
        };
        // The device hashes before it answers: the external flash takes seconds.
        let wait = if region == Region::Ext && len as usize > SECTOR_LEN * 16 {
            self.t.ext_sha
        } else {
            self.t.reply
        };
        let p = self.call_idempotent(Cmd::Sha256, &args.encode(), wait)?;
        if p.len() != 32 {
            return Err(Error::from(format!(
                "SHA256 reply of {} bytes, want 32",
                p.len()
            )));
        }
        Ok(hex(&p))
    }

    /// Writes one sector and makes sure it holds `data`.
    ///
    /// With no reply the sector is in an unknown state (erased, half programmed or done), so it
    /// is written again, never assumed untouched; and after any trouble the sector's SHA-256
    /// must match before this returns.
    ///
    /// # Errors
    ///
    /// The sector would not take the data in the allowed tries, or the digest differs.
    pub fn write_sector(&mut self, region: Region, offset: u32, data: &[u8]) -> Result<()> {
        if data.len() != SECTOR_LEN {
            return Err(Error::from("a sector is 4096 bytes"));
        }
        let mut payload = Vec::with_capacity(WriteArgs::LEN + SECTOR_LEN);
        payload.extend_from_slice(&WriteArgs { region, offset }.encode());
        payload.extend_from_slice(data);
        let mut trouble = None;
        let mut done = false;
        for _ in 0..self.t.tries.max(1) {
            match self.call_once(Cmd::WriteSector, &payload, self.t.write) {
                Ok(_) => {
                    done = true;
                    break;
                }
                Err(
                    e @ (CallError::NoReply | CallError::Status(Status::Verify | Status::Flash)),
                ) => {
                    trouble = Some(e);
                }
                Err(e) => {
                    payload.fill(0);
                    return Err(Error::from(format!(
                        "write of {region} sector {offset:#x}: {e}"
                    )));
                }
            }
        }
        payload.fill(0);
        let want = sha256_hex(data);
        if done && trouble.is_none() {
            return Ok(());
        }
        // Something went wrong on the way (or the tries ran out): the digest decides.
        let note = trouble.map_or_else(String::new, |e| format!(" ({e})"));
        match self.sha(region, offset, SECTOR_LEN as u32) {
            Ok(g) if g == want => Ok(()),
            Ok(_) => Err(Error::from(format!(
                "{region} sector {offset:#x} does not hold the data after writing{note}"
            ))),
            Err(e) => Err(Error::from(format!(
                "{region} sector {offset:#x}: could not confirm the write ({e}){note}"
            ))),
        }
    }

    /// TO_BOOTLOADER. The device resets after its reply, so a missing reply is not an error.
    ///
    /// # Errors
    ///
    /// The device refused, or the link failed.
    pub fn request_bootloader(&mut self) -> Result<()> {
        match self.call_once(Cmd::ToBootloader, &[], self.t.reply) {
            Ok(_) | Err(CallError::NoReply) => Ok(()),
            Err(CallError::Link(_)) => Ok(()), // the port went away with the reset
            Err(e) => Err(e.into()),
        }
    }
}

/// Removes control characters (and anything not printable ASCII) from a name the device sent, so
/// it cannot reach the terminal.
pub fn clean_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// What INFO told, after it was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// The board name, cleaned.
    pub board: String,
    /// Whether WRITE_SECTOR is refused (a short watchdog).
    pub write_disabled: bool,
    /// The running watchdog's timeout, 0 if none.
    pub wdt_ms: u32,
    /// Whether `/ext` is offered.
    pub has_ext: bool,
}

/// Checks an INFO reply against the host's layout of `serial`'s board. Nothing in INFO sizes
/// anything: the regions on offer must equal the layout exactly.
///
/// # Errors
///
/// A protocol version other than ours, a device id other than the serial, a region whose base or
/// length differs from the layout, a region the layout does not have, or a missing `/ext` on a
/// board that has one.
pub fn check_info(info: &Info, layout: &Layout, serial: &str) -> Result<Checked> {
    if info.protocol != PROTOCOL_VERSION {
        return Err(Error::from(format!(
            "the device speaks maint protocol {}, this tool speaks {PROTOCOL_VERSION}",
            info.protocol
        )));
    }
    let id = hex(&info.device_id).to_ascii_uppercase();
    if !id.eq_ignore_ascii_case(serial) {
        return Err(Error::from(format!(
            "the maint image reports device id {id}, not {serial}; refusing"
        )));
    }
    let board = clean_name(info.board());
    let expect = [
        (Region::Bond, "bond.bin"),
        (Region::Lfs, "lfs.bin"),
        (Region::Ext, "ext.bin"),
    ];
    let mut has_ext = false;
    for (region, file) in expect {
        let want = layout.file(file);
        let got = info.region(region);
        match (want, got) {
            (Some(w), Some(g)) => {
                let (base, len) = (w.addr, w.size.unwrap_or(0));
                if (g.base, g.len) != (base, len) {
                    return Err(Error::from(format!(
                        "the device offers {region} at {:#x} (+{:#x}), {} expects {base:#x} (+{len:#x}); \
                         refusing",
                        g.base, g.len, layout.board
                    )));
                }
                has_ext |= region == Region::Ext;
            }
            (Some(_), None) if region == Region::Ext => {
                return Err(Error::from(format!(
                    "{} has an external flash but the device does not offer it (its JEDEC id did \
                     not match); refusing",
                    layout.board
                )));
            }
            (Some(_), None) => {
                return Err(Error::from(format!("the device does not offer {region}")));
            }
            (None, Some(_)) => {
                return Err(Error::from(format!(
                    "the device offers {region}, which {} does not have: wrong maint image? refusing",
                    layout.board
                )));
            }
            (None, None) => {}
        }
    }
    // Every file the layout reads from the board must map to a region above.
    debug_assert!(layout.regions().all(|f| f.space != Space::Qspi || has_ext));
    Ok(Checked {
        board,
        write_disabled: info.flags & FLAG_WRITE_DISABLED != 0,
        wdt_ms: info.wdt_ms,
        has_ext,
    })
}

/// The refusal for a device that will not write.
pub fn write_disabled_error(c: &Checked) -> Error {
    Error::from(format!(
        "maint refuses writes: a watchdog of {} ms is already running and is too short to cover a \
         flash erase. Power-cycle the board into the bootloader (unplug it, plug it in, double-tap \
         reset), then flash maint again; reads still work",
        c.wdt_ms
    ))
}

/// The region of a backup file.
pub fn region_of(file: &str) -> Option<Region> {
    match file {
        "bond.bin" => Some(Region::Bond),
        "lfs.bin" => Some(Region::Lfs),
        "ext.bin" => Some(Region::Ext),
        _ => None,
    }
}

/// A serial port opened for the protocol.
pub struct SerialLink {
    file: File,
}

impl SerialLink {
    /// Sets `path` raw at 115200 (a CDC port ignores the rate) and opens it non-blocking.
    ///
    /// # Errors
    ///
    /// `stty` fails or takes too long, or the port cannot be opened.
    pub fn open(path: &Path) -> Result<SerialLink> {
        run_bounded(
            Command::new("stty")
                .arg("-F")
                .arg(path)
                .args(["115200", "raw", "-echo", "-hupcl"]),
            5,
        )
        .map_err(|e| Error::from(format!("cannot set up {}: {e}", path.display())))?;
        // O_NONBLOCK | O_NOCTTY on Linux: reads and writes never block, and the port does not
        // become the controlling terminal.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0o4000 | 0o400)
            .open(path)
            .map_err(|e| Error::from(format!("cannot open {}: {e}", path.display())))?;
        Ok(SerialLink { file })
    }
}

impl Link for SerialLink {
    fn send(&mut self, data: &[u8]) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(5);
        let mut left = data;
        while !left.is_empty() {
            match self.file.write(left) {
                Ok(n) => left = &left[n..],
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted =>
                {
                    if Instant::now() >= end {
                        return Err(Error::from("the port did not take the data in 5 s"));
                    }
                    sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(Error::from(format!("write to the port: {e}"))),
            }
        }
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8], wait: Duration) -> Result<usize> {
        let end = Instant::now() + wait;
        loop {
            match self.file.read(buf) {
                Ok(n) => return Ok(n),
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted =>
                {
                    if Instant::now() >= end {
                        return Ok(0);
                    }
                    sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(Error::from(format!("read from the port: {e}"))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use em_maint::args::RegionInfo;

    use crate::backup::layout::layout;
    use crate::table::Board;

    const SERIAL: &str = "0123456789ABCDEF";
    const ID: [u8; 8] = [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF];

    fn good(board: Board) -> Info {
        let l = layout(board);
        let mut i = Info::new(0, ID, [0; 3], "test board")
            .with_region(RegionInfo {
                region: Region::Bond,
                base: 0xD_0000,
                len: 0x4000,
            })
            .with_region(RegionInfo {
                region: Region::Lfs,
                base: 0xD_4000,
                len: 0x2_0000,
            });
        if l.file("ext.bin").is_some() {
            i = i.with_region(RegionInfo {
                region: Region::Ext,
                base: 0,
                len: 0x20_0000,
            });
        }
        i
    }

    #[test]
    fn a_matching_info_passes() {
        for b in [Board::Xiao, Board::HeltecT1, Board::Rak3401, Board::Techo] {
            let c = check_info(&good(b), layout(b), SERIAL).unwrap();
            assert_eq!(c.has_ext, matches!(b, Board::Xiao | Board::Techo));
            assert!(!c.write_disabled);
        }
        // The serial compares without case.
        assert!(
            check_info(
                &good(Board::Rak3401),
                layout(Board::Rak3401),
                "0123456789abcdef"
            )
            .is_ok()
        );
    }

    #[test]
    fn info_that_differs_from_the_layout_is_refused() {
        let l = layout(Board::Xiao);
        let mut wrong_protocol = good(Board::Xiao);
        wrong_protocol.protocol = 2;
        let e = check_info(&wrong_protocol, l, SERIAL)
            .unwrap_err()
            .to_string();
        assert!(e.contains("protocol 2"), "{e}");
        let e = check_info(&good(Board::Xiao), l, "FEDCBA9876543210")
            .unwrap_err()
            .to_string();
        assert!(e.contains("device id"), "{e}");
        for (region, base, len) in [
            (Region::Bond, 0xD_0000, 0x8000),
            (Region::Bond, 0xD_4000, 0x4000),
            (Region::Lfs, 0xD_4000, 0x4_0000),
            (Region::Lfs, 0xE_0000, 0x2_0000),
            (Region::Ext, 0, 0x10_0000),
            (Region::Ext, 0x1000, 0x20_0000),
        ] {
            let i = good(Board::Xiao).with_region(RegionInfo { region, base, len });
            let e = check_info(&i, l, SERIAL).unwrap_err().to_string();
            assert!(e.contains("expects"), "{region} {base:#x} {len:#x}: {e}");
        }
        // A board without QSPI must not be offered one, and a board with one must offer it.
        let e = check_info(&good(Board::Xiao), layout(Board::Rak3401), SERIAL)
            .unwrap_err()
            .to_string();
        assert!(e.contains("wrong maint image"), "{e}");
        let e = check_info(&good(Board::Rak3401), l, SERIAL)
            .unwrap_err()
            .to_string();
        assert!(e.contains("does not offer it"), "{e}");
    }

    #[test]
    fn info_flags_and_names_are_reported_safely() {
        let mut i = Info::new(FLAG_WRITE_DISABLED, ID, [0; 3], "bo\u{1b}[2Jard\n");
        for (r, b, l) in [
            (Region::Bond, 0xD_0000, 0x4000),
            (Region::Lfs, 0xD_4000, 0x2_0000),
        ] {
            i = i.with_region(RegionInfo {
                region: r,
                base: b,
                len: l,
            });
        }
        let i = i.with_wdt_ms(100);
        let c = check_info(&i, layout(Board::Rak3401), SERIAL).unwrap();
        assert!(c.write_disabled);
        assert!(!c.board.chars().any(char::is_control), "{:?}", c.board);
        let e = write_disabled_error(&c).to_string();
        assert!(
            e.contains("100 ms") && e.contains("flash maint again"),
            "{e}"
        );
    }

    #[test]
    fn names_lose_control_characters() {
        assert_eq!(clean_name("rak\u{7}3401\r\n"), "rak?3401??");
        assert_eq!(clean_name("plain name-1"), "plain name-1");
        assert_eq!(clean_name("\u{1b}[31mred"), "?[31mred");
    }

    /// A link that answers from a script.
    struct Script {
        replies: std::collections::VecDeque<Vec<u8>>,
        sent: Vec<Vec<u8>>,
    }

    impl Link for Script {
        fn send(&mut self, data: &[u8]) -> Result<()> {
            self.sent.push(data.to_vec());
            Ok(())
        }
        fn recv(&mut self, buf: &mut [u8], _wait: Duration) -> Result<usize> {
            // Replies are only delivered after a request was sent.
            if self.sent.is_empty() {
                return Ok(0);
            }
            match self.replies.pop_front() {
                Some(r) if r.len() <= buf.len() => {
                    buf[..r.len()].copy_from_slice(&r);
                    Ok(r.len())
                }
                Some(r) => {
                    buf.copy_from_slice(&r[..buf.len()]);
                    self.replies.push_front(r[buf.len()..].to_vec());
                    Ok(buf.len())
                }
                None => Ok(0),
            }
        }
    }

    fn fast() -> Timeouts {
        Timeouts {
            reply: Duration::from_millis(30),
            write: Duration::from_millis(30),
            ext_sha: Duration::from_millis(30),
            tries: 2,
            gap: Duration::from_millis(5),
        }
    }

    fn reply(status: Status, seq: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; MAX_FRAME];
        let n = em_maint::frame::encode_response(&mut out, status, seq, payload).unwrap();
        out.truncate(n);
        out
    }

    #[test]
    fn a_reply_with_another_sequence_or_a_bad_crc_is_skipped() {
        let mut bad = reply(Status::Ok, 1, b"xx");
        bad[5] ^= 0xFF;
        let link = Script {
            replies: [
                reply(Status::Ok, 9, b"stale"),
                bad,
                reply(Status::Ok, 1, b"ok"),
            ]
            .into(),
            sent: Vec::new(),
        };
        let mut c = Client::new(link, fast());
        // The bad frame makes the receiver discard until the line is idle, which the script
        // reports as a quiet slice; the third reply is then lost, so this ends in NoReply.
        let r = c.call_once(Cmd::Info, &[], Duration::from_millis(30));
        assert_eq!(r, Err(CallError::NoReply));
    }

    #[test]
    fn statuses_and_short_replies_are_errors() {
        let link = Script {
            replies: [reply(Status::Range, 1, b"")].into(),
            sent: Vec::new(),
        };
        let mut c = Client::new(link, fast());
        let e = c.read(Region::Lfs, 0, 16).unwrap_err().to_string();
        assert!(e.contains("Range"), "{e}");
        let link = Script {
            replies: [reply(Status::Ok, 1, b"abc")].into(),
            sent: Vec::new(),
        };
        let mut c = Client::new(link, fast());
        let e = c.read(Region::Lfs, 0, 16).unwrap_err().to_string();
        assert!(e.contains("3 bytes came back"), "{e}");
        let link = Script {
            replies: [reply(Status::Ok, 1, b"abc")].into(),
            sent: Vec::new(),
        };
        let mut c = Client::new(link, fast());
        let e = c.sha(Region::Lfs, 0, 16).unwrap_err().to_string();
        assert!(e.contains("want 32"), "{e}");
    }

    #[test]
    fn a_device_that_never_answers_ends_in_no_reply_after_the_tries() {
        let link = Script {
            replies: Default::default(),
            sent: Vec::new(),
        };
        let mut c = Client::new(link, fast());
        let t = Instant::now();
        assert_eq!(
            c.call_idempotent(Cmd::Info, &[], Duration::from_millis(20)),
            Err(CallError::NoReply)
        );
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(c.into_link().sent.len(), 2);
    }

    /// A device that never stops sending.
    struct Flood;

    impl Link for Flood {
        fn send(&mut self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn recv(&mut self, buf: &mut [u8], _: Duration) -> Result<usize> {
            buf.fill(0xA5);
            Ok(buf.len())
        }
    }

    #[test]
    fn a_device_that_floods_the_line_cannot_hold_the_tool() {
        let mut c = Client::new(Flood, fast());
        let t = Instant::now();
        let e = c.call_once(Cmd::Info, &[], Duration::from_millis(20));
        assert!(matches!(e, Err(CallError::Link(m)) if m.contains("keeps sending")));
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn the_ext_digest_waits_longer() {
        assert!(Timeouts::DEVICE.ext_sha >= Duration::from_secs(10));
    }
}
