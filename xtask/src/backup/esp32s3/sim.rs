//! A simulated ESP32-S3 board for the end-to-end tests: a flash behind the [`EspTool`] operations,
//! with the same window checks as the real tool and faults that can be injected. Nothing here
//! touches a real board or port.

use std::cell::{RefCell, RefMut};
use std::fs;
use std::path::{Path, PathBuf};

use super::espflash::{
    ChipInfo, EspTool, check_blank_window, check_erase_window, check_in_flash,
    check_otadata_window, flash_size_arg,
};
use crate::backup::layout::{ESP32S3, Layout};
use crate::backup::manifest::MANIFEST;
use crate::{Error, Result};

/// One operation the backend asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    BoardInfo,
    Read(u32, u32),
    Write(u32, u32),
    EraseFlash,
    EraseRegion(u32, u32),
    EraseOtadata(u32, u32),
    EraseBlank(u32, u32),
    FlashElf,
    Reset,
}

/// The state of the simulated board.
pub struct State {
    pub layout: &'static Layout,
    /// What `board-info` reports.
    pub info: ChipInfo,
    pub flash: Vec<u8>,
    /// Every call, in order, with whether the watched directory held a manifest at that moment.
    pub calls: Vec<(Call, bool)>,
    /// The directory whose manifest is looked for at each call.
    pub watch: Option<PathBuf>,
    /// Flip a byte in the data of this read (1-based).
    pub flip_read: Option<usize>,
    /// A write or erase that covers this address fails, and changes nothing.
    pub fail_write_at: Option<u32>,
    /// Writes land with one byte wrong.
    pub corrupt_writes: bool,
    /// `board-info` fails.
    pub info_fails: bool,
    /// `espflash flash` fails.
    pub flash_fails: bool,
    /// The reset fails.
    pub reset_fails: bool,
    /// The board is behind a USB-UART bridge: a refused board is reset (writing nothing).
    pub uart: bool,
    /// The otadata erase fails (and erases nothing).
    pub otadata_erase_fails: bool,
    /// The otadata erase reports success and erases nothing.
    pub otadata_erase_noop: bool,
    /// Run when the n-th read arrives; the read then fails as if the process were killed.
    pub on_read: Option<(usize, Box<dyn FnMut()>)>,
    reads: usize,
}

/// The simulated board.
pub struct SimEsp(RefCell<State>);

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

impl SimEsp {
    /// An ESP32-S3 with `layout`'s flash, the given MAC, and data in the app, bond and `/lfs`
    /// areas (the rest erased).
    pub fn new(layout: &'static Layout, mac: [u8; 6], seed: u64) -> SimEsp {
        let size = layout.file("full.bin").unwrap().size.unwrap() as usize;
        let mut flash = vec![0xFFu8; size];
        flash[..0x20_0000].copy_from_slice(&noise(seed, 0x20_0000));
        for (i, name) in ["bond.bin", "lfs.bin"].into_iter().enumerate() {
            let f = layout.file(name).unwrap();
            let (a, n) = (f.addr as usize, f.size.unwrap() as usize);
            flash[a..a + n].copy_from_slice(&noise(seed + 1 + i as u64, n));
        }
        SimEsp(RefCell::new(State {
            layout,
            info: ChipInfo {
                chip: ESP32S3.to_owned(),
                mac,
                flash_size: size as u32,
                psram: None,
            },
            flash,
            calls: Vec::new(),
            watch: None,
            flip_read: None,
            fail_write_at: None,
            corrupt_writes: false,
            info_fails: false,
            flash_fails: false,
            reset_fails: false,
            uart: false,
            otadata_erase_fails: false,
            otadata_erase_noop: false,
            on_read: None,
            reads: 0,
        }))
    }

    pub fn state(&self) -> RefMut<'_, State> {
        self.0.borrow_mut()
    }

    /// The calls, without the manifest flags.
    pub fn calls(&self) -> Vec<Call> {
        self.0.borrow().calls.iter().map(|(c, _)| *c).collect()
    }

    fn log(&self, call: Call) {
        let mut s = self.0.borrow_mut();
        let crc = s.watch.as_ref().is_some_and(|d| d.join(MANIFEST).exists());
        s.calls.push((call, crc));
    }
}

