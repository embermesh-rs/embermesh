//! A picture of what the UI draws, for the bench console (`ui shot` of the T-Deck's `ota-bench`
//! image; feature `shot`, and under `cfg(test)`). Never in an image for use.
//!
//! The picture is what [`Ui::draw`](crate::Ui::draw) renders: the UI's own state, not the
//! panel, the backlight or the keyboard light. This module holds everything that can be tested
//! on the host: the page and dialog rules ([`Ui::shot_gate`](crate::Ui::shot_gate), in
//! `app/shot.rs`), the run-length coding and the text lines, the checksums and the transfer's
//! state machine ([`Session`]). The firmware only renders strips, owns the memory and writes
//! to the USB console.
//!
//! # The picture
//!
//! 320 x 240 pixels, row by row, each an RGB565 value as two bytes, high byte first (the
//! panel's byte order). Run-length coded in packets (PackBits for 16-bit pixels):
//!
//! | first byte `c` | meaning |
//! |---|---|
//! | `0x00..=0x7F` | `c + 1` literal pixels follow (2 bytes each) |
//! | `0x80..=0xFF` | one pixel (2 bytes) follows, repeated `c - 0x80 + 2` times |
//!
//! Runs go across rows and strips. The coded bytes are cut into chunks of [`CHUNK`] bytes.
//!
//! # The lines
//!
//! The console carries the picture as text lines. Every line starts with [`MARK`] (log lines of
//! other tasks may land in between, or in front of it on the same line: the host takes the text
//! from the last [`MARK`] on), has a sequence number, a kind, a body, and ends with the CRC-32
//! (IEEE, as `zlib.crc32`) of everything before ` *`:
//!
//! ```text
//! EMSHOT <seq:4 hex> <kind> <body> *<crc:8 hex>
//! ```
//!
//! | seq | kind | body |
//! |---|---|---|
//! | `0000` | `H` | `w=320 h=240 fmt=rle565 page=<id> bytes=<n> lines=<n> chunk=72` |
//! | `0001`.. | `D` | the chunk, Base64 |
//! | last | `E` | `lines=<n> bytes=<n> px_crc=<8 hex>`: the CRC-32 of the 153600 bytes of the decoded picture |
//! | `0000` | `R` | `<reason id> <text>`: refused, no picture follows |
//! | `0000` | `N` | `not available <text>`: no picture follows (an app has the screen) |
//!
//! A lost or damaged line is asked for again with the console line `ui shot resend <list>` (a
//! list such as `3,5-9`, or `all`), see [`parse_ranges`]. The picture is kept in memory until
//! `ui shot done`, a refused page, a short idle time or [`MAX_AGE_MS`], so that it can be asked
//! for again. A refused page that comes while lines are due ends the transfer with the `R` (or
//! `N`) line of that page, which is also what a refused `ui shot` gets.
//!
//! The picture shows whatever the allowed pages show: messages, contact names and positions, and
//! anything typed or received, a password somebody wrote in a chat included (see [`Refusal`]
//! for what is refused).

use alloc::vec::Vec;
use core::fmt::Write as _;

use heapless::String as HString;
use zeroize::Zeroize as _;

use crate::app::Ui;

/// Width of the picture, pixels.
pub const WIDTH: u16 = 320;
/// Height of the picture, pixels.
pub const HEIGHT: u16 = 240;
/// Rows the firmware renders at a time (a strip of [`WIDTH`] x this many pixels, 7680 bytes).
pub const STRIP_ROWS: u16 = 12;
/// Strips in a picture.
pub const STRIPS: u16 = HEIGHT / STRIP_ROWS;
/// The most coded bytes a picture may take (what the firmware reserves while a picture is held).
pub const MAX_RLE: usize = 96 * 1024;
/// Coded bytes in a data line.
pub const CHUNK: usize = 72;
/// The text every line starts with.
pub const MARK: &str = "EMSHOT";
/// The longest line, with its line end.
pub const LINE_MAX: usize = 128;
/// How many ranges a resend asks for at most.
pub const RANGES_MAX: usize = 16;

/// A line, with its line end.
pub type Line = HString<LINE_MAX>;

// ---- checksum and Base64 ---------------------------------------------------------------------

