//! Logging: a RAM ring sink for the `log` facade, level policy and the frame log line.
//!
//! Lines read `[sss.mmm] LEVEL target: msg` and end in CR LF (the ring is drained to a serial
//! terminal). A line that does not fit the ring is dropped whole and counted (drop-newest), so
//! the ring always holds complete lines. The ring is shared with interrupt context through a
//! critical section; formatting happens before the lock is taken.
//!
//! Frames carry keys and private messages: [`frame_log`] states only the opcode and length, and
//! the optional hex dump ([`frame_hexdump`], feature `frame-hexdump`) redacts what carries a
//! secret ([`is_redacted`]). The BLE passkey never reaches a log.

use core::cell::{Cell, RefCell};
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::Mutex;
use embassy_time::Instant;
use embermesh::role::RoleKind;
use heapless::{Deque, String};
use log::{LevelFilter, Log, Metadata, Record};

use crate::Cs;

/// Capacity of the log ring in bytes (the repeater's; the companion uses less of it).
pub const LOG_RING_BYTES: usize = 4096;

/// Longest line, CR LF included. Longer messages are cut.
pub const LINE_MAX: usize = 192;

/// Lines `[sss.mmm] LEVEL target: msg`, drop-newest with a counter.
pub struct LogRing {
    buf: Mutex<Cs, RefCell<Deque<u8, LOG_RING_BYTES>>>,
    dropped: AtomicU32,
}

impl LogRing {
    /// An empty ring.
    pub const fn new() -> Self {
        Self {
            buf: Mutex::new(RefCell::new(Deque::new())),
            dropped: AtomicU32::new(0),
        }
    }

    /// Appends `line` whole, or counts it as dropped if it does not fit. Returns whether it
    /// was stored.
    pub fn push_line(&self, line: &[u8]) -> bool {
        let stored = self.buf.lock(|b| {
            let mut b = b.borrow_mut();
            if LOG_RING_BYTES - b.len() < line.len() {
                return false;
            }
            for &byte in line {
                // Room was checked above.
                let _ = b.push_back(byte);
            }
            true
        });
        if !stored {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        stored
    }

    /// Moves up to `out.len()` queued bytes into `out`; returns the count.
    pub fn drain(&self, out: &mut [u8]) -> usize {
        self.buf.lock(|b| {
            let mut b = b.borrow_mut();
            let mut n = 0;
            for slot in out.iter_mut() {
                match b.pop_front() {
                    Some(byte) => {
                        *slot = byte;
                        n += 1;
                    }
                    None => break,
                }
            }
            n
        })
    }

    /// Bytes waiting in the ring.
    pub fn len(&self) -> usize {
        self.buf.lock(|b| b.borrow().len())
    }

    /// Whether nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Lines lost because the ring was full.
    pub fn dropped(&self) -> u32 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Default for LogRing {
    fn default() -> Self {
        Self::new()
    }
}

/// The ring and the optional second sink the global logger writes to.
#[derive(Clone, Copy)]
struct Sinks {
    ring: &'static LogRing,
    tee: Option<fn(&[u8])>,
}

static SINKS: Mutex<Cs, Cell<Option<Sinks>>> = Mutex::new(Cell::new(None));

/// Whether a line of the Bluetooth stack may be logged: only warnings and errors. Its info and
/// debug lines name peers by their full address and identity (a connection, an encryption with
/// a bond, the device address), which a log must not carry where bonds gate firmware updates.
#[cfg(any(feature = "ble-ota", test))]
fn stack_line_kept(metadata: &Metadata<'_>) -> bool {
    !metadata.target().starts_with("trouble_host") || metadata.level() <= log::Level::Warn
}

struct RingLogger;

static LOGGER: RingLogger = RingLogger;

impl Log for RingLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        #[cfg(feature = "ble-ota")]
        if !stack_line_kept(metadata) {
            return false;
        }
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let Some(sinks) = SINKS.lock(Cell::get) else {
            return;
        };
        let ms = Instant::now().as_millis();
        let line = format_line(ms, record.level(), record.target(), record.args());
        sinks.ring.push_line(line.as_bytes());
        if let Some(tee) = sinks.tee {
            tee(line.as_bytes());
        }
    }

    fn flush(&self) {}
}

/// A writer that keeps what fits under `limit` bytes (whole characters) and drops the rest,
/// where `heapless::String` would refuse a piece that does not fit entirely.
struct Cut<'a> {
    out: &'a mut String<LINE_MAX>,
    limit: usize,
}

impl Write for Cut<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut take = s.len().min(self.limit.saturating_sub(self.out.len()));
        while !s.is_char_boundary(take) {
            take -= 1;
        }
        // `take` fits by construction.
        let _ = self.out.push_str(&s[..take]);
        Ok(())
    }
}

