//! The SD-over-SPI driver against a simulated card: start-up paths, a FAT32 volume mounted
//! through `embedded-sdmmc` and read back as a PC would, fault injection and error mapping, the
//! one-command-per-session rule, the time limits, and random answers.

mod common;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use common::{Image, Pc, TestRng, fat32_image, rec, root};
use em_sdstore::sdspi::{
    BUSY_POLL_US, INIT_TIMEOUT_US, R1_ADDRESS_ERROR, TOKEN_TIMEOUT_US, WRITE_BUSY_TIMEOUT_MS,
};
use em_sdstore::{
    CardError, CardKind, FixedTime, LinkError, SdCard, SdIo, SdLink, SdStore, Speed, StoreConfig,
};
use embedded_sdmmc::{Block, BlockDevice, BlockIdx, Mode, VolumeIdx, VolumeManager};

// --- the simulated card ------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// SDSC without CMD8.
    V1,
    /// SDSC version 2 (CCS = 0).
    V2Sdsc,
    /// SDHC (CCS = 1).
    Sdhc,
}

/// How the card behaves; the fault counters count down as they fire.
#[derive(Clone, Debug)]
struct Cfg {
    kind: Kind,
    /// ACMD41 answers "idle" this many times before "ready".
    init_polls: u32,
    never_ready: bool,
    /// 0xFF bytes before each R1 (the card's Ncr, 1..=8).
    ncr: usize,
    /// Write programming time, µs.
    busy_us: u64,
    /// Time from CMD17 to its data token, µs.
    token_delay_us: u64,
    read_crc_errors: u32,
    read_error_tokens: u32,
    write_crc_rejects: u32,
    write_errors: u32,
    cmd_crc_errors: u32,
    cmd8_bad_echo: bool,
    refuse_cmd59: bool,
    /// R2 of CMD13 after a write.
    status_r2: u8,
}

impl Cfg {
    fn new(kind: Kind) -> Self {
        Cfg {
            kind,
            init_polls: 3,
            never_ready: false,
            ncr: 1,
            busy_us: 300,
            token_delay_us: 200,
            read_crc_errors: 0,
            read_error_tokens: 0,
            write_crc_rejects: 0,
            write_errors: 0,
            cmd_crc_errors: 0,
            cmd8_bad_echo: false,
            refuse_cmd59: false,
            status_r2: 0,
        }
    }
}

enum Rx {
    Idle,
    Cmd(Vec<u8>),
    Token(u32),
    Data(u32, Vec<u8>),
}

struct Card {
    cfg: Cfg,
    img: Image,
    /// Bytes of clocks seen with the card deselected since power-up.
    power_clocks: usize,
    spi_mode: bool,
    ready: bool,
    app: bool,
    acmd41: u32,
    crc_on: bool,
    rx: Rx,
    out: VecDeque<u8>,
    /// A read's data frame and when its token becomes available, ns.
    pending: Option<(u64, Vec<u8>)>,
    busy_until: u64,
}

/// CRC7 and CRC16 as the specification defines them, written independently of the driver.
fn crc7(bytes: &[u8]) -> u8 {
    let mut crc: u8 = 0;
    for &b in bytes {
        for i in (0..8).rev() {
            let bit = (b >> i) & 1;
            let top = (crc >> 6) & 1;
            crc = (crc << 1) & 0x7F;
            if bit ^ top == 1 {
                crc ^= 0x09;
            }
        }
    }
    (crc << 1) | 1
}

fn crc16(bytes: &[u8]) -> u16 {
    bytes.iter().fold(0u16, |mut crc, &b| {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
        crc
    })
}

fn frame(token: u8, data: &[u8], good_crc: bool) -> Vec<u8> {
    let mut v = vec![token];
    v.extend_from_slice(data);
    let crc = crc16(data) ^ u16::from(!good_crc);
    v.extend_from_slice(&crc.to_be_bytes());
    v
}

impl Card {
    fn new(cfg: Cfg, img: Image) -> Self {
        Card {
            cfg,
            img,
            power_clocks: 0,
            spi_mode: false,
            ready: false,
            app: false,
            acmd41: 0,
            crc_on: false,
            rx: Rx::Idle,
            out: VecDeque::new(),
            pending: None,
            busy_until: 0,
        }
    }