/// The table of the nibble-wise CRC-32 (reflected, polynomial 0xEDB88320).
const CRC_NIBBLES: [u32; 16] = {
    let mut t = [0u32; 16];
    let mut i = 0;
    while i < 16 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 4 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// A running CRC-32 (IEEE 802.3, the one of zlib and PNG).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crc32(u32);

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    /// A new checksum of no bytes.
    pub const fn new() -> Self {
        Crc32(0xFFFF_FFFF)
    }

    /// Adds bytes.
    pub fn update(&mut self, data: &[u8]) {
        let mut c = self.0;
        for &b in data {
            c = (c >> 4) ^ CRC_NIBBLES[((c ^ u32::from(b)) & 0xF) as usize];
            c = (c >> 4) ^ CRC_NIBBLES[((c ^ u32::from(b >> 4)) & 0xF) as usize];
        }
        self.0 = c;
    }

    /// The checksum of what was added.
    pub const fn value(&self) -> u32 {
        !self.0
    }
}

/// The CRC-32 of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(data);
    c.value()
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Appends `data` as Base64 (standard alphabet, padded) to `out`; `false` when it did not fit.
pub(crate) fn push_base64(out: &mut Line, data: &[u8]) -> bool {
    for g in data.chunks(3) {
        let v = (u32::from(g[0]) << 16)
            | (u32::from(g.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(g.get(2).copied().unwrap_or(0));
        let digits = [
            B64[(v >> 18) as usize & 63],
            B64[(v >> 12) as usize & 63],
            if g.len() > 1 {
                B64[(v >> 6) as usize & 63]
            } else {
                b'='
            },
            if g.len() > 2 {
                B64[v as usize & 63]
            } else {
                b'='
            },
        ];
        for d in digits {
            if out.push(char::from(d)).is_err() {
                return false;
            }
        }
    }
    true
}

/// Closes a line: appends ` *<crc>` and the line end. The checksum covers what is in `body` now.
fn seal(mut body: Line) -> Line {
    let crc = crc32(body.as_bytes());
    // The bodies are built to leave room for the checksum and the line end.
    let _ = write!(body, " *{crc:08X}\r\n");
    body
}

/// The start of a line: the mark, the sequence number and the kind.
fn start(seq: u16, kind: char) -> Line {
    let mut l = Line::new();
    let _ = write!(l, "{MARK} {seq:04X} {kind} ");
    l
}

// ---- run-length coding -------------------------------------------------------------------------

/// Why no picture came out of the coder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// The coded picture would be larger than [`MAX_RLE`].
    TooBig,
    /// No memory for the coded bytes.
    Memory,
    /// The pixels pushed are not a whole picture, or an odd number of bytes.
    Size,
}

impl BuildError {
    /// The words for the console.
    pub fn text(self) -> &'static str {
        match self {
            BuildError::TooBig => "the picture is too complex to send",
            BuildError::Memory => "no memory for the picture",
            BuildError::Size => "the picture has the wrong size",
        }
    }
}

/// The run-length coder: takes the strips top to bottom.
pub struct Builder {
    out: Vec<u8>,
    run_px: u16,
    run_len: u16,
    lit: [u16; 128],
    lit_len: usize,
    crc: Crc32,
    pixels: u32,
}

impl Drop for Builder {
    fn drop(&mut self) {
        // The coded picture and the pixels in the literal packet may show messages.
        self.out.as_mut_slice().zeroize();
        self.lit.zeroize();
    }
}

impl core::fmt::Debug for Builder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Builder")
            .field("coded", &self.out.len())
            .field("pixels", &self.pixels)
            .finish_non_exhaustive()
    }
}

