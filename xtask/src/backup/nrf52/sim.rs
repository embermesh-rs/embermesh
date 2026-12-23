//! A simulated nRF52840 board for the end-to-end tests: a flash, the UF2 bootloader (drive files,
//! write filter, reset into whatever was flashed) and the `maint` device (built on `em-maint`),
//! with faults that can be injected. Nothing here touches a real board or port.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use em_maint::args::{Info, ReadArgs, RegionInfo, ShaArgs, WriteArgs};
use em_maint::frame::{Receiver, encode_response};
use em_maint::sha256::sha256;
use em_maint::{Cmd, MAX_FRAME, Region, SECTOR_LEN, Status};

use super::Station;
use super::maint::{Link, Timeouts};
use super::uf2::{self, APP_LIMIT, PAYLOAD};
use crate::backup::layout::layout;
use crate::table::Board;
use crate::{Error, Result};

/// Bytes of the simulated internal flash.
pub const FLASH_LEN: usize = 0x10_0000;
const BOND: usize = 0xD_0000;
const LFS: usize = 0xD_4000;
/// The bootloader's write filter: [0x1000, 0xEA000).
const FILTER: std::ops::Range<usize> = 0x1000..0xE_A000;

/// What the board runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The node app (or anything else that does not speak maint).
    App,
    /// The UF2 bootloader with its drive.
    Bootloader,
    /// The maint image.
    Maint,
}

/// What goes wrong with the n-th WRITE_SECTOR request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The sector is written completely, but the reply is lost.
    DropReplyAfterWrite,
    /// The sector is erased and nothing else happens; the reply is lost.
    DropReplyAfterErase,
    /// The sector is erased and half programmed; the reply is lost.
    DropReplyHalfWritten,
    /// The device answers `Verify` and leaves garbage in the sector.
    VerifyFails,
}

/// The simulated board.
pub struct Sim {
    pub board: Board,
    /// The serial the drive reports.
    pub drive_serial: String,
    /// The text of `INFO_UF2.TXT`.
    pub info_uf2: String,
    pub mode: Mode,
    pub flash: Vec<u8>,
    pub ext: Option<Vec<u8>>,
    /// What maint reports (tests change it).
    pub info: Info,
    /// The first block of the maint image: flashing it starts maint.
    maint_first: (u32, [u8; PAYLOAD]),
    /// Faults by 1-based WRITE_SECTOR request number.
    pub faults: HashMap<usize, Fault>,
    /// Every sector written: region and offset, in order (a rewrite is listed again).
    pub writes: Vec<(Region, u32)>,
    /// Every UF2 the bootloader took: the lowest and highest address it contained.
    pub flashed: Vec<(u32, u32)>,
    pub reads: usize,
    write_requests: usize,
    /// Run when the n-th READ arrives; the request then fails as if the process were killed.
    pub on_read: Option<(usize, Box<dyn FnMut() + Send>)>,
    /// Flip a bit in the first READ of the n-th request (the two reads of a region differ).
    pub corrupt_read: Option<usize>,
    /// Leave this block out of `CURRENT.UF2` (a short file).
    pub drop_current_block: Option<usize>,
    /// The second read of `CURRENT.UF2` differs.
    pub flip_second_current: bool,
    current_reads: usize,
    /// The app write is lost: no reset into the app, and the write reports an error.
    pub lose_app_write: bool,
    pub write_error: Option<String>,
    dead: bool,
    rx: Receiver,
    out: VecDeque<u8>,
}

/// The simulator shared between the station and its links.
pub type Shared = Arc<Mutex<Sim>>;

pub fn lock(s: &Shared) -> MutexGuard<'_, Sim> {
    s.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Deterministic filler, so the "flash" differs everywhere without holding anything real.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// The text of an `INFO_UF2.TXT` for `board_id`.
pub fn info_text(model: &str, board_id: &str) -> String {
    format!(
        "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0) lib/tinyusb (0.10.1)\nModel: {model}\nBoard-ID: \
         {board_id}\nSoftDevice: S140 version 6.1.1\nDate: Sep  2 2020\n"
    )
}