    fn csd(&self) -> [u8; 16] {
        let mut c = [0u8; 16];
        let n = self.img.num_blocks;
        if self.cfg.kind == Kind::Sdhc {
            let c_size = n / 1024 - 1;
            c[0] = 0x40;
            c[7] = (c_size >> 16) as u8 & 0x3F;
            c[8] = (c_size >> 8) as u8;
            c[9] = c_size as u8;
        } else {
            // 512-byte read blocks, mult 7: (c_size + 1) * 512 blocks.
            let c_size = n / 512 - 1;
            c[5] = 9;
            c[6] = (c_size >> 10) as u8 & 0x03;
            c[7] = (c_size >> 2) as u8;
            c[8] = ((c_size & 3) as u8) << 6;
            c[9] = 0x03;
            c[10] = 0x80;
        }
        c
    }

    fn idle_bit(&self) -> u8 {
        u8::from(!self.ready)
    }

    fn respond(&mut self, r1: u8, extra: &[u8]) {
        self.out.extend(std::iter::repeat_n(0xFF, self.cfg.ncr));
        self.out.push_back(r1);
        self.out.extend(extra);
    }

    /// The block for a command argument, or the R1 error.
    fn block(&self, arg: u32) -> Result<u32, u8> {
        let b = if self.cfg.kind == Kind::Sdhc {
            arg
        } else if !arg.is_multiple_of(512) {
            return Err(0x20);
        } else {
            arg / 512
        };
        if b >= self.img.num_blocks {
            return Err(0x40);
        }
        Ok(b)
    }

    fn command(&mut self, f: &[u8], now: u64, st: &mut Session) {
        st.cmds += 1;
        let index = f[0] & 0x3F;
        let arg = u32::from_be_bytes([f[1], f[2], f[3], f[4]]);
        if index == 0 {
            if f[5] != crc7(&f[..5]) {
                return;
            }
            self.spi_mode = true;
            self.ready = false;
            self.app = false;
            self.acmd41 = 0;
            self.crc_on = false;
            self.respond(0x01, &[]);
            return;
        }
        if !self.spi_mode {
            return;
        }
        let app = std::mem::take(&mut self.app);
        if (self.crc_on || index == 8) && f[5] != crc7(&f[..5]) {
            self.respond(0x08 | self.idle_bit(), &[]);
            return;
        }
        if self.cfg.cmd_crc_errors > 0 && self.ready {
            self.cfg.cmd_crc_errors -= 1;
            self.respond(0x08, &[]);
            return;
        }
        let idle = self.idle_bit();
        match (index, app) {
            (8, _) => {
                if self.cfg.kind == Kind::V1 {
                    self.respond(0x05, &[]);
                } else {
                    let echo = if self.cfg.cmd8_bad_echo {
                        0x55
                    } else {
                        arg as u8
                    };
                    self.respond(idle, &[0, 0, (arg >> 8) as u8 & 0x0F, echo]);
                }
            }
            (55, _) => {
                self.app = true;
                self.respond(idle, &[]);
            }
            (41, true) => {
                let hcs = arg & (1 << 30) != 0;
                self.acmd41 += 1;
                let can = !(self.cfg.kind == Kind::Sdhc && !hcs) && !self.cfg.never_ready;
                if can && self.acmd41 > self.cfg.init_polls {
                    self.ready = true;
                }
                let idle = self.idle_bit();
                self.respond(idle, &[]);
            }
            (58, _) => {
                let mut b0 = 0;
                if self.ready {
                    b0 |= 0x80;
                    if self.cfg.kind == Kind::Sdhc {
                        b0 |= 0x40;
                    }
                }
                self.respond(idle, &[b0, 0xFF, 0x80, 0x00]);
            }
            (59, _) => {
                if self.cfg.refuse_cmd59 {
                    self.respond(idle | 0x04, &[]);
                } else {
                    self.crc_on = arg & 1 != 0;
                    self.respond(idle, &[]);
                }
            }
            _ if !self.ready => self.respond(0x05, &[]),
            (16, _) => self.respond(if arg == 512 { 0 } else { 0x40 }, &[]),
            (9 | 10, _) => {
                let reg = if index == 9 {
                    self.csd()
                } else {
                    *b"CIDCIDCIDCIDCID!"
                };
                st.blocks += 1;
                let mut extra = vec![0xFF];
                extra.extend(frame(0xFE, &reg, true));
                self.respond(0, &extra);
            }
            (17, _) => match self.block(arg) {
                Err(r1) => self.respond(r1, &[]),
                Ok(b) => {
                    self.respond(0, &[]);
                    st.blocks += 1;
                    let data = self.img.get(b);
                    let fr = if self.cfg.read_error_tokens > 0 {
                        self.cfg.read_error_tokens -= 1;
                        vec![0x08]
                    } else if self.cfg.read_crc_errors > 0 {
                        self.cfg.read_crc_errors -= 1;
                        frame(0xFE, &data, false)
                    } else {
                        frame(0xFE, &data, true)
                    };
                    self.pending = Some((now + self.cfg.token_delay_us * 1000, fr));
                }
            },
            (24, _) => match self.block(arg) {
                Err(r1) => self.respond(r1, &[]),
                Ok(b) => {
                    self.respond(0, &[]);
                    self.rx = Rx::Token(b);
                }
            },
            (13, _) => {
                let r2 = std::mem::take(&mut self.cfg.status_r2);
                self.respond(0, &[r2]);
            }
            _ => self.respond(idle | 0x04, &[]),
        }
    }

