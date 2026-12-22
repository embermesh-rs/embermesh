//! The ZephCore USB serial state machine, pure and host-tested.
//!
//! Companion mode: binary frames `'<' lenLo lenHi payload`; length 0 or above 176 is refused and
//! resynchronised; a frame or text line unfinished for more than 2000 ms is reset (checked on
//! byte arrival); printable bytes enter text mode only before a session or inside a text session.
//! Raw mode: as Console, but without the DTR discard window (a binary stream loses no byte).
//! Console mode: every byte goes to the console, and input within 50 ms after DTR rises is
//! discarded.
//!
//! A port without DTR ([`UsbDemux::without_dtr`]: a UART, the ESP32-S3's USB-Serial-JTAG) never
//! says that the host closed it, so there the traffic itself changes the session kind. A text
//! line that starts after [`FRAME_TIMEOUT_MS`] of silence replaces a binary session, and a
//! complete frame replaces a text session. A host tty that is just being opened can echo the
//! node's own waiting frames back, with text from the mesh in them. So in a binary session a line
//! that starts with the frame sync byte of the node, or that is complete within
//! [`CONSOLE_QUIET_MS`], is not a typed line, and `<` always starts a frame.
//!
//! The behaviour follows `ZephyrCompanionUSB.cpp` (`usb_rx_work_fn`, `on_dtr_change`), with one
//! difference: ZephCore echoes text bytes itself, while here the bytes of an accepted line are
//! forwarded raw to the console, whose `CliConsole` echoes and edits (the demux never echoes).
//! Only bytes ZephCore would have accepted into its line are forwarded (printable ASCII up to
//! 127 characters, backspace, the line end), so the demux's line and the console's line stay the
//! same line.

use embermesh::link::LinkEvent;
use meshcore::consts::MAX_FRAME_SIZE;

/// The text-CLI banner, once per session, as ZephCore's.
pub const BANNER: &[u8] = b"\r\n=== ZephCore Companion ===\r\n";
/// A frame or text line unfinished this long is dropped (ZephCore `USB_FRAME_TIMEOUT_MS`).
pub const FRAME_TIMEOUT_MS: u32 = 2000;
/// Longest text line in bytes, including ZephCore's terminator slot (`USB_TEXT_LINE_MAX`).
pub const TEXT_LINE_MAX: usize = 128;
/// Console mode: input is discarded this long after DTR rises, so a host tty's echo of the first bytes is not read as input.
pub const CONSOLE_QUIET_MS: u32 = 50;

/// The companion frame sync byte, host to device.
const SYNC: u8 = b'<';
/// The companion frame sync byte, device to host.
const SYNC_TO_HOST: u8 = b'>';

/// How the USB port is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbMode {
    /// Servers: all bytes go to the console.
    Console,
    /// Companion: binary frames plus an optional text session.
    Companion,
    /// A raw byte stream (KISS modem): every byte goes to the console untouched. No banner, no
    /// echo, no text detection, no DTR discard window, and no log output on the port.
    Raw,
}

/// What the demux reports.
pub trait DemuxSink {
    /// A complete companion frame (payload only).
    fn frame(&mut self, f: &[u8]);
    /// A byte for the console (forwarded raw; the role's `CliConsole` echoes and edits). Returns
    /// whether the byte was accepted; `false` means it was dropped (the queue is full).
    fn console(&mut self, b: u8) -> bool;
    /// Text to send to the host (the banner).
    fn text_out(&mut self, s: &[u8]);
    /// A session started or ended; `text` says whether it is a text session.
    fn session(&mut self, ev: LinkEvent, text: bool);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rx {
    /// Waiting for `<` or the first text byte.
    Idle,
    /// Got the sync byte, waiting for the length low byte.
    LenLo,
    /// Waiting for the length high byte.
    LenHi,
    /// Collecting the payload.
    Payload,
    /// Collecting a text line.
    Text,
}

/// The demux state.
#[derive(Debug)]
/// `NO_DTR`: the port has no DTR line, so the traffic itself ends a session of the other kind (see
/// the module docs). A constant, so that the images of other ports carry none of that code.
pub struct UsbDemux<const NO_DTR: bool = false> {
    mode: UsbMode,
    rx: Rx,
    /// Expected payload length.
    len: usize,
    /// Payload bytes collected.
    idx: usize,
    /// Millisecond stamp of the sync byte, or of the latest text byte.
    start_ms: u32,
    buf: [u8; MAX_FRAME_SIZE],
    /// Characters of the current text line the console accepted.
    text_len: usize,
    /// The console refused a byte of this line: the rest of it is ignored and, at its end, the
    /// accepted prefix is erased instead of being run, so the console's line buffer and ours
    /// cannot drift apart (a backspace for a byte it never got would erase a real one).
    line_dropped: bool,
    banner_sent: bool,
    /// The open session: `Some(is_text)`.
    session: Option<bool>,
    /// Console mode: when DTR rose, while input is still discarded.
    quiet_from: Option<u32>,
    /// Without DTR: when the last bytes came.
    last_rx_ms: u32,
    /// Without DTR: the next byte is the first after [`FRAME_TIMEOUT_MS`] of silence, so it can
    /// start a text line in a binary session.
    after_silence: bool,
    /// Without DTR: when the current text line started.
    line_ms: u32,
    /// Without DTR: the last two bytes taken as text, the latest second. A `<`, a length and then
    /// a NUL are a frame header that stray text in front of it hid.
    tail: [u8; 2],
}

impl UsbDemux {
    /// A demux in `mode`, no session, for a port that reports DTR.
    pub const fn new(mode: UsbMode) -> Self {
        Self::idle(mode)
    }
}

impl UsbDemux<true> {
    /// The same for a port without DTR, where [`on_dtr_drop`](Self::on_dtr_drop) never comes (see
    /// the module docs). It matters in Companion mode only; the other modes have no sessions.
    pub const fn without_dtr(mode: UsbMode) -> Self {
        Self::idle(mode)
    }
}

impl<const NO_DTR: bool> UsbDemux<NO_DTR> {
    const fn idle(mode: UsbMode) -> Self {
        Self {
            mode,
            rx: Rx::Idle,
            len: 0,
            idx: 0,
            start_ms: 0,
            buf: [0; MAX_FRAME_SIZE],
            text_len: 0,
            line_dropped: false,
            banner_sent: false,
            session: None,
            quiet_from: None,
            last_rx_ms: 0,
            after_silence: false,
            line_ms: 0,
            tail: [0; 2],
        }
    }