impl Builder {
    /// A coder with room for [`MAX_RLE`] coded bytes, reserved at once.
    ///
    /// # Errors
    ///
    /// [`BuildError::Memory`] when the room cannot be had.
    pub fn new() -> Result<Self, BuildError> {
        let mut out = Vec::new();
        out.try_reserve_exact(MAX_RLE)
            .map_err(|_| BuildError::Memory)?;
        Ok(Builder {
            out,
            run_px: 0,
            run_len: 0,
            lit: [0; 128],
            lit_len: 0,
            crc: Crc32::new(),
            pixels: 0,
        })
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), BuildError> {
        if self.out.len() + bytes.len() > MAX_RLE {
            return Err(BuildError::TooBig);
        }
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn flush_literals(&mut self) -> Result<(), BuildError> {
        let n = self.lit_len;
        if n == 0 {
            return Ok(());
        }
        self.lit_len = 0;
        // At most 128 pixels: the count minus one fits the low seven bits.
        self.put(&[(n - 1) as u8])?;
        for i in 0..n {
            let p = self.lit[i].to_be_bytes();
            self.put(&p)?;
        }
        Ok(())
    }

    fn literal(&mut self, p: u16) -> Result<(), BuildError> {
        if self.lit_len == self.lit.len() {
            self.flush_literals()?;
        }
        self.lit[self.lit_len] = p;
        self.lit_len += 1;
        Ok(())
    }

    fn end_run(&mut self) -> Result<(), BuildError> {
        let (p, n) = (self.run_px, self.run_len);
        self.run_len = 0;
        match n {
            0 => {}
            // Short runs cost less inside a literal packet.
            1 | 2 => {
                for _ in 0..n {
                    self.literal(p)?;
                }
            }
            _ => {
                self.flush_literals()?;
                let b = p.to_be_bytes();
                // 3..=129 repeats: the count minus two fits the low seven bits.
                self.put(&[0x80 + (n - 2) as u8, b[0], b[1]])?;
            }
        }
        Ok(())
    }

    /// Adds the next pixels, row by row, as bytes (two per pixel, high byte first): the bytes of
    /// a strip the UI drew.
    ///
    /// # Errors
    ///
    /// [`BuildError::Size`] for an odd number of bytes, [`BuildError::TooBig`] when the coded
    /// picture outgrows [`MAX_RLE`].
    pub fn push(&mut self, rgb565: &[u8]) -> Result<(), BuildError> {
        let (pairs, rest) = rgb565.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(BuildError::Size);
        }
        self.crc.update(rgb565);
        for pair in pairs {
            let p = u16::from_be_bytes(*pair);
            self.pixels += 1;
            if self.run_len > 0 && p == self.run_px && self.run_len < 129 {
                self.run_len += 1;
            } else {
                self.end_run()?;
                self.run_px = p;
                self.run_len = 1;
            }
        }
        Ok(())
    }

    /// Ends the picture of the page `page`.
    ///
    /// # Errors
    ///
    /// [`BuildError::Size`] when the pixels pushed are not exactly [`WIDTH`] x [`HEIGHT`],
    /// [`BuildError::TooBig`] when the last packets do not fit.
    pub fn finish(mut self, page: &'static str) -> Result<Picture, BuildError> {
        if self.pixels != u32::from(WIDTH) * u32::from(HEIGHT) {
            return Err(BuildError::Size);
        }
        self.end_run()?;
        self.flush_literals()?;
        Ok(Picture {
            rle: core::mem::take(&mut self.out),
            px_crc: self.crc.value(),
            page,
        })
    }
}

/// Why a coded picture does not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The coded bytes end inside a packet.
    Cut,
    /// More pixels than a picture holds.
    TooMany,
    /// Fewer pixels than a picture holds.
    TooFew,
}

/// Decodes a coded picture into [`WIDTH`] x [`HEIGHT`] pixels of two bytes each (the host side's
/// decoder is the Python harness; this one tests the coder).
///
/// # Errors
///
/// [`DecodeError`] for a cut packet or a wrong pixel count.
pub fn decode(rle: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let want = usize::from(WIDTH) * usize::from(HEIGHT) * 2;
    let mut out = Vec::with_capacity(want);
    let mut i = 0;
    while i < rle.len() {
        let c = rle[i];
        i += 1;
        if c < 0x80 {
            let n = usize::from(c) + 1;
            let bytes = rle.get(i..i + 2 * n).ok_or(DecodeError::Cut)?;
            i += 2 * n;
            out.extend_from_slice(bytes);
        } else {
            let n = usize::from(c - 0x80) + 2;
            let px = rle.get(i..i + 2).ok_or(DecodeError::Cut)?;
            i += 2;
            for _ in 0..n {
                out.extend_from_slice(px);
            }
        }
        if out.len() > want {
            return Err(DecodeError::TooMany);
        }
    }
    if out.len() < want {
        return Err(DecodeError::TooFew);
    }
    Ok(out)
}