/// Formats one log line: `[sss.mmm] LEVEL target: msg\r\n`, cut to [`LINE_MAX`] bytes (the
/// line ending is always kept).
pub fn format_line(
    ms: u64,
    level: log::Level,
    target: &str,
    args: &fmt::Arguments<'_>,
) -> String<LINE_MAX> {
    let mut s: String<LINE_MAX> = String::new();
    // Stops (silently) at the limit; room for the line ending is kept.
    let _ = write!(
        Cut {
            out: &mut s,
            limit: LINE_MAX - 2,
        },
        "[{:03}.{:03}] {} {}: {}",
        ms / 1000,
        ms % 1000,
        level.as_str(),
        target,
        args
    );
    // Room is reserved above.
    let _ = s.push_str("\r\n");
    s
}

/// Installs `ring` as the `log` sink with `max` as the level ceiling.
///
/// Calling it again swaps the ring and level (the logger itself is installed once).
pub fn init_logger(ring: &'static LogRing, max: LevelFilter) {
    init_logger_tee(ring, max, None);
}

/// As [`init_logger`], and also hands every formatted line (CR LF included) to `tee`, for a
/// dev-only sink such as RTT (feature `rtt` of fw-nrf). `tee` runs in the logging
/// context, which may be an interrupt: it must not block.
pub fn init_logger_tee(ring: &'static LogRing, max: LevelFilter, tee: Option<fn(&[u8])>) {
    SINKS.lock(|s| s.set(Some(Sinks { ring, tee })));
    // Already installed on a repeat call; the sinks and level above are what change.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(max);
}

/// The log level ceiling: servers log INFO and companions WARN in release builds (the
/// companion's USB is a user's serial port); dev builds log DEBUG.
pub const fn level_policy(kind: RoleKind, release: bool) -> LevelFilter {
    match (release, kind) {
        (false, _) => LevelFilter::Debug,
        (
            true,
            RoleKind::Repeater | RoleKind::RoomServer | RoleKind::Sensor | RoleKind::Observer,
        ) => LevelFilter::Info,
        // The KISS modem's USB carries the raw stream; logs never go there.
        (true, RoleKind::KissModem) => LevelFilter::Warn,
        (true, RoleKind::Companion) => LevelFilter::Warn,
    }
}

/// [`level_policy`] for the current build profile.
pub const fn default_level(kind: RoleKind) -> LevelFilter {
    level_policy(kind, !cfg!(debug_assertions))
}

/// Logs a frame as `op=0x.. len=..` at DEBUG. Frames carry keys and private messages, so
/// nothing else about them is ever logged.
pub fn frame_log(op: u8, len: usize) {
    ::log::debug!("op=0x{op:02x} len={len}");
}

/// Which way a companion frame travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameDir {
    /// A command from the app (`CMD_*`).
    FromApp,
    /// A response or push to the app (`RESP_CODE_*` / `PUSH_CODE_*`).
    ToApp,
}

/// Whether a frame with first byte `op` may carry a secret or private text, so a hex dump must
/// not show it: private keys, signing data, logins, channel secrets, the PIN, flood-scope keys,
/// message text and CLI text. Opcodes are per direction (a response code and a command can
/// share a number).
pub fn is_redacted(dir: FrameDir, op: u8) -> bool {
    use meshcore::companion::*;
    match dir {
        FrameDir::FromApp => matches!(
            op,
            CMD_SEND_TXT_MSG
                | CMD_SEND_CHANNEL_TXT_MSG
                | CMD_EXPORT_PRIVATE_KEY
                | CMD_IMPORT_PRIVATE_KEY
                | CMD_SEND_RAW_DATA
                | CMD_SEND_LOGIN
                | CMD_GET_CHANNEL
                | CMD_SET_CHANNEL
                | CMD_SIGN_START
                | CMD_SIGN_DATA
                | CMD_SIGN_FINISH
                | CMD_SET_DEVICE_PIN
                | CMD_SET_CUSTOM_VAR
                | CMD_SEND_BINARY_REQ
                | CMD_SEND_ANON_REQ
                | CMD_SET_FLOOD_SCOPE_KEY
                | CMD_SEND_CONTROL_DATA
                | CMD_SEND_CHANNEL_DATA
                | CMD_SET_DEFAULT_FLOOD_SCOPE
                | CMD_SEND_RAW_PACKET
                | CMD_RUN_CLI_COMMAND
        ),
        FrameDir::ToApp => matches!(
            op,
            RESP_CODE_CONTACT_MSG_RECV
                | RESP_CODE_CHANNEL_MSG_RECV
                | RESP_CODE_PRIVATE_KEY
                | RESP_CODE_CONTACT_MSG_RECV_V3
                | RESP_CODE_CHANNEL_MSG_RECV_V3
                | RESP_CODE_CHANNEL_INFO
                | RESP_CODE_SIGNATURE
                | RESP_CODE_CUSTOM_VARS
                | RESP_CODE_CHANNEL_DATA_RECV
                | RESP_CODE_DEFAULT_FLOOD_SCOPE
                | RESP_CODE_CLI_REPLY
        ),
    }
}