    /// The mode.
    pub const fn mode(&self) -> UsbMode {
        self.mode
    }

    /// Whether a session is open, and if so whether it is a text session.
    pub const fn session(&self) -> Option<bool> {
        self.session
    }

    /// DTR rose at `now_ms`. Console mode discards input for the next
    /// [`CONSOLE_QUIET_MS`] (a host tty echoes the boot log back before it can switch echo
    /// off); Companion mode never discards input.
    pub fn on_dtr_rise(&mut self, now_ms: u32) {
        // Raw mode never discards: a binary stream must not lose bytes.
        if self.mode == UsbMode::Console {
            self.quiet_from = Some(now_ms);
        }
    }

    /// Feeds received bytes at `now_ms`.
    pub fn push(&mut self, now_ms: u32, bytes: &[u8], sink: &mut dyn DemuxSink) {
        match self.mode {
            UsbMode::Console | UsbMode::Raw => self.push_console(now_ms, bytes, sink),
            UsbMode::Companion => self.push_companion(now_ms, bytes, sink),
        }
    }

    /// [`push`](Self::push) for a demux that is never in Companion mode: every byte goes to the
    /// console. A caller that knows this keeps the frame decoder out of its image.
    pub(super) fn push_console(&mut self, now_ms: u32, bytes: &[u8], sink: &mut dyn DemuxSink) {
        // Only Console mode has a quiet window (`on_dtr_rise`).
        if let Some(from) = self.quiet_from {
            if now_ms.wrapping_sub(from) < CONSOLE_QUIET_MS {
                return;
            }
            self.quiet_from = None;
        }
        for &b in bytes {
            sink.console(b);
        }
    }

    /// DTR dropped (or the host went away): ends the session, forgets partial input and lets the
    /// next text session show the banner again. The caller purges its queues and the TX ring.
    pub fn on_dtr_drop(&mut self, sink: &mut dyn DemuxSink) {
        self.quiet_from = None;
        if self.mode != UsbMode::Companion {
            return;
        }
        self.abandon_line(sink);
        self.rx = Rx::Idle;
        self.len = 0;
        self.idx = 0;
        self.banner_sent = false;
        if let Some(text) = self.session.take() {
            sink.session(LinkEvent::Disconnected, text);
        }
    }

    fn push_companion(&mut self, now_ms: u32, bytes: &[u8], sink: &mut dyn DemuxSink) {
        // Checked only when bytes arrive, never by a timer (ZephCore resets its decoder on an inter-byte timeout; this decoder has no clock).
        if self.rx != Rx::Idle
            && !bytes.is_empty()
            && now_ms.wrapping_sub(self.start_ms) > FRAME_TIMEOUT_MS
        {
            log::warn!("usb_rx: partial input timeout, resync");
            self.abandon_line(sink);
            self.rx = Rx::Idle;
            self.len = 0;
            self.idx = 0;
        }
        if NO_DTR && !bytes.is_empty() {
            self.after_silence = now_ms.wrapping_sub(self.last_rx_ms) > FRAME_TIMEOUT_MS;
            self.last_rx_ms = now_ms;
        }
        for &byte in bytes {
            self.step(now_ms, byte, sink);
            self.after_silence = false;
        }
    }

    /// Erases a half-typed line from the console's own line buffer, so a stale prefix does not
    /// join the next line.
    fn abandon_line(&mut self, sink: &mut dyn DemuxSink) {
        if self.rx == Rx::Text {
            for _ in 0..self.text_len {
                sink.console(0x08);
            }
        }
        self.text_len = 0;
        self.line_dropped = false;
    }