// ---- the picture and its lines ---------------------------------------------------------------

/// A coded picture, ready to be sent line by line (and again).
#[derive(Clone, PartialEq, Eq)]
pub struct Picture {
    rle: Vec<u8>,
    px_crc: u32,
    page: &'static str,
}

impl Drop for Picture {
    fn drop(&mut self) {
        self.rle.as_mut_slice().zeroize();
    }
}

impl core::fmt::Debug for Picture {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Never the pixels: they may show messages.
        f.debug_struct("Picture")
            .field("page", &self.page)
            .field("coded", &self.rle.len())
            .finish_non_exhaustive()
    }
}

impl Picture {
    /// The id of the page it shows.
    pub fn page(&self) -> &'static str {
        self.page
    }

    /// The coded bytes.
    pub fn coded(&self) -> &[u8] {
        &self.rle
    }

    /// The CRC-32 of the decoded picture.
    pub fn px_crc(&self) -> u32 {
        self.px_crc
    }

    /// Data lines (chunks).
    pub fn data_lines(&self) -> u16 {
        // At most MAX_RLE / CHUNK + 1 = 1366: it fits.
        self.rle.len().div_ceil(CHUNK) as u16
    }

    /// The sequence number of the end line.
    pub fn last_seq(&self) -> u16 {
        self.data_lines() + 1
    }

    /// Line `seq` (header 0, data 1.., end last), or `None` beyond the end.
    pub fn line(&self, seq: u16) -> Option<Line> {
        let n = self.data_lines();
        let mut l;
        if seq == 0 {
            l = start(0, 'H');
            let _ = write!(
                l,
                "w={WIDTH} h={HEIGHT} fmt=rle565 page={} bytes={} lines={n} chunk={CHUNK}",
                self.page,
                self.rle.len()
            );
        } else if seq <= n {
            l = start(seq, 'D');
            let from = (usize::from(seq) - 1) * CHUNK;
            let to = (from + CHUNK).min(self.rle.len());
            push_base64(&mut l, &self.rle[from..to]);
        } else if seq == n + 1 {
            l = start(seq, 'E');
            let _ = write!(
                l,
                "lines={n} bytes={} px_crc={:08X}",
                self.rle.len(),
                self.px_crc
            );
        } else {
            return None;
        }
        Some(seal(l))
    }
}

/// The line that says no picture comes: `kind` is `R` (refused) or `N` (not available).
pub fn denial_line(kind: char, id: &str, text: &str) -> Line {
    let mut l = start(0, kind);
    let _ = write!(l, "{id} {text}");
    seal(l)
}

/// Reads the list of a `ui shot resend` line: `all`, or sequence numbers and ranges in decimal
/// (`3,5-9`). An empty or malformed list, a reversed range or more than [`RANGES_MAX`] entries is
/// `None`. `all` is `0..=0xFFFF` (cut at the end line when queued).
pub fn parse_ranges(text: &str) -> Option<heapless::Vec<(u16, u16), RANGES_MAX>> {
    let mut out = heapless::Vec::new();
    let text = text.trim();
    if text == "all" {
        out.push((0, u16::MAX)).ok()?;
        return Some(out);
    }
    for part in text.split(',') {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a.trim().parse::<u16>().ok()?, b.trim().parse::<u16>().ok()?),
            None => {
                let a = part.trim().parse::<u16>().ok()?;
                (a, a)
            }
        };
        if a > b {
            return None;
        }
        out.push((a, b)).ok()?;
    }
    Some(out)
}

// ---- the transfer -------------------------------------------------------------------------------

/// A picture on its way out: which lines are due, written when the USB console has room.
#[derive(Debug)]
pub struct Session {
    pic: Picture,
    todo: heapless::Deque<(u16, u16), RANGES_MAX>,
}

impl Session {
    /// A transfer of all of `pic`, from the header to the end line.
    pub fn new(pic: Picture) -> Self {
        let mut todo = heapless::Deque::new();
        let last = pic.last_seq();
        // The queue is empty: there is room.
        let _ = todo.push_back((0, last));
        Session { pic, todo }
    }