    fn mosi(&mut self, b: u8, now: u64, st: &mut Session) {
        if now < self.busy_until {
            return;
        }
        match std::mem::replace(&mut self.rx, Rx::Idle) {
            Rx::Idle => {
                if b & 0xC0 == 0x40 {
                    self.rx = Rx::Cmd(vec![b]);
                }
            }
            Rx::Cmd(mut v) => {
                v.push(b);
                if v.len() == 6 {
                    self.command(&v, now, st);
                } else {
                    self.rx = Rx::Cmd(v);
                }
            }
            Rx::Token(blk) => {
                self.rx = match b {
                    0xFE => Rx::Data(blk, Vec::with_capacity(514)),
                    0xFF => Rx::Token(blk),
                    _ => Rx::Idle,
                }
            }
            Rx::Data(blk, mut v) => {
                v.push(b);
                if v.len() < 514 {
                    self.rx = Rx::Data(blk, v);
                    return;
                }
                st.blocks += 1;
                let data: [u8; 512] = v[..512].try_into().unwrap();
                let crc = u16::from_be_bytes([v[512], v[513]]);
                let resp = if self.crc_on && crc != crc16(&data) {
                    0x0B
                } else if self.cfg.write_crc_rejects > 0 {
                    self.cfg.write_crc_rejects -= 1;
                    0x0B
                } else if self.cfg.write_errors > 0 {
                    self.cfg.write_errors -= 1;
                    0x0D
                } else {
                    self.img.put(blk, &data);
                    self.busy_until = now + self.cfg.busy_us * 1000;
                    0x05
                };
                self.out.push_back(0xE0 | resp);
            }
        }
    }

    fn miso(&mut self, now: u64) -> u8 {
        if let Some(b) = self.out.pop_front() {
            return b;
        }
        if now < self.busy_until {
            return 0x00;
        }
        if let Some((at, _)) = &self.pending
            && now >= *at
        {
            let (_, fr) = self.pending.take().unwrap();
            self.out.extend(fr);
            return self.out.pop_front().unwrap();
        }
        0xFF
    }

    fn deselect(&mut self) {
        self.out.clear();
        self.pending = None;
        self.rx = Rx::Idle;
    }
}

#[derive(Default)]
struct Session {
    cmds: u32,
    blocks: u32,
}

/// What the link saw.
#[derive(Debug, Default)]
struct Stats {
    sessions: u32,
    max_cmds: u32,
    max_blocks: u32,
    /// Sessions with more than one command or one block.
    violations: u32,
    /// Longest session, ns.
    max_hold: u64,
}

struct Bus {
    card: Option<Card>,
    /// Random answers instead of the card.
    noise: Option<u64>,
    /// Virtual time, ns.
    now: u64,
    speed: Speed,
    stats: Stats,
    session: Session,
    /// Fail the next session to get the bus.
    bus_busy: bool,
}

impl Bus {
    fn tick(&mut self) {
        self.now += match self.speed {
            Speed::Init400k => 20_000,
            Speed::Fast20M => 400,
        };
    }