impl Sim {
    /// A board running its app, with data everywhere. `maint_uf2` is the maint image that the
    /// tests also put under `fw-nrf/out`.
    pub fn new(board: Board, serial: &str, maint_uf2: &[u8]) -> Shared {
        let l = layout(board);
        let base = l.file("app.bin").unwrap().addr as usize;
        let mut flash = vec![0xFFu8; FLASH_LEN];
        // SoftDevice, app, bonds and /lfs.
        flash[0x1000..base].copy_from_slice(&noise(1, base - 0x1000));
        flash[base..base + 0x5123].copy_from_slice(&noise(2, 0x5123));
        flash[BOND..BOND + 0x4000].copy_from_slice(&noise(3, 0x4000));
        flash[LFS..LFS + 0x2_0000].copy_from_slice(&noise(4, 0x2_0000));
        let has_ext = l.file("ext.bin").is_some();
        let ext = has_ext.then(|| noise(5, 0x20_0000));
        let (model, id) = match board {
            Board::Xiao => ("Seeed XIAO nRF52840 Sense", "Seeed_XIAO_nRF52840_Sense"),
            Board::HeltecT1 => ("Heltec Mesh Node T1", "Heltec_T1_nRF52840"),
            // Not seen on hardware: a Heltec id of the T1's form.
            Board::HeltecT096 => ("Heltec Mesh Node T096", "Heltec_T096_nRF52840"),
            Board::Rak3401 => ("RAK3401 WisBlock", "RAK3401_nRF52840"),
            // The stock RAK bootloader names the RAK4631 for both RAK boards.
            Board::Rak4631 => ("RAK4631 WisBlock", "RAK4631_nRF52840"),
            Board::SeeedT1000e => ("Seeed T1000-E for Meshtastic", "nRF52840-T1000-E-v1"),
            Board::Techo => ("LilyGo T-Echo", "LilyGo_T-Echo_nRF52840"),
            // The XIAO bootloader some units ship with; the OTAFIX Solar build reports its own id. Not seen
            // on hardware.
            Board::SeeedSensecapSolar => ("Seeed XIAO nRF52840", "nRF52840-SeeedXiao-v1"),
            // Heltec's T114 bootloader (0.9.0).
            Board::HeltecT114 => ("HT-n5262", "HT-n5262"),
            // The OTAFIX builds' UF2 product name and Board-ID. Not seen on hardware.
            Board::SeeedWioTrackerL1 => ("Seeed TRACKER L1", "TRACKER L1"),
            Board::RakWismeshTag => ("WisMesh Tag", "WisMesh-Tag"),
            Board::ElecrowThinkNodeM3 => ("ELECROW ThinkNode-M3", "nRF52840-ThinkNode-M3-v1"),
            Board::ElecrowThinkNodeM1 => ("ELECROW ThinkNodeM1", "nRF52840-ThinkNodeM1-v1"),
            // The stock bootloader, from a user's INFO_UF2.TXT.
            Board::LilygoTechoLite => ("Lilygo", "T-Echo-Lite-nRF52840"),
            Board::Xiao54
            | Board::Xiao54Lr2021
            | Board::XiaoEsp32s3
            | Board::Rak3112
            | Board::LilygoTdeck
            | Board::HeltecV3
            | Board::HeltecV4
            | Board::HeltecV4R8
            | Board::LilygoTbeam1w
            | Board::StationG2
            | Board::LilygoTbeamSupreme => {
                unreachable!("not an nRF52840 board")
            }
        };
        let mut id_bytes = [0u8; 8];
        for (i, b) in id_bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&serial[i * 2..i * 2 + 2], 16).unwrap();
        }
        let mut info = Info::new(0, id_bytes, [0; 3], "sim board")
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
        if has_ext {
            info = info.with_region(RegionInfo {
                region: Region::Ext,
                base: 0,
                len: 0x20_0000,
            });
        }
        let first = uf2::parse(maint_uf2).unwrap().remove(0);
        Arc::new(Mutex::new(Sim {
            board,
            drive_serial: serial.to_owned(),
            info_uf2: info_text(model, id),
            mode: Mode::App,
            flash,
            ext,
            info,
            maint_first: (first.addr, first.data),
            faults: HashMap::new(),
            writes: Vec::new(),
            flashed: Vec::new(),
            reads: 0,
            write_requests: 0,
            on_read: None,
            corrupt_read: None,
            drop_current_block: None,
            flip_second_current: false,
            current_reads: 0,
            lose_app_write: false,
            write_error: None,
            dead: false,
            rx: Receiver::new(),
            out: VecDeque::new(),
        }))
    }

    /// The app area as the board holds it.
    pub fn app(&self) -> Vec<u8> {
        let base = layout(self.board).file("app.bin").unwrap().addr as usize;
        self.flash[base..APP_LIMIT as usize].to_vec()
    }

    /// The bootloader's `CURRENT.UF2`.
    fn current(&mut self) -> Vec<u8> {
        self.current_reads += 1;
        let flip = self.flip_second_current && self.current_reads.is_multiple_of(2);
        let skip = self.drop_current_block;
        let blocks: Vec<(u32, [u8; PAYLOAD])> = FILTER
            .step_by(PAYLOAD)
            .filter(|a| Some(*a) != skip)
            .map(|a| {
                let mut d = [0u8; PAYLOAD];
                d.copy_from_slice(&self.flash[a..a + PAYLOAD]);
                if flip && a == 0x1000 {
                    d[0] ^= 1;
                }
                (a as u32, d)
            })
            .collect();
        uf2::encode(&blocks, 0x239A_0029)
    }

    /// The bootloader takes a UF2: it erases the pages it writes and drops blocks outside its
    /// write filter, then resets into what it wrote.
    pub fn take_uf2(&mut self, bytes: &[u8]) -> Result<()> {
        let blocks = uf2::parse(bytes)?;
        let lo = blocks.iter().map(|b| b.addr).min().unwrap_or(0);
        let hi = blocks
            .iter()
            .map(|b| b.addr + PAYLOAD as u32)
            .max()
            .unwrap_or(0);
        self.flashed.push((lo, hi));
        let mut erased = std::collections::BTreeSet::new();
        for b in &blocks {
            let a = b.addr as usize;
            if !FILTER.contains(&a) {
                continue;
            }
            let page = a & !(SECTOR_LEN - 1);
            if erased.insert(page) {
                self.flash[page..page + SECTOR_LEN].fill(0xFF);
            }
            self.flash[a..a + PAYLOAD].copy_from_slice(&b.data);
        }
        let is_maint = blocks
            .iter()
            .find(|b| b.addr == self.maint_first.0)
            .is_some_and(|b| b.data == self.maint_first.1);
        self.mode = if is_maint { Mode::Maint } else { Mode::App };
        Ok(())
    }

    fn region(&mut self, r: Region) -> Option<&mut [u8]> {
        match r {
            Region::Bond => Some(&mut self.flash[BOND..BOND + 0x4000]),
            Region::Lfs => Some(&mut self.flash[LFS..LFS + 0x2_0000]),
            Region::Ext => self.ext.as_deref_mut(),
        }
    }

    fn reply(&mut self, status: Status, seq: u8, payload: &[u8]) {
        let mut out = vec![0u8; MAX_FRAME];
        let n = encode_response(&mut out, status, seq, payload).unwrap();
        self.out.extend(&out[..n]);
    }

    /// Handles one request frame the way the device does. `Err`: the process was "killed".
    fn handle(&mut self, cmd: Cmd, seq: u8, payload: &[u8]) -> std::result::Result<(), String> {
        match cmd {
            Cmd::Info => {
                let mut b = [0u8; Info::MAX_LEN];
                let n = self.info.encode(&mut b).unwrap();
                self.reply(Status::Ok, seq, &b[..n]);
            }
            Cmd::Read => {
                let Ok(a) = ReadArgs::decode(payload) else {
                    self.reply(Status::BadArgs, seq, &[]);
                    return Ok(());
                };
                self.reads += 1;
                if let Some((n, f)) = self.on_read.as_mut()
                    && *n == self.reads
                {
                    f();
                    self.dead = true;
                    return Err("interrupted".into());
                }
                let corrupt = self.corrupt_read == Some(self.reads);
                let Some(r) = self.region(a.region) else {
                    self.reply(Status::BadRegion, seq, &[]);
                    return Ok(());
                };
                let (o, l) = (a.offset as usize, usize::from(a.len));
                if o + l > r.len() {
                    self.reply(Status::Range, seq, &[]);
                    return Ok(());
                }
                let mut data = r[o..o + l].to_vec();
                if corrupt {
                    data[0] ^= 1;
                }
                self.reply(Status::Ok, seq, &data);
            }
            Cmd::WriteSector => {
                let Ok((a, data)) = WriteArgs::decode(payload) else {
                    self.reply(Status::BadArgs, seq, &[]);
                    return Ok(());
                };
                if self.info.flags & em_maint::args::FLAG_WRITE_DISABLED != 0 {
                    self.reply(Status::Flash, seq, &[]);
                    return Ok(());
                }
                self.write_requests += 1;
                let fault = self.faults.get(&self.write_requests).copied();
                let o = a.offset as usize;
                if !o.is_multiple_of(SECTOR_LEN) {
                    self.reply(Status::Align, seq, &[]);
                    return Ok(());
                }
                let Some(r) = self.region(a.region) else {
                    self.reply(Status::BadRegion, seq, &[]);
                    return Ok(());
                };
                if o + SECTOR_LEN > r.len() {
                    self.reply(Status::Range, seq, &[]);
                    return Ok(());
                }
                match fault {
                    None => r[o..o + SECTOR_LEN].copy_from_slice(data),
                    Some(Fault::DropReplyAfterWrite) => {
                        r[o..o + SECTOR_LEN].copy_from_slice(data);
                    }
                    Some(Fault::DropReplyAfterErase) => r[o..o + SECTOR_LEN].fill(0xFF),
                    Some(Fault::DropReplyHalfWritten) => {
                        r[o..o + SECTOR_LEN].fill(0xFF);
                        r[o..o + SECTOR_LEN / 2].copy_from_slice(&data[..SECTOR_LEN / 2]);
                    }
                    Some(Fault::VerifyFails) => r[o..o + SECTOR_LEN].fill(0xA5),
                }
                self.writes.push((a.region, a.offset));
                match fault {
                    None => self.reply(Status::Ok, seq, &[]),
                    Some(Fault::VerifyFails) => self.reply(Status::Verify, seq, &[]),
                    Some(_) => {} // no reply
                }
            }
            Cmd::Sha256 => {
                let Ok(a) = ShaArgs::decode(payload) else {
                    self.reply(Status::BadArgs, seq, &[]);
                    return Ok(());
                };
                let Some(r) = self.region(a.region) else {
                    self.reply(Status::BadRegion, seq, &[]);
                    return Ok(());
                };
                let (o, l) = (a.offset as usize, a.len as usize);
                if o.checked_add(l).is_none_or(|e| e > r.len()) {
                    self.reply(Status::Range, seq, &[]);
                    return Ok(());
                }
                let d = sha256(&r[o..o + l]);
                self.reply(Status::Ok, seq, &d);
            }
            Cmd::ToBootloader => {
                self.reply(Status::Ok, seq, &[]);
                self.mode = Mode::Bootloader;
            }
        }
        Ok(())
    }
}