    /// The picture being sent.
    pub fn picture(&self) -> &Picture {
        &self.pic
    }

    /// Whether lines are still due.
    pub fn sending(&self) -> bool {
        !self.todo.is_empty()
    }

    /// Queues lines to send again (what the host asked for); ranges beyond the end line are cut.
    /// Returns `false` when they did not all fit the queue.
    pub fn resend(&mut self, ranges: &[(u16, u16)]) -> bool {
        let last = self.pic.last_seq();
        let mut all = true;
        for &(a, b) in ranges {
            if a > last {
                continue;
            }
            if self.todo.push_back((a, b.min(last))).is_err() {
                all = false;
            }
        }
        all
    }

    /// Writes due lines while `room` bytes and `max` lines allow, through `write` (which takes
    /// one whole line). Returns how many lines it wrote.
    pub fn pump(&mut self, mut room: usize, max: u16, write: &mut dyn FnMut(&[u8])) -> u16 {
        let mut written = 0;
        while written < max {
            let Some(&(a, b)) = self.todo.front() else {
                break;
            };
            let Some(line) = self.pic.line(a) else {
                // Past the end: nothing of this range is left.
                self.todo.pop_front();
                continue;
            };
            if line.len() > room {
                break;
            }
            write(line.as_bytes());
            room -= line.len();
            written += 1;
            if a >= b {
                self.todo.pop_front();
            } else if let Some(front) = self.todo.front_mut() {
                front.0 = a + 1;
            }
        }
        written
    }
}

// ---- what the console asked for, and the timers --------------------------------------------------

/// How long the console may have no room for a due line before the transfer is given up, ms.
pub const STALL_MS: u64 = 3_000;
/// How long a picture nobody asks about is held, ms.
pub const HOLD_MS: u64 = 30_000;
/// How long a picture is held at the most, whatever is asked of it, ms.
pub const MAX_AGE_MS: u64 = 90_000;

/// What the console asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// A new picture.
    Shot,
    /// Lines again (the picture is held).
    Resend(heapless::Vec<(u16, u16), RANGES_MAX>),
    /// Drop the picture.
    Done,
}

/// Why a held picture was dropped by the clock or the screen (for the log).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// The screen moved to a refused page.
    Refused(Refusal),
    /// The console had no room for [`STALL_MS`]: the host does not read.
    Stalled,
    /// Nobody asked for [`HOLD_MS`].
    Idle,
    /// It was held for [`MAX_AGE_MS`].
    Old,
}

/// The picture held for the console, or the one line that says there is none to come: the
/// requests, the timers and the writes of a transfer, with the time passed in (`now_ms`, any
/// monotonic clock). The firmware renders the picture and owns the console; it asks this what to
/// do, so the rules are tested on the host.
///
/// Every line, a refusal included, goes out only when the console has room for it whole.
#[derive(Debug)]
pub struct Hold {
    session: Option<Session>,
    /// A refusal or failure line still to be written.
    denial: Option<Line>,
    /// When the picture was made.
    born: u64,
    /// The last progress: lines written or a resend asked.
    used: u64,
    /// Since when a due line has found no room.
    stalled: Option<u64>,
}

impl Default for Hold {
    fn default() -> Self {
        Self::new()
    }
}

impl Hold {
    /// Nothing held.
    pub const fn new() -> Self {
        Hold {
            session: None,
            denial: None,
            born: 0,
            used: 0,
            stalled: None,
        }
    }

    /// A picture is held, so that a resend can be answered.
    pub fn held(&self) -> bool {
        self.session.is_some()
    }

    /// Lines are due: the firmware turns often (every few ms) while this holds.
    pub fn sending(&self) -> bool {
        self.denial.is_some() || self.session.as_ref().is_some_and(Session::sending)
    }

    /// `ui shot done`: drops what is held.
    pub fn done(&mut self) {
        *self = Self::new();
    }