    fn xfer(&mut self, mosi: u8) -> u8 {
        self.tick();
        let now = self.now;
        let miso = if let Some(x) = &mut self.noise {
            *x ^= *x << 13;
            *x ^= *x >> 7;
            *x ^= *x << 17;
            (*x >> 24) as u8
        } else if let Some(c) = &mut self.card {
            c.miso(now)
        } else {
            0xFF
        };
        if let Some(c) = &mut self.card {
            c.mosi(mosi, now, &mut self.session);
        }
        miso
    }
}

struct Io<'a>(&'a mut Bus);

impl SdIo for Io<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        for &b in bytes {
            self.0.xfer(b);
        }
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<(), LinkError> {
        for b in buf {
            *b = self.0.xfer(0xFF);
        }
        Ok(())
    }

    fn now_us(&self) -> u64 {
        self.0.now / 1000
    }
}

/// The simulated link; clones share the bus.
#[derive(Clone)]
struct Mock(Rc<RefCell<Bus>>);

impl Mock {
    fn new(cfg: Cfg, img: Image) -> Self {
        Self::with(Some(Card::new(cfg, img)))
    }

    fn with(card: Option<Card>) -> Self {
        Mock(Rc::new(RefCell::new(Bus {
            card,
            noise: None,
            now: 0,
            speed: Speed::Init400k,
            stats: Stats::default(),
            session: Session::default(),
            bus_busy: false,
        })))
    }

    fn now_ns(&self) -> u64 {
        self.0.borrow().now
    }

    fn cfg(&self, f: impl FnOnce(&mut Cfg)) {
        f(&mut self.0.borrow_mut().card.as_mut().unwrap().cfg);
    }

    fn image(&self) -> Image {
        self.0.borrow().card.as_ref().unwrap().img.clone()
    }

    fn stats(&self) -> std::cell::Ref<'_, Stats> {
        std::cell::Ref::map(self.0.borrow(), |b| &b.stats)
    }
}

impl SdLink for Mock {
    fn session<R>(
        &mut self,
        speed: Speed,
        f: &mut dyn FnMut(&mut dyn SdIo) -> R,
    ) -> Result<R, LinkError> {
        let mut bus = self.0.borrow_mut();
        if std::mem::take(&mut bus.bus_busy) {
            return Err(LinkError::Busy);
        }
        bus.speed = speed;
        bus.session = Session::default();
        let start = bus.now;
        let r = f(&mut Io(&mut bus));
        if let Some(c) = &mut bus.card {
            c.deselect();
        }
        bus.xfer(0xFF);
        let s = std::mem::take(&mut bus.session);
        let hold = bus.now - start;
        let st = &mut bus.stats;
        st.sessions += 1;
        st.max_cmds = st.max_cmds.max(s.cmds);
        st.max_blocks = st.max_blocks.max(s.blocks);
        st.violations += u32::from(s.cmds > 1 || s.blocks > 1);
        st.max_hold = st.max_hold.max(hold);
        Ok(r)
    }

    fn idle_clocks(&mut self, speed: Speed, bytes: usize) -> Result<(), LinkError> {
        let mut bus = self.0.borrow_mut();
        bus.speed = speed;
        for _ in 0..bytes {
            bus.tick();
        }
        if let Some(c) = &mut bus.card {
            c.power_clocks += bytes;
            c.deselect();
        }
        Ok(())
    }

    fn delay_us(&mut self, us: u32) {
        self.0.borrow_mut().now += u64::from(us) * 1000;
    }

    fn now_us(&self) -> u64 {
        self.0.borrow().now / 1000
    }
}

fn start(cfg: Cfg, img: Image) -> (SdCard<Mock>, Mock) {
    let m = Mock::new(cfg, img);
    let card = SdCard::init(m.clone()).map_err(|(_, e)| e).unwrap();
    (card, m)
}

fn small_image(blocks: u32) -> Image {
    Image {
        num_blocks: blocks,
        ..Image::default()
    }
}

fn pattern(seed: u8) -> Block {
    let mut b = Block::new();
    for (i, x) in b.contents.iter_mut().enumerate() {
        *x = (i as u8).wrapping_mul(31) ^ seed;
    }
    b
}

fn read1(card: &SdCard<Mock>, idx: u32) -> Result<[u8; 512], CardError> {
    let mut b = [Block::new()];
    card.read(&mut b, BlockIdx(idx))?;
    Ok(b[0].contents)
}

// --- start-up ----------------------------------------------------------------------------------