/// The maint port of the simulated board.
pub struct SimLink(pub Shared);

impl Link for SimLink {
    fn send(&mut self, data: &[u8]) -> Result<()> {
        let mut s = lock(&self.0);
        if s.dead {
            return Err(Error::from("the process was interrupted"));
        }
        if s.mode != Mode::Maint {
            return Ok(()); // the app does not speak maint
        }
        let mut left = data;
        while !left.is_empty() {
            let took = s.rx.push(left);
            left = &left[took..];
            let mut reqs = Vec::new();
            while let Some(r) = s.rx.next_request() {
                if let Ok(r) = r {
                    reqs.push((r.cmd, r.seq, r.payload.to_vec()));
                }
            }
            for (cmd, seq, payload) in reqs {
                s.handle(cmd, seq, &payload).map_err(Error::from)?;
            }
            if took == 0 {
                break;
            }
        }
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8], _wait: Duration) -> Result<usize> {
        let n = {
            let mut s = lock(&self.0);
            let n = buf.len().min(s.out.len());
            for b in buf.iter_mut().take(n) {
                *b = s.out.pop_front().unwrap();
            }
            n
        };
        if n == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(n)
    }
}

/// The station of the simulated board.
pub struct SimStation(pub Shared);

impl Station for SimStation {
    fn timeouts(&self) -> Timeouts {
        Timeouts {
            reply: Duration::from_millis(40),
            write: Duration::from_millis(40),
            ext_sha: Duration::from_millis(400),
            tries: 3,
            gap: Duration::from_millis(5),
        }
    }