    fn step(&mut self, now_ms: u32, byte: u8, sink: &mut dyn DemuxSink) {
        if NO_DTR && matches!(self.rx, Rx::Idle | Rx::Text) {
            let [sync, len] = self.tail;
            self.tail = [len, byte];
            if byte == 0 && sync == SYNC && (1..=MAX_FRAME_SIZE).contains(&usize::from(len)) {
                // The byte is the high half of the length.
                self.abandon_line(sink);
                self.start_ms = now_ms;
                self.len = usize::from(len);
                self.rx = Rx::LenHi;
            } else if self.rx == Rx::Text
                && self.session == Some(false)
                && match byte {
                    // The client's next frame.
                    SYNC => true,
                    // Complete faster than anyone types: an echo.
                    b'\r' | b'\n' => now_ms.wrapping_sub(self.line_ms) < CONSOLE_QUIET_MS,
                    // A byte nobody types: every frame header has a NUL, so this is a client's
                    // broken frame, not a line.
                    _ => matches!(byte, 0 | 0x80..),
                }
            {
                // Not a typed line. Idle ignores the byte, or takes it as a frame's first.
                self.abandon_line(sink);
                self.rx = Rx::Idle;
            }
        }
        match self.rx {
            Rx::Idle => {
                if byte == SYNC {
                    self.rx = Rx::LenLo;
                    self.tail = [0; 2];
                    self.start_ms = now_ms;
                } else if is_printable(byte) {
                    // Text mode only before a session starts or inside a text session, never in
                    // a binary session: an official client's bytes must not become CLI input.
                    // Without DTR, silence before the line says that the client may be gone; the
                    // session changes only when the line is complete.
                    if self.session != Some(false)
                        || (NO_DTR && self.after_silence && byte != SYNC_TO_HOST)
                    {
                        self.start_ms = now_ms;
                        self.line_ms = now_ms;
                        self.rx = Rx::Text;
                        if !self.banner_sent {
                            self.banner_sent = true;
                            sink.text_out(BANNER);
                        }
                        self.text_len = 0;
                        self.line_dropped = false;
                        self.text_byte(byte, sink);
                    }
                }
                // Control bytes and noise are ignored.
            }
            Rx::Text => {
                // Any text byte is activity.
                self.start_ms = now_ms;
                match byte {
                    b'\r' | b'\n' => {
                        if self.line_dropped {
                            // Do not run a truncated line: take back what the console holds.
                            self.abandon_line(sink);
                        } else {
                            sink.console(byte);
                            if self.text_len > 0 {
                                self.begin_session(true, sink);
                            }
                            self.text_len = 0;
                        }
                        self.rx = Rx::Idle;
                    }
                    _ if self.line_dropped => {}
                    0x7F | 0x08 => {
                        if self.text_len > 0 {
                            if sink.console(byte) {
                                self.text_len -= 1;
                            } else {
                                self.line_dropped = true;
                            }
                        }
                    }
                    b if is_printable(b) && self.text_len < TEXT_LINE_MAX - 1 => {
                        self.text_byte(b, sink);
                    }
                    _ => {}
                }
            }
            Rx::LenLo => {
                self.len = usize::from(byte);
                self.rx = Rx::LenHi;
            }
            Rx::LenHi => {
                self.len |= usize::from(byte) << 8;
                self.idx = 0;
                if self.len == 0 || self.len > MAX_FRAME_SIZE {
                    log::warn!("usb_rx: invalid frame len {}, resync", self.len);
                    self.rx = Rx::Idle;
                    self.len = 0;
                } else {
                    self.rx = Rx::Payload;
                }
            }
            Rx::Payload => {
                self.buf[self.idx] = byte;
                self.idx += 1;
                if self.idx >= self.len {
                    let len = self.len;
                    self.begin_session(false, sink);
                    sink.frame(&self.buf[..len]);
                    self.rx = Rx::Idle;
                    self.len = 0;
                    self.idx = 0;
                }
            }
        }
    }

    /// Forwards a printable byte of the line; a refusal drops the rest of the line.
    fn text_byte(&mut self, b: u8, sink: &mut dyn DemuxSink) {
        if sink.console(b) {
            self.text_len += 1;
        } else {
            self.line_dropped = true;
        }
    }