impl EspTool for SimEsp {
    fn board_info(&self) -> Result<ChipInfo> {
        self.log(Call::BoardInfo);
        let s = self.0.borrow();
        if s.info_fails {
            return Err(Error::from("espflash board-info: no answer"));
        }
        Ok(s.info.clone())
    }

    fn read_flash(&self, addr: u32, len: u32, out: &Path) -> Result<()> {
        self.log(Call::Read(addr, len));
        let hook = {
            let mut s = self.0.borrow_mut();
            check_in_flash(s.layout, addr, len)?;
            s.reads += 1;
            let n = s.reads;
            match s.on_read.take() {
                Some((at, f)) if at == n => Some(f),
                other => {
                    s.on_read = other;
                    None
                }
            }
        };
        if let Some(mut f) = hook {
            f();
            return Err(Error::from("espflash read-flash: killed"));
        }
        let s = self.0.borrow();
        let mut data = s.flash[addr as usize..(addr + len) as usize].to_vec();
        if s.flip_read == Some(s.reads) {
            data[len as usize / 2] ^= 0x10;
        }
        if out.exists() {
            return Err(Error::from("output exists"));
        }
        fs::write(out, data)?;
        Ok(())
    }

    fn write_bin(&self, addr: u32, file: &Path) -> Result<()> {
        let data = fs::read(file)?;
        let len = u32::try_from(data.len()).unwrap();
        self.log(Call::Write(addr, len));
        let mut s = self.0.borrow_mut();
        check_in_flash(s.layout, addr, len)?;
        if s.fail_write_at
            .is_some_and(|at| at >= addr && at < addr + len)
        {
            return Err(Error::from(
                "espflash write-bin: Timeout while running FlashDeflData",
            ));
        }
        let corrupt = s.corrupt_writes;
        let dst = &mut s.flash[addr as usize..(addr + len) as usize];
        dst.copy_from_slice(&data);
        if corrupt {
            dst[0] ^= 0x01;
        }
        Ok(())
    }

    fn erase_flash(&self) -> Result<()> {
        self.log(Call::EraseFlash);
        self.0.borrow_mut().flash.fill(0xFF);
        Ok(())
    }

    fn erase_region(&self, addr: u32, len: u32) -> Result<()> {
        self.log(Call::EraseRegion(addr, len));
        let mut s = self.0.borrow_mut();
        check_erase_window(s.layout, addr, len)?;
        s.flash[addr as usize..(addr + len) as usize].fill(0xFF);
        Ok(())
    }

    fn erase_otadata(&self, addr: u32, len: u32) -> Result<()> {
        self.log(Call::EraseOtadata(addr, len));
        let mut s = self.0.borrow_mut();
        check_otadata_window(s.layout, addr, len)?;
        if s.otadata_erase_fails {
            return Err(Error::from("espflash erase-region: failed"));
        }
        if !s.otadata_erase_noop {
            s.flash[addr as usize..(addr + len) as usize].fill(0xFF);
        }
        Ok(())
    }

    fn erase_blank(&self, addr: u32, len: u32) -> Result<()> {
        self.log(Call::EraseBlank(addr, len));
        let mut s = self.0.borrow_mut();
        check_blank_window(s.layout, addr, len)?;
        if s.fail_write_at
            .is_some_and(|at| at >= addr && at < addr + len)
        {
            return Err(Error::from("espflash erase-region: failed"));
        }
        s.flash[addr as usize..(addr + len) as usize].fill(0xFF);
        Ok(())
    }

    fn flash_elf(&self, _elf: &Path, _table: &Path, flash_size: &str) -> Result<()> {
        self.log(Call::FlashElf);
        let s = self.0.borrow();
        if s.flash_fails {
            return Err(Error::from("espflash flash: failed"));
        }
        if flash_size != flash_size_arg(s.layout)? {
            return Err(Error::from("wrong flash size"));
        }
        Ok(())
    }

    fn reset_refused(&self) -> Result<bool> {
        if !self.0.borrow().uart {
            return Ok(false);
        }
        self.hard_reset().map(|()| true)
    }

    fn hard_reset(&self) -> Result<()> {
        self.log(Call::Reset);
        if self.0.borrow().reset_fails {
            return Err(Error::from("espflash reset: failed"));
        }
        Ok(())
    }
}