    fn drive_present(&mut self) -> bool {
        lock(&self.0).mode == Mode::Bootloader
    }

    fn touch(&mut self) -> Result<()> {
        let mut s = lock(&self.0);
        s.mode = Mode::Bootloader;
        s.rx.clear();
        s.out.clear();
        Ok(())
    }

    fn wait_drive(&mut self) -> Result<()> {
        if lock(&self.0).mode == Mode::Bootloader {
            Ok(())
        } else {
            Err(Error::from("timed out waiting for the UF2 drive"))
        }
    }

    fn drive_serial(&mut self) -> Result<String> {
        Ok(lock(&self.0).drive_serial.clone())
    }

    fn read_drive_file(&mut self, name: &str) -> Result<Vec<u8>> {
        let mut s = lock(&self.0);
        match name {
            "INFO_UF2.TXT" => Ok(s.info_uf2.clone().into_bytes()),
            "CURRENT.UF2" => Ok(s.current()),
            _ => Err(Error::from("no such file on the drive")),
        }
    }

    fn flash_uf2(&mut self, uf2: &[u8]) -> Result<()> {
        let mut s = lock(&self.0);
        if s.mode != Mode::Bootloader {
            return Err(Error::from("the UF2 drive is not there"));
        }
        s.rx.clear();
        s.out.clear();
        s.dead = false;
        s.take_uf2(uf2)?;
        if s.lose_app_write && s.mode == Mode::App {
            // The write failed as the drive went away, and the board never restarted.
            s.mode = Mode::Bootloader;
            s.write_error = Some("the drive went away".into());
        }
        Ok(())
    }

    fn last_write_error(&mut self) -> Option<String> {
        lock(&self.0).write_error.take()
    }

    fn open_maint(&mut self) -> Result<Box<dyn Link>> {
        if lock(&self.0).mode == Mode::Maint {
            Ok(Box::new(SimLink(self.0.clone())))
        } else {
            Err(Error::from("timed out waiting for the maint port"))
        }
    }

    fn wait_app(&mut self) -> bool {
        lock(&self.0).mode == Mode::App
    }
}