    /// The first traffic opens the session: a frame (binary) or a non-empty line (text).
    fn begin_session(&mut self, text: bool, sink: &mut dyn DemuxSink) {
        if NO_DTR && let Some(old) = self.session.take_if(|old| *old != text) {
            // The next text session shows the banner again, as after a DTR drop.
            self.banner_sent = text;
            sink.session(LinkEvent::Disconnected, old);
        }
        if self.session.is_none() {
            self.session = Some(text);
            log::info!(
                "usb_rx: first traffic, session started ({})",
                if text { "text" } else { "binary" }
            );
            sink.session(LinkEvent::Connected, text);
        }
    }
}

const fn is_printable(b: u8) -> bool {
    matches!(b, 0x20..=0x7E)
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Ev {
        Frame(Vec<u8>),
        Console(u8),
        Text(Vec<u8>),
        Session(LinkEvent, bool),
    }

    #[derive(Default)]
    struct Rec(Vec<Ev>);

    impl DemuxSink for Rec {
        fn frame(&mut self, f: &[u8]) {
            self.0.push(Ev::Frame(f.to_vec()));
        }
        fn console(&mut self, b: u8) -> bool {
            self.0.push(Ev::Console(b));
            true
        }
        fn text_out(&mut self, s: &[u8]) {
            self.0.push(Ev::Text(s.to_vec()));
        }
        fn session(&mut self, ev: LinkEvent, text: bool) {
            self.0.push(Ev::Session(ev, text));
        }
    }

    impl Rec {
        fn take(&mut self) -> Vec<Ev> {
            core::mem::take(&mut self.0)
        }
        fn frames(&self) -> Vec<Vec<u8>> {
            self.0
                .iter()
                .filter_map(|e| match e {
                    Ev::Frame(f) => Some(f.clone()),
                    _ => None,
                })
                .collect()
        }
        fn console_bytes(&self) -> Vec<u8> {
            self.0
                .iter()
                .filter_map(|e| match e {
                    Ev::Console(b) => Some(*b),
                    _ => None,
                })
                .collect()
        }
        fn sessions(&self) -> Vec<(LinkEvent, bool)> {
            self.0
                .iter()
                .filter_map(|e| match e {
                    Ev::Session(ev, t) => Some((*ev, *t)),
                    _ => None,
                })
                .collect()
        }
        fn banners(&self) -> usize {
            self.0.iter().filter(|e| matches!(e, Ev::Text(_))).count()
        }
    }

    fn frame_bytes(payload: &[u8]) -> Vec<u8> {
        let mut v = std::vec![b'<', payload.len() as u8, (payload.len() >> 8) as u8];
        v.extend_from_slice(payload);
        v
    }

    fn companion() -> (UsbDemux, Rec) {
        (UsbDemux::new(UsbMode::Companion), Rec::default())
    }

    #[test]
    fn one_frame_opens_a_binary_session() {
        let (mut d, mut r) = companion();
        d.push(0, &frame_bytes(&[0x16, 3]), &mut r);
        assert_eq!(
            r.take(),
            [
                Ev::Session(LinkEvent::Connected, false),
                Ev::Frame(std::vec![0x16, 3])
            ]
        );
        assert_eq!(d.session(), Some(false));
        // A second frame raises no second event.
        d.push(1, &frame_bytes(&[1]), &mut r);
        assert_eq!(r.take(), [Ev::Frame(std::vec![1])]);
    }

    #[test]
    fn frame_split_across_pushes_and_back_to_back() {
        let (mut d, mut r) = companion();
        let mut bytes = frame_bytes(&[1, 2, 3]);
        bytes.extend(frame_bytes(&[9]));
        for chunk in bytes.chunks(1) {
            d.push(0, chunk, &mut r);
        }
        assert_eq!(r.frames(), [std::vec![1, 2, 3], std::vec![9]]);
        let (mut d, mut r) = companion();
        d.push(0, &bytes, &mut r);
        assert_eq!(r.frames(), [std::vec![1, 2, 3], std::vec![9]]);
    }

    #[test]
    fn frame_of_exactly_176_is_accepted_and_177_is_refused() {
        let (mut d, mut r) = companion();
        let max = std::vec![0xAB; MAX_FRAME_SIZE];
        d.push(0, &frame_bytes(&max), &mut r);
        assert_eq!(r.frames(), [max]);

        let (mut d, mut r) = companion();
        let over = std::vec![0xAB; MAX_FRAME_SIZE + 1];
        d.push(0, &frame_bytes(&over), &mut r);
        // Refused at the length byte; the payload bytes (0xAB, not printable) are then noise.
        assert!(r.take().is_empty());
        assert_eq!(d.session(), None);
        // Resynchronised: the next frame works.
        d.push(0, &frame_bytes(&[7]), &mut r);
        assert_eq!(r.frames(), [std::vec![7]]);
    }

    #[test]
    fn length_zero_is_refused_and_resyncs() {
        let (mut d, mut r) = companion();
        // '<' 0 0 then a frame: the zero-length header is dropped, the frame still parses.
        let mut bytes = std::vec![b'<', 0, 0];
        bytes.extend(frame_bytes(&[5, 6]));
        d.push(0, &bytes, &mut r);
        assert_eq!(r.frames(), [std::vec![5, 6]]);
    }

    #[test]
    fn huge_length_high_byte_is_refused() {
        let (mut d, mut r) = companion();
        d.push(0, &[b'<', 0x00, 0xFF], &mut r);
        d.push(0, &frame_bytes(&[2]), &mut r);
        assert_eq!(r.frames(), [std::vec![2]]);
    }

    #[test]
    fn refused_length_payload_printable_bytes_start_text_mode_before_a_session() {
        let (mut d, mut r) = companion();
        // The refused frame's payload is printable: ZephCore parses it as the start of a line.
        d.push(0, &[b'<', 200, 0, b'a', b'b'], &mut r);
        assert_eq!(r.console_bytes(), b"ab");
        assert_eq!(r.banners(), 1);
    }

    #[test]
    fn partial_frame_resets_after_2000_ms_on_byte_arrival() {
        let (mut d, mut r) = companion();
        d.push(100, &[b'<', 5, 0, 1, 2], &mut r);
        // Exactly 2000 ms later is still within the window.
        d.push(2100, &[3, 4, 5], &mut r);
        assert_eq!(r.frames(), [std::vec![1, 2, 3, 4, 5]]);

        let (mut d, mut r) = companion();
        d.push(100, &[b'<', 5, 0, 1, 2], &mut r);
        // 2001 ms: reset first, then the late bytes are noise in Idle.
        d.push(2101, &[3, 4, 5], &mut r);
        assert!(r.take().is_empty());
        d.push(2102, &frame_bytes(&[8]), &mut r);
        assert_eq!(r.frames(), [std::vec![8]]);
    }

    #[test]
    fn timeout_is_not_checked_without_bytes_and_survives_clock_wrap() {
        let (mut d, mut r) = companion();
        d.push(u32::MAX - 10, &[b'<', 2, 0, 1], &mut r);
        // 20 ms later across the wrap: no reset.
        d.push(10, &[2], &mut r);
        assert_eq!(r.frames(), [std::vec![1, 2]]);
        // An empty push never resets.
        let (mut d, mut r) = companion();
        d.push(0, &[b'<', 2, 0, 1], &mut r);
        d.push(1_000_000, &[], &mut r);
        d.push(1_000_001, &[2], &mut r);
        assert!(r.frames().is_empty());
    }

    #[test]
    fn payload_bytes_do_not_refresh_the_frame_timer() {
        // ZephCore stamps the sync byte only: a slow drip longer than 2 s in total is reset.
        let (mut d, mut r) = companion();
        d.push(0, &[b'<', 4, 0, 1], &mut r);
        d.push(1500, &[2], &mut r);
        d.push(2500, &[3, 4], &mut r);
        assert!(r.frames().is_empty());
    }

    #[test]
    fn text_line_forwards_raw_banners_once_and_opens_a_text_session() {
        let (mut d, mut r) = companion();
        d.push(0, b"ver\r", &mut r);
        assert_eq!(
            r.take(),
            [
                Ev::Text(BANNER.to_vec()),
                Ev::Console(b'v'),
                Ev::Console(b'e'),
                Ev::Console(b'r'),
                Ev::Console(b'\r'),
                Ev::Session(LinkEvent::Connected, true),
            ]
        );
        assert_eq!(d.session(), Some(true));
        // The LF of a CRLF is a control byte in Idle and ignored.
        d.push(1, b"\n", &mut r);
        assert!(r.take().is_empty());
        // A second line: no second banner, no second event.
        d.push(2, b"clock\n", &mut r);
        assert_eq!(r.banners(), 0);
        assert!(r.sessions().is_empty());
        assert_eq!(r.console_bytes(), b"clock\n");
    }

    #[test]
    fn empty_line_does_not_open_a_session() {
        let (mut d, mut r) = companion();
        // Control bytes in Idle are ignored entirely.
        d.push(0, b"\r\n\r\n", &mut r);
        assert!(r.take().is_empty());
        // 'a', backspace, Enter: the line is empty, no session.
        d.push(0, b"a\x7f\r", &mut r);
        assert!(r.sessions().is_empty());
        assert_eq!(d.session(), None);
        assert_eq!(r.console_bytes(), b"a\x7f\r");
    }

    /// A sink whose console queue accepts only `room` bytes.
    struct Full {
        room: usize,
        got: Vec<u8>,
        sessions: usize,
    }

    impl DemuxSink for Full {
        fn frame(&mut self, _: &[u8]) {}
        fn console(&mut self, b: u8) -> bool {
            if self.room == 0 {
                return false;
            }
            self.room -= 1;
            self.got.push(b);
            true
        }
        fn text_out(&mut self, _: &[u8]) {}
        fn session(&mut self, _: LinkEvent, _: bool) {
            self.sessions += 1;
        }
    }

    #[test]
    fn a_dropped_text_byte_ends_the_line_without_running_it_or_drifting_backspaces() {
        let mut d = UsbDemux::new(UsbMode::Companion);
        let mut s = Full {
            room: 3,
            got: Vec::new(),
            sessions: 0,
        };
        // "abcde": 'd' is refused, so 'e' and the backspaces are ignored; Enter erases "abc".
        d.push(0, b"abcde\x7f\x7f\r", &mut s);
        assert_eq!(s.got, b"abc");
        assert_eq!(s.sessions, 0, "a truncated line must not open a session");
        // Room again: the next line is clean and its backspace erases its own byte.
        s.room = 10;
        d.push(0, b"x\x08y\r", &mut s);
        assert_eq!(&s.got[3..], b"x\x08y\r");
        assert_eq!(s.sessions, 1);
    }

    #[test]
    fn backspace_on_empty_line_is_not_forwarded() {
        let (mut d, mut r) = companion();
        d.push(0, b"a\x08\x7f\x08b\r", &mut r);
        // 'a', one erase, two ignored erases, 'b', Enter.
        assert_eq!(r.console_bytes(), b"a\x08b\r");
        assert_eq!(r.sessions(), [(LinkEvent::Connected, true)]);
    }

    #[test]
    fn line_is_capped_at_127_characters() {
        let (mut d, mut r) = companion();
        let mut line = std::vec![b'x'; 200];
        line.push(b'\r');
        d.push(0, &line, &mut r);
        let fwd = r.console_bytes();
        assert_eq!(fwd.len(), 127 + 1);
        assert_eq!(fwd.last(), Some(&b'\r'));
    }

    #[test]
    fn printable_range_edges() {
        for (b, enters) in [
            (0x1F, false),
            (0x20, true),
            (0x7E, true),
            (0x7F, false),
            (0x80, false),
            (0xFF, false),
        ] {
            let (mut d, mut r) = companion();
            d.push(0, &[b], &mut r);
            assert_eq!(r.banners() == 1, enters, "byte {b:#x}");
            assert_eq!(r.console_bytes().len(), usize::from(enters), "byte {b:#x}");
        }
    }

    #[test]
    fn text_does_not_start_inside_a_binary_session() {
        let (mut d, mut r) = companion();
        d.push(0, &frame_bytes(&[1]), &mut r);
        r.take();
        d.push(1, b"hello\r", &mut r);
        assert!(r.take().is_empty());
        assert_eq!(d.session(), Some(false));
    }

    /// A demux without DTR in a binary session whose last frame came at 0 ms.
    fn no_dtr_binary() -> (UsbDemux<true>, Rec) {
        let mut d = UsbDemux::without_dtr(UsbMode::Companion);
        let mut r = Rec::default();
        d.push(0, &frame_bytes(&[1]), &mut r);
        assert_eq!(d.session(), Some(false));
        r.take();
        (d, r)
    }

    #[test]
    fn without_dtr_a_line_after_silence_replaces_a_binary_session() {
        let (mut d, mut r) = no_dtr_binary();
        // Typed one key at a time; the session changes only at Enter.
        d.push(2001, b"v", &mut r);
        d.push(2500, b"er", &mut r);
        assert_eq!(d.session(), Some(false));
        assert_eq!(r.banners(), 1);
        assert!(r.sessions().is_empty());
        r.take();
        d.push(3000, b"\r", &mut r);
        assert_eq!(
            r.take(),
            [
                Ev::Console(b'\r'),
                Ev::Session(LinkEvent::Disconnected, false),
                Ev::Session(LinkEvent::Connected, true),
            ]
        );
        // From now on a text session like any other: no silence needed.
        d.push(3001, b"clock\r", &mut r);
        assert_eq!(r.console_bytes(), b"clock\r");
        assert!(r.sessions().is_empty() && r.banners() == 0);
    }

    #[test]
    fn without_dtr_text_soon_after_a_frame_is_ignored_to_its_end() {
        let (mut d, mut r) = no_dtr_binary();
        // Each byte restarts the wait, so the tail of a line never runs as a command.
        for (i, b) in b"get wifi.ssid; reboot\r".iter().enumerate() {
            d.push(2000 + 500 * i as u32, &[*b], &mut r);
        }
        assert!(r.take().is_empty());
        assert_eq!(d.session(), Some(false));
    }

    #[test]
    fn without_dtr_only_the_first_byte_after_silence_starts_a_line() {
        // A frame that lost its sync byte: the length, NUL, then a payload with a whole line.
        let mut broken = frame_bytes(b"x\rreboot\r");
        broken.remove(0);
        for len in [broken[0], b'A'] {
            let (mut d, mut r) = no_dtr_binary();
            broken[0] = len;
            d.push(5000, &broken, &mut r);
            assert!(!r.console_bytes().contains(&b'\r'), "nothing ran");
            assert!(r.sessions().is_empty());
            assert_eq!(d.session(), Some(false));
            // What the console got of it was taken back.
            let c = r.console_bytes();
            let erased = c.iter().filter(|b| **b == 0x08).count();
            assert_eq!(erased * 2, c.len());
            // The next frame is fine.
            r.take();
            d.push(5001, &frame_bytes(&[9]), &mut r);
            assert_eq!(r.take(), [Ev::Frame(std::vec![9])]);
        }
    }

    #[test]
    fn without_dtr_a_frame_after_silence_keeps_the_binary_session() {
        let (mut d, mut r) = no_dtr_binary();
        d.push(100_000, &frame_bytes(b"\rreboot\r"), &mut r);
        assert_eq!(r.take(), [Ev::Frame(b"\rreboot\r".to_vec())]);
        // An empty line changes nothing either.
        d.push(200_000, b"\r\n", &mut r);
        d.push(300_000, b"a\x7f", &mut r);
        d.push(300_100, b"\r", &mut r);
        assert!(r.sessions().is_empty());
        assert_eq!(d.session(), Some(false));
    }

    #[test]
    fn without_dtr_a_frame_replaces_a_text_session() {
        let mut d = UsbDemux::without_dtr(UsbMode::Companion);
        let mut r = Rec::default();
        d.push(0, b"ver\r", &mut r);
        r.take();
        d.push(1, &frame_bytes(&[4]), &mut r);
        assert_eq!(
            r.take(),
            [
                Ev::Session(LinkEvent::Disconnected, true),
                Ev::Session(LinkEvent::Connected, false),
                Ev::Frame(std::vec![4]),
            ]
        );
        // And back, with the banner again.
        d.push(5000, b"ver", &mut r);
        d.push(5100, b"\r", &mut r);
        assert_eq!(r.banners(), 1);
        assert_eq!(d.session(), Some(true));
    }

    #[test]
    fn without_dtr_an_echo_never_runs_and_never_hides_a_frame() {
        // The first frame of a common client library is 13 bytes long: its length is a CR.
        let app_start = b"\x01\x03      mccli";
        assert_eq!(app_start.len(), 13);
        // What a tty echoes of the node's waiting frames, with a line of mesh text in it.
        let echoes: [&[u8]; 5] = [
            b">^",
            b">^@^@x\r\nreboot\r\n",
            b"x\r\nreboot\r\n",
            b"reboot\r\n",
            b"M-^H",
        ];
        for echo in echoes {
            // In one read, and byte by byte.
            for chunk in [1, 64] {
                let (mut d, mut r) = no_dtr_binary();
                let mut bytes = echo.to_vec();
                bytes.extend(frame_bytes(app_start));
                bytes.extend(frame_bytes(&[4]));
                for c in bytes.chunks(chunk) {
                    d.push(5000, c, &mut r);
                }
                assert_eq!(r.frames(), [app_start.to_vec(), std::vec![4]], "{echo:?}");
                assert!(r.sessions().is_empty(), "{echo:?}");
                let c = r.console_bytes();
                assert!(!c.iter().any(|b| matches!(b, b'\r' | b'\n')), "nothing ran");
                let erased = c.iter().filter(|b| **b == 0x08).count();
                assert_eq!(erased * 2, c.len(), "{echo:?}");
            }
        }
    }

    #[test]
    fn without_dtr_a_line_that_starts_with_the_nodes_sync_byte_is_not_typed() {
        let (mut d, mut r) = no_dtr_binary();
        // A terminal that keeps echoing the node's frames, slowly.
        d.push(5000, b">^H^@", &mut r);
        d.push(6000, b"x\nreboot\n", &mut r);
        assert!(r.take().is_empty());
        assert_eq!(d.session(), Some(false));
    }

    #[test]
    fn without_dtr_a_frame_after_stray_text_is_found_in_a_text_session() {
        let app_start = b"\x01\x03      mccli";
        for frame in [&app_start[..], &[4], &[0x42; 60]] {
            for typed in [&b""[..], b"ver\r"] {
                let mut d = UsbDemux::without_dtr(UsbMode::Companion);
                let mut r = Rec::default();
                d.push(0, typed, &mut r);
                r.take();
                let mut bytes = b"ab".to_vec();
                bytes.extend(frame_bytes(frame));
                d.push(9000, &bytes, &mut r);
                assert_eq!(r.frames(), [frame.to_vec()]);
                assert_eq!(d.session(), Some(false));
            }
        }
        // Typing `<` in a text session is text.
        let mut d = UsbDemux::without_dtr(UsbMode::Companion);
        let mut r = Rec::default();
        d.push(0, b"set name <3\r", &mut r);
        assert_eq!(r.console_bytes(), b"set name <3\r");
        assert!(r.frames().is_empty());
    }

    #[test]
    fn with_dtr_silence_does_not_end_a_binary_session() {
        let (mut d, mut r) = companion();
        d.push(0, &frame_bytes(&[1]), &mut r);
        r.take();
        d.push(100_000, b"hello\r", &mut r);
        assert!(r.take().is_empty());
        assert_eq!(d.session(), Some(false));
    }

    #[test]
    fn frames_in_a_text_session_are_delivered_but_keep_it_text() {
        let (mut d, mut r) = companion();
        d.push(0, b"x\r", &mut r);
        r.take();
        d.push(1, &frame_bytes(&[4]), &mut r);
        assert_eq!(r.take(), [Ev::Frame(std::vec![4])]);
        assert_eq!(d.session(), Some(true));
    }

    #[test]
    fn text_in_a_frame_state_is_part_of_the_payload() {
        let (mut d, mut r) = companion();
        d.push(0, &frame_bytes(b"hi there"), &mut r);
        assert_eq!(r.frames(), [b"hi there".to_vec()]);
        assert_eq!(r.banners(), 0);
        assert!(r.console_bytes().is_empty());
    }

    #[test]
    fn partial_text_line_resets_after_2000_ms_and_erases_the_console_line() {
        let (mut d, mut r) = companion();
        d.push(0, b"ab", &mut r);
        r.take();
        // Text bytes refresh the timer: 1500 ms later is fine.
        d.push(1500, b"c", &mut r);
        d.push(3000, b"d", &mut r);
        r.take();
        // 2001 ms of silence: reset; the console is told to erase the three typed characters.
        d.push(5001, b"z", &mut r);
        assert_eq!(
            r.take(),
            [
                Ev::Console(0x08),
                Ev::Console(0x08),
                Ev::Console(0x08),
                Ev::Console(0x08),
                Ev::Console(b'z'),
            ]
        );
    }

    #[test]
    fn banner_is_sent_once_even_across_a_timeout_and_again_after_dtr_drop() {
        let (mut d, mut r) = companion();
        d.push(0, b"a", &mut r);
        d.push(10_000, b"b", &mut r); // timeout, new line
        assert_eq!(r.banners(), 1);
        d.on_dtr_drop(&mut r);
        d.push(20_000, b"c", &mut r);
        assert_eq!(r.banners(), 2);
    }

    #[test]
    fn dtr_drop_ends_a_binary_session_and_resets_the_parser() {
        let (mut d, mut r) = companion();
        d.push(0, &frame_bytes(&[1]), &mut r);
        r.take();
        d.push(1, &[b'<', 9, 0, 1], &mut r); // half a frame
        d.on_dtr_drop(&mut r);
        assert_eq!(r.take(), [Ev::Session(LinkEvent::Disconnected, false)]);
        assert_eq!(d.session(), None);
        // The half frame is gone: the next bytes are not its payload.
        d.push(2, &frame_bytes(&[3]), &mut r);
        assert_eq!(
            r.take(),
            [
                Ev::Session(LinkEvent::Connected, false),
                Ev::Frame(std::vec![3])
            ]
        );
    }

    #[test]
    fn dtr_drop_ends_a_text_session_with_the_text_flag() {
        let (mut d, mut r) = companion();
        d.push(0, b"x\r", &mut r);
        r.take();
        d.on_dtr_drop(&mut r);
        assert_eq!(r.take(), [Ev::Session(LinkEvent::Disconnected, true)]);
        // Text may start again (the session flag is cleared).
        d.push(1, &frame_bytes(&[1]), &mut r);
        assert_eq!(d.session(), Some(false));
    }

    #[test]
    fn dtr_drop_without_a_session_raises_no_event_and_is_repeatable() {
        let (mut d, mut r) = companion();
        d.on_dtr_drop(&mut r);
        d.on_dtr_drop(&mut r);
        assert!(r.take().is_empty());
    }

    #[test]
    fn dtr_drop_mid_line_erases_the_console_line() {
        let (mut d, mut r) = companion();
        d.push(0, b"abc", &mut r);
        r.take();
        d.on_dtr_drop(&mut r);
        assert_eq!(r.console_bytes(), [0x08; 3]);
    }

    #[test]
    fn companion_mode_never_discards_input_after_dtr_rise() {
        let (mut d, mut r) = companion();
        d.on_dtr_rise(0);
        d.push(1, &frame_bytes(&[1]), &mut r);
        assert_eq!(r.frames().len(), 1);
    }

    #[test]
    fn console_mode_forwards_every_byte_including_control_and_binary() {
        let mut d = UsbDemux::new(UsbMode::Console);
        let mut r = Rec::default();
        let all: Vec<u8> = (0..=255).collect();
        d.push(0, &all, &mut r);
        assert_eq!(r.console_bytes(), all);
        assert!(r.sessions().is_empty() && r.frames().is_empty() && r.banners() == 0);
    }

    #[test]
    fn console_mode_discards_input_for_50_ms_after_dtr() {
        let mut d = UsbDemux::new(UsbMode::Console);
        let mut r = Rec::default();
        d.on_dtr_rise(1000);
        d.push(1000, b"echo", &mut r);
        d.push(1049, b"echo", &mut r);
        assert!(r.take().is_empty());
        d.push(1050, b"ok", &mut r);
        assert_eq!(r.console_bytes(), b"ok");
        // The window is over for good.
        d.push(1051, b"!", &mut r);
        assert_eq!(r.console_bytes(), b"ok!");
    }

    #[test]
    fn console_quiet_window_survives_clock_wrap_and_a_new_dtr_rise_reopens_it() {
        let mut d = UsbDemux::new(UsbMode::Console);
        let mut r = Rec::default();
        d.on_dtr_rise(u32::MAX - 10);
        d.push(30, b"a", &mut r); // 41 ms later across the wrap
        assert!(r.take().is_empty());
        d.push(40, b"b", &mut r); // 51 ms later
        assert_eq!(r.console_bytes(), b"b");
        d.on_dtr_rise(100);
        d.push(120, b"c", &mut r);
        assert_eq!(r.console_bytes(), b"b");
    }

    #[test]
    fn console_mode_dtr_drop_ends_the_window_and_raises_nothing() {
        let mut d = UsbDemux::new(UsbMode::Console);
        let mut r = Rec::default();
        d.on_dtr_rise(0);
        d.on_dtr_drop(&mut r);
        d.push(1, b"a", &mut r);
        assert_eq!(r.take(), [Ev::Console(b'a')]);
    }

    #[test]
    fn the_sync_byte_in_text_mode_is_just_a_character() {
        let (mut d, mut r) = companion();
        d.push(0, b"a<b\r", &mut r);
        assert_eq!(r.console_bytes(), b"a<b\r");
        assert!(r.frames().is_empty());
    }
}