    /// `ui shot resend`: queues the lines; `None` when no picture is held, else whether all the
    /// ranges fitted the queue. A resend counts as use of the picture, but never as an
    /// extension of [`MAX_AGE_MS`].
    pub fn resend(&mut self, ranges: &[(u16, u16)], now_ms: u64) -> Option<bool> {
        let s = self.session.as_mut()?;
        self.used = now_ms;
        Some(s.resend(ranges))
    }

    /// `ui shot`: drops what is held, then takes what the page is. A refused page queues the line
    /// that says so and gives `None`; an allowed page is given back for the firmware to render
    /// (then [`Hold::made`]).
    pub fn begin(&mut self, gate: Result<Allowed, Refusal>, now_ms: u64) -> Option<Allowed> {
        // The old picture's memory first: two never exist together.
        self.done();
        match gate {
            Ok(a) => Some(a),
            Err(r) => {
                self.deny(r.line());
                self.used = now_ms;
                None
            }
        }
    }

    /// The firmware's render came out: the picture is held and queued from its header on, or
    /// the failure is queued as a line.
    pub fn made(&mut self, result: Result<Picture, ShotError>, now_ms: u64) {
        match result {
            Ok(pic) => {
                self.session = Some(Session::new(pic));
                self.born = now_ms;
                self.used = now_ms;
                self.stalled = None;
            }
            Err(e) => {
                let text = match e {
                    ShotError::Build(b) => b.text(),
                    ShotError::Refused(r) => r.text(),
                };
                self.deny(denial_line('N', "failed", text));
                self.used = now_ms;
            }
        }
    }

    fn deny(&mut self, line: Line) {
        self.session = None;
        self.denial = Some(line);
        self.stalled = None;
    }

    /// One turn of the transfer: `gate` is what the screen shows now, `room` the bytes the
    /// console takes, `max` the most lines to write. Writes through `write` (one whole line per
    /// call). Returns why a picture or a line was given up, if it was.
    pub fn turn(
        &mut self,
        now_ms: u64,
        gate: Result<(), Refusal>,
        room: usize,
        max: u16,
        write: &mut dyn FnMut(&[u8]),
    ) -> Option<Dropped> {
        if self.session.is_some() && now_ms.saturating_sub(self.born) >= MAX_AGE_MS {
            self.done();
            return Some(Dropped::Old);
        }
        if let (Some(s), Err(r)) = (self.session.as_ref(), gate) {
            // The page turned secret: the picture goes, and the host is told if it is still on
            // its way (a finished transfer needs no word).
            let due = s.sending();
            self.session = None;
            self.stalled = None;
            if due {
                self.denial = Some(r.line());
                self.used = now_ms;
            }
            return Some(Dropped::Refused(r));
        }
        let mut written = 0;
        let mut due = false;
        if let Some(line) = self.denial.as_ref() {
            due = true;
            if line.len() <= room {
                write(line.as_bytes());
                self.denial = None;
                written = 1;
            }
        } else if let Some(s) = self.session.as_mut() {
            due = s.sending();
            written = s.pump(room, max, write);
        }
        if written > 0 {
            self.used = now_ms;
        }
        if due && written == 0 {
            let since = *self.stalled.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= STALL_MS {
                self.done();
                return Some(Dropped::Stalled);
            }
            return None;
        }
        self.stalled = None;
        if self.session.is_some() && !self.sending() && now_ms.saturating_sub(self.used) >= HOLD_MS
        {
            self.done();
            return Some(Dropped::Idle);
        }
        None
    }
}

// ---- what is refused -------------------------------------------------------------------------------

/// Why no picture of the screen is made: it can show a secret, or an app has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The backup passphrase page (the words, and the words being typed back).
    Passphrase,
    /// The Bluetooth page, the PIN editor or the PIN change sheet.
    BluetoothPin,
    /// The firmware update page: the web upload code, the hotspot key, the Wi-Fi password form.
    UpdatePage,
    /// The sheet with the QR code of the web upload address (it carries the code).
    QrCode,
    /// The update decision sheet: it draws the update host or the address of the uploader.
    UpdateSheet,
    /// A Lua app has the display: it is not drawn by the UI.
    App,
}