#[test]
fn init_each_card_kind() {
    for (kind, want) in [
        (Kind::V1, CardKind::Sdsc1),
        (Kind::V2Sdsc, CardKind::Sdsc2),
        (Kind::Sdhc, CardKind::Sdhc),
    ] {
        let (card, m) = start(Cfg::new(kind), small_image(8192));
        assert_eq!(card.kind(), want);
        assert_eq!(card.block_count(), 8192);
        assert_eq!(card.num_blocks().unwrap().0, 8192);
        assert_eq!(card.cid(), b"CIDCIDCIDCIDCID!");
        assert_eq!(card.retries(), 0);
        let c = m.0.borrow();
        assert!(c.card.as_ref().unwrap().crc_on, "CRC checking turned on");
        assert!(c.card.as_ref().unwrap().power_clocks >= 10);
        assert_eq!(c.stats.violations, 0);
        // Three ACMD41 polls 5 ms apart: well under 100 ms.
        assert!(c.now < 100_000_000, "{kind:?} took {} ns", c.now);
    }
}

#[test]
fn init_without_crc_support_still_works() {
    let mut cfg = Cfg::new(Kind::Sdhc);
    cfg.refuse_cmd59 = true;
    let (card, m) = start(cfg, small_image(4096));
    assert!(!m.0.borrow().card.as_ref().unwrap().crc_on);
    card.write(&[pattern(1)], BlockIdx(7)).unwrap();
    assert_eq!(read1(&card, 7).unwrap(), pattern(1).contents);
}

#[test]
fn wake_and_no_card() {
    let mut m = Mock::new(Cfg::new(Kind::Sdhc), small_image(1024));
    SdCard::wake(&mut m).unwrap();
    assert!(m.0.borrow().card.as_ref().unwrap().spi_mode);
    // `init` after `wake` starts again from CMD0.
    SdCard::init(m).map_err(|(_, e)| e).unwrap();

    let mut none = Mock::with(None);
    assert_eq!(SdCard::wake(&mut none), Err(CardError::NoCard));
    let (_, e) = SdCard::init(none.clone()).unwrap_err();
    assert_eq!(e, CardError::NoCard);
    // Ten CMD0 tries 1 ms apart, then give up.
    assert!(none.now_ns() < 50_000_000);
}

#[test]
fn init_never_ready_times_out_within_a_second() {
    let mut cfg = Cfg::new(Kind::Sdhc);
    cfg.never_ready = true;
    let m = Mock::new(cfg, small_image(1024));
    let (_, e) = SdCard::init(m.clone()).unwrap_err();
    assert_eq!(e, CardError::Timeout);
    let ns = m.now_ns();
    assert!(
        ns > 900_000_000 && ns <= INIT_TIMEOUT_US * 1000 + 20_000_000,
        "{ns} ns"
    );
}

#[test]
fn init_bad_cmd8_echo_is_rejected() {
    let mut cfg = Cfg::new(Kind::Sdhc);
    cfg.cmd8_bad_echo = true;
    let (_, e) = SdCard::init(Mock::new(cfg, small_image(1024))).unwrap_err();
    assert_eq!(e, CardError::Rejected(0x55));
}

#[test]
fn init_link_error_returns_the_link() {
    let m = Mock::new(Cfg::new(Kind::Sdhc), small_image(1024));
    m.0.borrow_mut().bus_busy = true;
    let (back, e) = SdCard::init(m).unwrap_err();
    // `idle_clocks` does not go through a session; the first CMD0 session fails.
    assert_eq!(e, CardError::Link(LinkError::Busy));
    SdCard::init(back).map_err(|(_, e)| e).unwrap();
}

#[test]
fn slow_ncr_is_fine() {
    let mut cfg = Cfg::new(Kind::Sdhc);
    cfg.ncr = 8;
    let (card, _) = start(cfg, small_image(1024));
    card.write(&[pattern(9)], BlockIdx(3)).unwrap();
    assert_eq!(read1(&card, 3).unwrap(), pattern(9).contents);
}

// --- blocks ------------------------------------------------------------------------------------