/// Bytes of a hex dump per log line.
const DUMP_PER_LINE: usize = 32;

/// Dumps `frame` to the log at DEBUG as hex, 32 bytes a line, unless [`is_redacted`] (then only
/// the opcode, the length and `redacted`). Does nothing without feature `frame-hexdump`, which
/// shipped builds leave off.
pub fn frame_hexdump(dir: FrameDir, frame: &[u8]) {
    if !cfg!(feature = "frame-hexdump") {
        return;
    }
    let Some(&op) = frame.first() else {
        return;
    };
    let len = frame.len();
    if is_redacted(dir, op) {
        ::log::debug!("op=0x{op:02x} len={len} redacted");
        return;
    }
    for (i, part) in frame.chunks(DUMP_PER_LINE).enumerate() {
        let mut hex: String<{ DUMP_PER_LINE * 2 }> = String::new();
        for b in part {
            // Sized for DUMP_PER_LINE bytes.
            let _ = write!(hex, "{b:02x}");
        }
        ::log::debug!("op=0x{op:02x} len={len} +{:03}: {hex}", i * DUMP_PER_LINE);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    fn drain_all(r: &LogRing) -> Vec<u8> {
        let mut out = std::vec![0u8; LOG_RING_BYTES + 8];
        let n = r.drain(&mut out);
        out.truncate(n);
        out
    }

    #[test]
    fn the_stack_keeps_only_warnings_and_errors() {
        let m = |target, level| {
            log::MetadataBuilder::new()
                .target(target)
                .level(level)
                .build()
        };
        for l in [log::Level::Info, log::Level::Debug, log::Level::Trace] {
            assert!(!stack_line_kept(&m("trouble_host::host", l)), "{l}");
            assert!(
                !stack_line_kept(&m("trouble_host::security_manager", l)),
                "{l}"
            );
            assert!(stack_line_kept(&m("em_app::ble::host", l)), "{l}");
        }
        for l in [log::Level::Warn, log::Level::Error] {
            assert!(stack_line_kept(&m("trouble_host::host", l)), "{l}");
        }
    }

    #[test]
    fn line_format() {
        let l = format_line(
            12_345,
            log::Level::Warn,
            "em_app::x",
            &format_args!("hello {}", 7),
        );
        assert_eq!(l.as_str(), "[012.345] WARN em_app::x: hello 7\r\n");
        let l = format_line(0, log::Level::Error, "t", &format_args!("m"));
        assert_eq!(l.as_str(), "[000.000] ERROR t: m\r\n");
        // Seconds past three digits keep all digits.
        let l = format_line(1_234_567, log::Level::Info, "t", &format_args!("m"));
        assert!(l.starts_with("[1234.567] INFO t: m"));
    }

    #[test]
    fn long_and_multibyte_lines_are_cut_with_the_line_ending_kept() {
        let long = "x".repeat(500);
        let l = format_line(0, log::Level::Info, "t", &format_args!("{long}"));
        assert_eq!(l.len(), LINE_MAX);
        assert!(l.ends_with("x\r\n"));
        // A multibyte char straddling the cut is dropped whole.
        let wide = "é".repeat(200);
        let l = format_line(0, log::Level::Info, "t", &format_args!("{wide}"));
        assert!(l.len() <= LINE_MAX && l.ends_with("é\r\n"));
    }

    #[test]
    fn ring_keeps_order_and_drains_in_pieces() {
        let r = LogRing::new();
        assert!(r.is_empty());
        assert!(r.push_line(b"one\r\n"));
        assert!(r.push_line(b"two\r\n"));
        assert_eq!(r.len(), 10);
        let mut small = [0u8; 4];
        assert_eq!(r.drain(&mut small), 4);
        assert_eq!(&small, b"one\r");
        assert_eq!(drain_all(&r), b"\ntwo\r\n");
        assert!(r.is_empty());
        assert_eq!(r.drain(&mut small), 0);
        assert_eq!(r.drain(&mut []), 0);
    }

    #[test]
    fn full_ring_drops_the_newest_whole_line_and_counts() {
        let r = LogRing::new();
        let line = [b'a'; 100];
        let mut stored = 0;
        while r.push_line(&line) {
            stored += 1;
        }
        assert_eq!(stored, LOG_RING_BYTES / 100);
        assert_eq!(r.dropped(), 1);
        // A shorter line that still fits is stored.
        assert!(r.push_line(&[b'b'; LOG_RING_BYTES % 100]));
        assert!(!r.push_line(b"x"));
        assert_eq!(r.dropped(), 2);
        // The oldest data is intact and complete.
        let out = drain_all(&r);
        assert_eq!(out.len(), LOG_RING_BYTES);
        assert!(out[..100].iter().all(|&b| b == b'a'));
        // After draining there is room again.
        assert!(r.push_line(b"again"));
        assert_eq!(r.dropped(), 2);
    }

    #[test]
    fn empty_line_is_stored_and_a_ring_sized_line_fits_once() {
        let r = LogRing::new();
        assert!(r.push_line(b""));
        assert!(r.push_line(&[0u8; LOG_RING_BYTES]));
        assert!(!r.push_line(b"x"));
        assert_eq!(r.dropped(), 1);
    }

    #[test]
    fn level_policy_table() {
        assert_eq!(level_policy(RoleKind::Repeater, true), LevelFilter::Info);
        assert_eq!(level_policy(RoleKind::Companion, true), LevelFilter::Warn);
        assert_eq!(level_policy(RoleKind::Repeater, false), LevelFilter::Debug);
        assert_eq!(level_policy(RoleKind::Companion, false), LevelFilter::Debug);
        // Test builds are debug builds.
        assert_eq!(default_level(RoleKind::Companion), LevelFilter::Debug);
    }

    #[test]
    fn redaction_covers_key_bearing_opcodes() {
        use meshcore::companion::*;
        for op in [
            CMD_EXPORT_PRIVATE_KEY,
            CMD_IMPORT_PRIVATE_KEY,
            CMD_SIGN_DATA,
            CMD_SEND_LOGIN,
            CMD_SET_CHANNEL,
            CMD_SET_DEVICE_PIN,
            CMD_RUN_CLI_COMMAND,
            CMD_SEND_TXT_MSG,
        ] {
            assert!(is_redacted(FrameDir::FromApp, op), "cmd {op}");
        }
        for op in [
            RESP_CODE_PRIVATE_KEY,
            RESP_CODE_CHANNEL_INFO,
            RESP_CODE_CLI_REPLY,
            RESP_CODE_CONTACT_MSG_RECV_V3,
        ] {
            assert!(is_redacted(FrameDir::ToApp, op), "resp {op}");
        }
        // Not secret: app start, device time, a plain OK.
        assert!(!is_redacted(FrameDir::FromApp, CMD_APP_START));
        assert!(!is_redacted(FrameDir::FromApp, CMD_GET_DEVICE_TIME));
        assert!(!is_redacted(FrameDir::ToApp, RESP_CODE_OK));
        // Direction matters: response 14 is the private key, command 14 a latitude.
        assert!(is_redacted(FrameDir::ToApp, 14));
        assert!(!is_redacted(FrameDir::FromApp, 14));
    }

    #[test]
    fn logger_writes_lines_to_the_ring_and_honours_the_level() {
        static RING: LogRing = LogRing::new();
        static TEE_HITS: AtomicU32 = AtomicU32::new(0);
        fn tee(line: &[u8]) {
            assert!(line.ends_with(b"\r\n"));
            TEE_HITS.fetch_add(1, Ordering::Relaxed);
        }
        init_logger_tee(&RING, LevelFilter::Info, Some(tee));
        // The facade is process-global: other tests that log (usb_demux, usb) run in parallel
        // and may land lines in this ring. Assert only on markers unique to this test.
        const OP: u8 = 0xE7;
        log::info!("link-up-marker");
        log::debug!("hidden-marker");
        frame_log(OP, 5);
        let text = std::string::String::from_utf8(drain_all(&RING)).unwrap();
        assert!(text.contains(" INFO "), "{text}");
        assert!(text.contains("link-up-marker"));
        assert!(!text.contains("hidden-marker"));
        // frame_log is DEBUG: filtered at INFO.
        assert!(
            !text.contains("op=0xe7") && !text.contains("op=0xE7"),
            "{text}"
        );
        assert!(TEE_HITS.load(Ordering::Relaxed) >= 1);

        log::set_max_level(LevelFilter::Debug);
        frame_log(OP, 5);
        frame_hexdump(FrameDir::FromApp, &[OP, 0xA1, 0xB2]);
        let text = std::string::String::from_utf8(drain_all(&RING)).unwrap();
        assert!(text.contains("len=5"), "{text}");
        assert!(text.to_lowercase().contains("op=0xe7 len=5"), "{text}");
        // The hex dump is off in this build: no frame bytes anywhere.
        assert!(!text.to_lowercase().contains("e7a1b2"), "{text}");
        log::set_max_level(LevelFilter::Off);
        log::error!("off-marker");
        assert!(
            !std::string::String::from_utf8(drain_all(&RING))
                .unwrap()
                .contains("off-marker")
        );
    }
}