impl Refusal {
    /// A short id for the lines and for `ui state`.
    pub fn id(self) -> &'static str {
        match self {
            Refusal::Passphrase => "passphrase",
            Refusal::BluetoothPin => "ble-pin",
            Refusal::UpdatePage => "update-page",
            Refusal::QrCode => "qr-code",
            Refusal::UpdateSheet => "update-sheet",
            Refusal::App => "app",
        }
    }

    /// The words for the console.
    pub fn text(self) -> &'static str {
        match self {
            Refusal::Passphrase => "the backup passphrase page can show the words",
            Refusal::BluetoothPin => "the Bluetooth PIN can be on this page",
            Refusal::UpdatePage => {
                "the update page can show the web upload code, the hotspot key or the Wi-Fi password"
            }
            Refusal::QrCode => "the QR code carries the web upload code",
            Refusal::UpdateSheet => {
                "the update sheet shows the update host or the uploader's address"
            }
            Refusal::App => "not available: an app has the display",
        }
    }

    /// The line kind that says it: `N` when an app has the screen, `R` otherwise.
    pub fn kind(self) -> char {
        if self == Refusal::App { 'N' } else { 'R' }
    }

    /// The line that tells the host.
    pub fn line(self) -> Line {
        denial_line(self.kind(), self.id(), self.text())
    }
}

/// What a picture would show: the page, by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Allowed {
    /// The page, such as `home`, `chat` or `settings/display`.
    pub page: &'static str,
}

/// The overlays the UI shows over its page, by kind only (never their text): for `ui state`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layers {
    /// The sheet or dialog of the UI, such as `dialog:first-use`.
    pub sheet: Option<&'static str>,
    /// The sheet of the firmware update flow, such as `fw:decide`.
    pub fw: Option<&'static str>,
    /// The toast, `toast` or `toast:message`.
    pub toast: Option<&'static str>,
    /// The quick settings shade is open.
    pub shade: bool,
}

impl core::fmt::Display for Layers {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut first = true;
        let mut item = |f: &mut core::fmt::Formatter<'_>, s: &str| {
            let r = write!(f, "{}{s}", if first { "" } else { "+" });
            first = false;
            r
        };
        for s in [self.sheet, self.fw, self.toast].into_iter().flatten() {
            item(f, s)?;
        }
        if self.shade {
            item(f, "shade")?;
        }
        if first {
            f.write_str("none")?;
        }
        Ok(())
    }
}

/// Why no picture was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotError {
    /// The page is refused; nothing was rendered.
    Refused(Refusal),
    /// The coder failed.
    Build(BuildError),
}

impl From<BuildError> for ShotError {
    fn from(e: BuildError) -> Self {
        ShotError::Build(e)
    }
}

/// Renders the whole picture of `ui` in one go (no pause between strips): for tests and tools on
/// the host. The firmware does the same strip by strip with a pause between them.
///
/// # Errors
///
/// [`ShotError::Refused`] before anything is rendered; the coder's error after.
pub fn render(ui: &Ui) -> Result<Picture, ShotError> {
    let allowed = ui.shot_gate().map_err(ShotError::Refused)?;
    Ok(render_allowed(ui, allowed)?)
}

/// Bytes of a strip: [`STRIP_ROWS`] rows of [`WIDTH`] pixels.
pub const STRIP_BYTES: usize = WIDTH as usize * STRIP_ROWS as usize * 2;

/// Draws strip `i` (`0..STRIPS`) of the UI into `buf` (at least [`STRIP_BYTES`]): the call the
/// panel's own drawing makes, `Ui::draw` on a canvas over the strip's window. Reads the UI only.
pub fn draw_strip(ui: &Ui, i: u16, buf: &mut [u8]) {
    let r = crate::Rect::new(0, i * STRIP_ROWS, WIDTH, STRIP_ROWS);
    ui.draw(&mut crate::Canvas::new(r, buf));
}

/// The same as [`render`], for a page already checked.
///
/// # Errors
///
/// The coder's [`BuildError`].
pub fn render_allowed(ui: &Ui, allowed: Allowed) -> Result<Picture, BuildError> {
    let mut b = Builder::new()?;
    let mut strip = alloc::vec![0u8; STRIP_BYTES];
    for i in 0..STRIPS {
        draw_strip(ui, i, &mut strip);
        b.push(&strip)?;
    }
    b.finish(allowed.page)
}