#[test]
fn addressing_sdsc_bytes_sdhc_blocks() {
    for kind in [Kind::V1, Kind::V2Sdsc, Kind::Sdhc] {
        let (card, m) = start(Cfg::new(kind), small_image(4096));
        let blocks = [pattern(1), pattern(2), pattern(3)];
        card.write(&blocks, BlockIdx(4093)).unwrap();
        let img = m.image();
        for (i, b) in blocks.iter().enumerate() {
            assert_eq!(img.get(4093 + i as u32), b.contents, "{kind:?}");
        }
        let mut back = [Block::new(), Block::new(), Block::new()];
        card.read(&mut back, BlockIdx(4093)).unwrap();
        for (b, w) in back.iter().zip(&blocks) {
            assert_eq!(b.contents, w.contents);
        }
        // Past the end: refused before any bus traffic.
        let sessions = m.stats().sessions;
        assert_eq!(
            read1(&card, 4096),
            Err(CardError::Rejected(R1_ADDRESS_ERROR))
        );
        assert_eq!(
            read1(&card, u32::MAX),
            Err(CardError::Rejected(R1_ADDRESS_ERROR))
        );
        assert_eq!(m.stats().sessions, sessions);
        // A run over the end writes what fits, then stops.
        assert_eq!(
            card.write(&blocks, BlockIdx(4094)),
            Err(CardError::Rejected(R1_ADDRESS_ERROR))
        );
        assert_eq!(m.image().get(4095), blocks[1].contents);
        assert_eq!(m.stats().violations, 0);
    }
}

#[test]
fn empty_transfers_do_nothing() {
    let (card, m) = start(Cfg::new(Kind::Sdhc), small_image(1024));
    let n = m.stats().sessions;
    card.read(&mut [], BlockIdx(0)).unwrap();
    card.write(&[], BlockIdx(0)).unwrap();
    assert_eq!(m.stats().sessions, n);
}

#[test]
fn write_busy_releases_the_bus() {
    let mut cfg = Cfg::new(Kind::Sdhc);
    cfg.busy_us = 45_000;
    let (card, m) = start(cfg, small_image(1024));
    m.0.borrow_mut().stats = Stats::default();
    card.write(&[pattern(5)], BlockIdx(10)).unwrap();
    let st = m.stats();
    // One write session, about 45 ms / 100 µs busy polls, one CMD13.
    assert!(st.sessions > 300, "{st:?}");
    // No session lasts anywhere near the busy time: the write session is ~0.2 ms at 20 MHz.
    assert!(st.max_hold < 1_000_000, "{st:?}");
    assert_eq!(st.violations, 0);
    drop(st);
    assert_eq!(read1(&card, 10).unwrap(), pattern(5).contents);
}

#[test]
fn write_busy_timeout_then_recovers() {
    let mut cfg = Cfg::new(Kind::Sdhc);
    cfg.busy_us = 800_000;
    let (card, m) = start(cfg, small_image(1024));
    let t0 = m.now_ns();
    assert_eq!(
        card.write(&[pattern(6)], BlockIdx(1)),
        Err(CardError::Timeout)
    );
    let waited = m.now_ns() - t0;
    let limit = u64::from(WRITE_BUSY_TIMEOUT_MS) * 1_000_000;
    assert!(
        waited >= limit && waited < limit + u64::from(BUSY_POLL_US) * 10_000,
        "{waited}"
    );
    assert!(m.stats().max_hold < 1_000_000);
    // The next command first waits out the busy time (it would read the held-low line as R1 0).
    assert_eq!(read1(&card, 1).unwrap(), pattern(6).contents);
}

#[test]
fn read_token_wait_is_bounded() {
    let (card, m) = start(Cfg::new(Kind::Sdhc), small_image(1024));
    m.cfg(|c| c.token_delay_us = 50_000);
    read1(&card, 0).unwrap();
    m.cfg(|c| c.token_delay_us = 250_000);
    let t0 = m.now_ns();
    assert_eq!(read1(&card, 0), Err(CardError::Timeout));
    let waited = m.now_ns() - t0;
    assert!(
        (TOKEN_TIMEOUT_US * 1000..TOKEN_TIMEOUT_US * 1000 + 1_000_000).contains(&waited),
        "{waited}"
    );
}

#[test]
fn crc_and_token_errors_retry_once() {
    let (card, m) = start(Cfg::new(Kind::Sdhc), small_image(1024));
    card.write(&[pattern(7)], BlockIdx(2)).unwrap();

    m.cfg(|c| c.read_crc_errors = 1);
    assert_eq!(read1(&card, 2).unwrap(), pattern(7).contents);
    assert_eq!(card.retries(), 1);
    m.cfg(|c| c.read_crc_errors = 2);
    assert_eq!(read1(&card, 2), Err(CardError::Crc));

    m.cfg(|c| c.read_error_tokens = 1);
    assert_eq!(read1(&card, 2).unwrap(), pattern(7).contents);
    m.cfg(|c| c.read_error_tokens = 2);
    assert_eq!(read1(&card, 2), Err(CardError::Rejected(0x08)));

    m.cfg(|c| c.write_crc_rejects = 1);
    card.write(&[pattern(8)], BlockIdx(2)).unwrap();
    assert_eq!(read1(&card, 2).unwrap(), pattern(8).contents);
    m.cfg(|c| c.write_crc_rejects = 2);
    assert_eq!(card.write(&[pattern(9)], BlockIdx(2)), Err(CardError::Crc));
    assert_eq!(read1(&card, 2).unwrap(), pattern(8).contents);

    m.cfg(|c| c.write_errors = 2);
    assert_eq!(
        card.write(&[pattern(9)], BlockIdx(2)),
        Err(CardError::Rejected(0x0D))
    );

    m.cfg(|c| c.cmd_crc_errors = 1);
    assert_eq!(read1(&card, 2).unwrap(), pattern(8).contents);
    m.cfg(|c| c.cmd_crc_errors = 2);
    assert_eq!(read1(&card, 2), Err(CardError::Rejected(0x08)));
    // One retry for each injected fault above.
    assert_eq!(card.retries(), 9);
    assert_eq!(m.stats().violations, 0);
}

#[test]
fn write_status_error_is_rejected() {
    let (card, m) = start(Cfg::new(Kind::Sdhc), small_image(1024));
    m.cfg(|c| c.status_r2 = 0x04);
    assert_eq!(
        card.write(&[pattern(1)], BlockIdx(0)),
        Err(CardError::Rejected(0x04))
    );
}

#[test]
fn card_removed_and_link_errors() {
    let (card, m) = start(Cfg::new(Kind::Sdhc), small_image(1024));
    m.0.borrow_mut().bus_busy = true;
    assert_eq!(read1(&card, 0), Err(CardError::Link(LinkError::Busy)));
    m.0.borrow_mut().card = None;
    assert_eq!(read1(&card, 0), Err(CardError::NoCard));
    assert_eq!(
        card.write(&[pattern(1)], BlockIdx(0)),
        Err(CardError::NoCard)
    );
    // The link comes back.
    let _link: Mock = card.into_link();
}

#[test]
fn errors_display() {
    for e in [
        CardError::NoCard,
        CardError::Timeout,
        CardError::Crc,
        CardError::Rejected(0x20),
        CardError::Link(LinkError::Transfer),
    ] {
        assert!(!e.to_string().is_empty());
    }
    assert_eq!(
        CardError::Rejected(0x0D).to_string(),
        "the card refused (0x0D)"
    );
}

// --- the filesystem ----------------------------------------------------------------------------

#[test]
fn fat32_round_trip_through_embedded_sdmmc() {
    for kind in [Kind::Sdhc, Kind::V2Sdsc] {
        let (card, m) = start(Cfg::new(kind), fat32_image(40));
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7 + i / 512) as u8).collect();
        {
            let vm: VolumeManager<_, _, 4, 4, 1> = VolumeManager::new(card, FixedTime);
            let vol = vm.open_volume(VolumeIdx(0)).unwrap();
            let root = vol.open_root_dir().unwrap();
            root.make_dir_in_dir("SDTEST").unwrap();
            let dir = root.open_dir("SDTEST").unwrap();
            let f = dir
                .open_file_in_dir("DATA.BIN", Mode::ReadWriteCreateOrTruncate)
                .unwrap();
            f.write(&data).unwrap();
            f.close().unwrap();
            let f = dir.open_file_in_dir("DATA.BIN", Mode::ReadOnly).unwrap();
            let mut back = vec![0u8; 6000];
            let mut n = 0;
            while !f.is_eof() {
                n += f.read(&mut back[n..]).unwrap();
            }
            assert_eq!(&back[..n], &data[..]);
        }
        let st = m.stats();
        assert_eq!(st.violations, 0, "{st:?}");
        assert!(st.max_cmds <= 1 && st.max_blocks <= 1);
        drop(st);
        let pc = Pc::mount(&m.image());
        assert_eq!(pc.read("SDTEST/DATA.BIN"), data, "{kind:?}");
    }
}

#[test]
fn store_runs_on_the_card() {
    let (card, m) = start(Cfg::new(Kind::Sdhc), fat32_image(40));
    let cfg = StoreConfig { segment_slots: 16 };
    let (mut s, rep) =
        SdStore::open_with(card, root(1), TestRng(1), true, &mut |_| 0, cfg).unwrap();
    assert!(rep.created);
    let recs: Vec<_> = (0..8).map(rec).collect();
    s.append(&recs).unwrap();
    while s.step().unwrap() {}
    s.checkpoint().unwrap();
    let mut n = 0;
    s.read_newest(8, &mut |_| n += 1).unwrap();
    assert_eq!(n, 8);
    assert_eq!(m.stats().violations, 0);
    assert!(Pc::mount(&m.image()).list("EMBER").len() >= 2);
}

// --- random answers ----------------------------------------------------------------------------

#[test]
fn a_probe_tells_a_busy_card_from_one_that_is_gone() {
    let (card, link) = start(Cfg::new(Kind::Sdhc), fat32_image(40));
    let cfg = StoreConfig { segment_slots: 64 };
    let (mut s, _) = SdStore::open_with(card, root(1), TestRng(7), true, &mut |_| 0, cfg).unwrap();
    s.append(&[rec(1)]).unwrap();
    assert_eq!(s.probe(), Ok(()));
    // Longer than the write waits, the probe after it, and the start that follows.
    link.cfg(|c| c.busy_us = 2_000_000);
    assert!(s.append(&[rec(2)]).is_err());
    assert_eq!(s.probe(), Err(CardError::Timeout));
    let (_, e) = SdCard::init(link.clone()).unwrap_err();
    assert_ne!(e, CardError::NoCard);
    // Pulled while it was busy, and put in again: silent until it is started.
    let out = link.0.borrow_mut().card.take().unwrap();
    assert_eq!(s.probe(), Err(CardError::NoCard));
    let (_, e) = SdCard::init(link.clone()).unwrap_err();
    assert_eq!(e, CardError::NoCard);
    link.0.borrow_mut().card = Some(Card::new(Cfg::new(Kind::Sdhc), out.img));
    assert_eq!(s.probe(), Err(CardError::NoCard));
    assert!(SdCard::init(link.clone()).is_ok());
}

#[test]
fn random_answers_never_panic_or_hang() {
    for seed in 1..200u64 {
        // A card that answers with noise from the start.
        let m = Mock::new(Cfg::new(Kind::Sdhc), small_image(1024));
        m.0.borrow_mut().noise = Some(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let r = SdCard::init(m.clone());
        assert!(
            m.now_ns() <= (INIT_TIMEOUT_US + 400_000) * 1000,
            "seed {seed}"
        );
        if let Ok(card) = r {
            let _ = read1(&card, 0);
            let _ = card.write(&[pattern(1)], BlockIdx(0));
        }

        // A working card that turns to noise.
        let (card, m) = start(Cfg::new(Kind::Sdhc), small_image(1024));
        m.0.borrow_mut().noise = Some(seed | 1);
        for i in 0..4 {
            let t0 = m.now_ns();
            let _ = read1(&card, i);
            let _ = card.write(&[pattern(i as u8)], BlockIdx(i));
            // Retries and a leftover busy wait included, each pair stays bounded.
            assert!(m.now_ns() - t0 < 2_500_000_000, "seed {seed}");
        }
    }
}

#[test]
fn mock_flags_two_commands_in_one_session() {
    // The check the other tests rely on: CMD55 and CMD41 in one session count as a violation.
    let mut m = Mock::new(Cfg::new(Kind::Sdhc), small_image(1024));
    SdCard::wake(&mut m).unwrap();
    assert_eq!(m.stats().violations, 0);
    let frame = |i: u8| {
        let head = [0x40 | i, 0, 0, 0, 0];
        [0xFF, head[0], 0, 0, 0, 0, crc7(&head)]
    };
    m.session(Speed::Init400k, &mut |io| {
        io.write(&frame(55)).unwrap();
        io.read(&mut [0xFF; 4]).unwrap();
        io.write(&frame(41)).unwrap();
        io.read(&mut [0xFF; 4]).unwrap();
    })
    .unwrap();
    assert_eq!(m.stats().violations, 1);
    assert_eq!(m.stats().max_cmds, 2);
}
