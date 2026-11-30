//! The request handler of the `maint` tool image: what each command does to a [`Flash`], with
//! every offset and length checked against the region before any byte is read or written.
//!
//! The regions are fixed when [`Maint`] is built (from the [`Info`] it will report) and are
//! never derived from a request. A request can name a region and an offset inside it, nothing
//! else, so it cannot reach the UICR, the app, the SoftDevice or the bootloader.

use em_maint::args::{ArgError, FLAG_WRITE_DISABLED, Info, ReadArgs, ShaArgs, WriteArgs};
use em_maint::frame::seal;
use em_maint::sha256::Sha256;
use em_maint::{
    Cmd, HEADER_LEN, MAX_DATA, MAX_FRAME, RESPONSE_MAGIC, Region, Request, SECTOR_LEN, Status,
};

/// Bytes compared or hashed per step (stack use).
const STEP: usize = 256;

/// A flash read, erase or program failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoError;

/// The flash behind the regions. Offsets are relative to the region; [`Maint`] has already
/// checked them against its length, and an implementation may rely on that.
pub trait Flash {
    /// Reads `buf.len()` bytes at `offset`.
    ///
    /// # Errors
    ///
    /// [`IoError`] if the flash fails.
    fn read(&mut self, region: Region, offset: u32, buf: &mut [u8]) -> Result<(), IoError>;

    /// Erases the 4096-byte sector at `offset` (a multiple of 4096).
    ///
    /// # Errors
    ///
    /// [`IoError`] if the flash fails.
    fn erase_sector(&mut self, region: Region, offset: u32) -> Result<(), IoError>;

    /// Programs `data` (at most 4096 bytes, a multiple of 4) at `offset` into erased flash.
    ///
    /// # Errors
    ///
    /// [`IoError`] if the flash fails.
    fn program(&mut self, region: Region, offset: u32, data: &[u8]) -> Result<(), IoError>;

    /// Overwrites any buffer of the flash driver that held data (before a reset).
    fn scrub(&mut self) {}
}

/// What the caller does after sending the reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum After {
    /// Nothing.
    Nothing,
    /// Reset into the bootloader (the UF2 drive).
    Bootloader,
}

/// The handler: a flash and the regions on offer.
#[derive(Debug)]
pub struct Maint<F> {
    flash: F,
    info: Info,
}

impl<F: Flash> Maint<F> {
    /// A handler over `flash`, offering the regions `info` lists.
    pub fn new(flash: F, info: Info) -> Self {
        Self { flash, info }
    }

    /// The flash (for tests).
    pub fn flash(&self) -> &F {
        &self.flash
    }

    /// The flash, to scrub it before a reset.
    pub fn flash_mut(&mut self) -> &mut F {
        &mut self.flash
    }

    /// The reply to a frame that was valid but not a known command.
    pub fn refuse(seq: u8, status: Status, out: &mut [u8]) -> usize {
        seal(out, RESPONSE_MAGIC, status.code(), seq, 0).unwrap_or(0)
    }

    /// Handles one request and writes the reply frame into `out` (at least
    /// [`MAX_FRAME`] bytes); returns its length and what to do after sending it.
    pub fn handle(&mut self, req: &Request<'_>, out: &mut [u8]) -> (usize, After) {
        if out.len() < MAX_FRAME {
            return (0, After::Nothing);
        }
        let mut after = After::Nothing;
        let result = match req.cmd {
            Cmd::Info => self.info(req.payload, out),
            Cmd::Read => self.read(req.payload, out),
            Cmd::WriteSector => self.write_sector(req.payload),
            Cmd::Sha256 => self.sha256(req.payload, out),
            Cmd::ToBootloader => {
                if req.payload.is_empty() {
                    after = After::Bootloader;
                    Ok(0)
                } else {
                    Err(Status::BadArgs)
                }
            }
        };
        match result {
            Ok(n) => (
                seal(out, RESPONSE_MAGIC, Status::Ok.code(), req.seq, n).unwrap_or(0),
                after,
            ),
            Err(status) => (Self::refuse(req.seq, status, out), After::Nothing),
        }
    }

    /// The length of `region`, if it is on offer.
    fn len_of(&self, region: Region) -> Result<u32, Status> {
        self.info
            .region(region)
            .map(|r| r.len)
            .ok_or(Status::BadRegion)
    }

    fn info(&self, payload: &[u8], out: &mut [u8]) -> Result<usize, Status> {
        if !payload.is_empty() {
            return Err(Status::BadArgs);
        }
        self.info
            .encode(&mut out[HEADER_LEN..])
            .ok_or(Status::BadArgs)
    }

    fn read(&mut self, payload: &[u8], out: &mut [u8]) -> Result<usize, Status> {
        let a = ReadArgs::decode(payload).map_err(arg_status)?;
        let region_len = self.len_of(a.region)?;
        let len = usize::from(a.len);
        if len > MAX_DATA {
            return Err(Status::BadArgs);
        }
        in_range(a.offset, len, region_len)?;
        self.flash
            .read(a.region, a.offset, &mut out[HEADER_LEN..HEADER_LEN + len])
            .map_err(|_| Status::Flash)?;
        Ok(len)
    }

    fn write_sector(&mut self, payload: &[u8]) -> Result<usize, Status> {
        let (a, data) = WriteArgs::decode(payload).map_err(arg_status)?;
        let region_len = self.len_of(a.region)?;
        if !(a.offset as usize).is_multiple_of(SECTOR_LEN) {
            return Err(Status::Align);
        }
        in_range(a.offset, SECTOR_LEN, region_len)?;
        // The running watchdog cannot cover an erase: refuse before touching the flash.
        if self.info.flags & FLAG_WRITE_DISABLED != 0 {
            return Err(Status::Flash);
        }
        self.flash
            .erase_sector(a.region, a.offset)
            .map_err(|_| Status::Flash)?;
        self.flash
            .program(a.region, a.offset, data)
            .map_err(|_| Status::Flash)?;
        // Read it back and compare, in small steps.
        let mut back = [0u8; STEP];
        for (i, want) in data.chunks(STEP).enumerate() {
            let got = &mut back[..want.len()];
            self.flash
                .read(a.region, a.offset + (i * STEP) as u32, got)
                .map_err(|_| Status::Flash)?;
            if got != want {
                return Err(Status::Verify);
            }
        }
        Ok(0)
    }

    fn sha256(&mut self, payload: &[u8], out: &mut [u8]) -> Result<usize, Status> {
        let a = ShaArgs::decode(payload).map_err(arg_status)?;
        let region_len = self.len_of(a.region)?;
        in_range(a.offset, a.len as usize, region_len)?;
        let mut hash = Sha256::new();
        let mut buf = [0u8; STEP];
        let mut at = a.offset;
        let mut left = a.len as usize;
        while left > 0 {
            let n = left.min(STEP);
            self.flash
                .read(a.region, at, &mut buf[..n])
                .map_err(|_| Status::Flash)?;
            hash.update(&buf[..n]);
            at += n as u32;
            left -= n;
        }
        out[HEADER_LEN..HEADER_LEN + 32].copy_from_slice(&hash.finalize());
        Ok(32)
    }
}

fn arg_status(e: ArgError) -> Status {
    match e {
        ArgError::BadLength => Status::BadArgs,
        ArgError::BadRegion => Status::BadRegion,
    }
}

/// `offset..offset + len` lies inside a region of `region_len` bytes (no overflow).
fn in_range(offset: u32, len: usize, region_len: u32) -> Result<(), Status> {
    let end = u64::from(offset) + len as u64;
    if end > u64::from(region_len) {
        Err(Status::Range)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use em_maint::args::RegionInfo;
    use em_maint::frame::{decode_response, encode_request};
    use em_maint::sha256::sha256;

    use super::*;

    const BOND: u32 = 0x4000;
    const LFS: u32 = 0x2_0000;
    const EXT: u32 = 0x4000;
    /// Canary bytes around and between the windows.
    const GAP: usize = 0x1000;

    /// A flash with NOR semantics (programming only clears bits) over three windows with
    /// canaries between them. Any access outside a window panics, so a handler that lets a
    /// request through fails the test.
    #[derive(Debug)]
    struct Mock {
        mem: Vec<u8>,
        base: [usize; 3],
        len: [u32; 3],
        fail_erase: bool,
        fail_program: bool,
        fail_read: bool,
        /// Programs write this instead of the data (a flash that does not take it).
        corrupt: bool,
        erases: u32,
        programs: u32,
    }

    impl Mock {
        fn new(with_ext: bool) -> Self {
            let lens = [BOND, LFS, if with_ext { EXT } else { 0 }];
            let mut base = [0; 3];
            let mut at = GAP;
            for i in 0..3 {
                base[i] = at;
                at += lens[i] as usize + GAP;
            }
            let mut mem = std::vec![0xC5u8; at];
            for i in 0..3 {
                for (k, b) in mem[base[i]..base[i] + lens[i] as usize]
                    .iter_mut()
                    .enumerate()
                {
                    *b = (k as u8).wrapping_mul(31).wrapping_add(i as u8);
                }
            }
            Self {
                mem,
                base,
                len: lens,
                fail_erase: false,
                fail_program: false,
                fail_read: false,
                corrupt: false,
                erases: 0,
                programs: 0,
            }
        }

        fn span(&self, r: Region, off: u32, len: usize) -> std::ops::Range<usize> {
            let i = r.index();
            assert!(
                u64::from(off) + len as u64 <= u64::from(self.len[i]),
                "access outside {r}: {off:#x}+{len:#x}"
            );
            let s = self.base[i] + off as usize;
            s..s + len
        }

        fn window(&self, r: Region) -> &[u8] {
            let i = r.index();
            &self.mem[self.base[i]..self.base[i] + self.len[i] as usize]
        }

        fn info(&self) -> Info {
            let mut info = Info::new(0, [1; 8], [0x85, 0x60, 0x15], "mock");
            for (r, base) in [
                (Region::Bond, 0xD_0000),
                (Region::Lfs, 0xD_4000),
                (Region::Ext, 0),
            ] {
                if self.len[r.index()] > 0 {
                    info = info.with_region(RegionInfo {
                        region: r,
                        base,
                        len: self.len[r.index()],
                    });
                }
            }
            info
        }
    }

    impl Flash for Mock {
        fn read(&mut self, r: Region, off: u32, buf: &mut [u8]) -> Result<(), IoError> {
            let s = self.span(r, off, buf.len());
            if self.fail_read {
                return Err(IoError);
            }
            buf.copy_from_slice(&self.mem[s]);
            Ok(())
        }

        fn erase_sector(&mut self, r: Region, off: u32) -> Result<(), IoError> {
            assert_eq!(off as usize % SECTOR_LEN, 0, "unaligned erase");
            let s = self.span(r, off, SECTOR_LEN);
            if self.fail_erase {
                return Err(IoError);
            }
            self.erases += 1;
            self.mem[s].fill(0xFF);
            Ok(())
        }

        fn program(&mut self, r: Region, off: u32, data: &[u8]) -> Result<(), IoError> {
            assert!(
                data.len() <= SECTOR_LEN && data.len().is_multiple_of(4) && off.is_multiple_of(4)
            );
            let s = self.span(r, off, data.len());
            if self.fail_program {
                return Err(IoError);
            }
            self.programs += 1;
            for (m, d) in self.mem[s].iter_mut().zip(data) {
                *m &= if self.corrupt { !*d } else { *d };
            }
            Ok(())
        }
    }

    fn call(m: &mut Maint<Mock>, cmd: Cmd, payload: &[u8]) -> (Status, Vec<u8>, After) {
        let mut frame = std::vec![0u8; MAX_FRAME];
        let n = encode_request(&mut frame, cmd, 7, payload).unwrap();
        let (req, _) = em_maint::frame::decode_request(&frame[..n]).unwrap();
        let mut out = std::vec![0u8; MAX_FRAME];
        let (len, after) = m.handle(&req, &mut out);
        let (resp, used) = decode_response(&out[..len]).unwrap();
        assert_eq!((resp.seq, used), (7, len));
        (resp.status, resp.payload.to_vec(), after)
    }

    fn maint(with_ext: bool) -> Maint<Mock> {
        let f = Mock::new(with_ext);
        let info = f.info();
        Maint::new(f, info)
    }

    fn read_payload(r: Region, offset: u32, len: u16) -> [u8; 7] {
        ReadArgs {
            region: r,
            offset,
            len,
        }
        .encode()
    }

    fn write_payload(r: Region, offset: u32, data: &[u8]) -> Vec<u8> {
        let mut p = WriteArgs { region: r, offset }.encode().to_vec();
        p.extend_from_slice(data);
        p
    }

    #[test]
    fn info_lists_the_regions_on_offer() {
        let mut m = maint(true);
        let (s, p, _) = call(&mut m, Cmd::Info, &[]);
        assert_eq!(s, Status::Ok);
        let info = Info::decode(&p).unwrap();
        assert_eq!(info.board(), "mock");
        assert_eq!(info.regions().count(), 3);
        assert_eq!(info.region(Region::Bond).unwrap().base, 0xD_0000);
        let mut m = maint(false);
        let (_, p, _) = call(&mut m, Cmd::Info, &[]);
        assert!(Info::decode(&p).unwrap().region(Region::Ext).is_none());
        assert_eq!(call(&mut m, Cmd::Info, &[1]).0, Status::BadArgs);
    }

    #[test]
    fn read_returns_the_region_bytes() {
        let mut m = maint(true);
        for r in Region::ALL.iter().copied() {
            let want = m.flash().window(r)[100..100 + 300].to_vec();
            let (s, p, _) = call(&mut m, Cmd::Read, &read_payload(r, 100, 300));
            assert_eq!((s, p), (Status::Ok, want));
        }
    }

    #[test]
    fn read_edges() {
        let mut m = maint(true);
        // Empty read at the end, and the last byte.
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Bond, BOND, 0)).0,
            Status::Ok
        );
        let (s, p, _) = call(&mut m, Cmd::Read, &read_payload(Region::Bond, BOND - 1, 1));
        assert_eq!((s, p.len()), (Status::Ok, 1));
        // One past the end, a start past the end, a wrapping sum.
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Bond, BOND - 1, 2)).0,
            Status::Range
        );
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Bond, BOND + 1, 0)).0,
            Status::Range
        );
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Lfs, u32::MAX, 16)).0,
            Status::Range
        );
        // A full-size read, and one byte more.
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Lfs, 0, 4096))
                .1
                .len(),
            4096
        );
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Lfs, 0, 4097)).0,
            Status::BadArgs
        );
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Lfs, 0, u16::MAX)).0,
            Status::BadArgs
        );
    }

    #[test]
    fn bad_regions_and_payloads_are_refused() {
        let mut m = maint(false);
        // Ext is not on offer on this mock; 0 and 9 do not exist.
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Ext, 0, 4)).0,
            Status::BadRegion
        );
        let mut p = read_payload(Region::Bond, 0, 4);
        p[0] = 9;
        assert_eq!(call(&mut m, Cmd::Read, &p).0, Status::BadRegion);
        p[0] = 0;
        assert_eq!(call(&mut m, Cmd::Read, &p).0, Status::BadRegion);
        assert_eq!(call(&mut m, Cmd::Read, &p[..6]).0, Status::BadArgs);
        assert_eq!(call(&mut m, Cmd::Read, &[]).0, Status::BadArgs);
        assert_eq!(call(&mut m, Cmd::WriteSector, &[]).0, Status::BadArgs);
        assert_eq!(call(&mut m, Cmd::Sha256, &[1, 2, 3]).0, Status::BadArgs);
        let w = write_payload(Region::Ext, 0, &[0; SECTOR_LEN]);
        assert_eq!(call(&mut m, Cmd::WriteSector, &w).0, Status::BadRegion);
        assert_eq!(m.flash().erases, 0);
    }

    #[test]
    fn write_sector_erases_programs_and_verifies() {
        let mut m = maint(true);
        let data: Vec<u8> = (0..SECTOR_LEN).map(|i| (i * 13) as u8).collect();
        for (r, off) in [
            (Region::Bond, 0x1000),
            (Region::Lfs, 0x1F000),
            (Region::Ext, 0x3000),
        ] {
            let (s, p, _) = call(&mut m, Cmd::WriteSector, &write_payload(r, off, &data));
            assert_eq!((s, p.len()), (Status::Ok, 0), "{r}");
            assert_eq!(
                &m.flash().window(r)[off as usize..off as usize + SECTOR_LEN],
                &data[..]
            );
        }
        assert_eq!((m.flash().erases, m.flash().programs), (3, 3));
        // The neighbouring sectors are untouched.
        let want = Mock::new(true);
        assert_eq!(
            m.flash().window(Region::Bond)[..0x1000],
            want.window(Region::Bond)[..0x1000]
        );
        assert_eq!(
            m.flash().window(Region::Bond)[0x2000..],
            want.window(Region::Bond)[0x2000..]
        );
        // The canaries around the windows are untouched.
        assert!(m.flash().mem[..GAP].iter().all(|&b| b == 0xC5));
    }

    #[test]
    fn write_sector_refuses_misaligned_and_out_of_range_before_touching_flash() {
        let mut m = maint(true);
        let data = [0x11u8; SECTOR_LEN];
        for off in [1u32, 4, 0xFFF, 0x1001] {
            let p = write_payload(Region::Lfs, off, &data);
            assert_eq!(
                call(&mut m, Cmd::WriteSector, &p).0,
                Status::Align,
                "{off:#x}"
            );
        }
        // First sector past the end, far past the end, and a wrapping offset.
        for off in [LFS, LFS + 0x1000, 0xFFFF_F000, 0x8000_0000] {
            let p = write_payload(Region::Lfs, off, &data);
            assert_eq!(
                call(&mut m, Cmd::WriteSector, &p).0,
                Status::Range,
                "{off:#x}"
            );
        }
        // Not exactly one sector of data.
        // (A longer payload is already refused by the frame layer.)
        for n in [0usize, 4, SECTOR_LEN - 4, SECTOR_LEN - 1] {
            let p = write_payload(Region::Lfs, 0, &std::vec![0u8; n]);
            assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::BadArgs, "{n}");
        }
        assert_eq!((m.flash().erases, m.flash().programs), (0, 0));
        // The last sector is fine.
        let p = write_payload(Region::Lfs, LFS - 0x1000, &data);
        assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::Ok);
    }

    #[test]
    fn write_sector_is_refused_when_the_watchdog_cannot_cover_an_erase() {
        let f = Mock::new(true);
        let mut flagged = f.info().with_wdt_ms(100);
        flagged.flags |= FLAG_WRITE_DISABLED;
        let mut m = Maint::new(f, flagged);
        let p = write_payload(Region::Bond, 0, &[0u8; SECTOR_LEN]);
        assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::Flash);
        assert_eq!((m.flash().erases, m.flash().programs), (0, 0));
        // Reads and hashes still work.
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Bond, 0, 8)).0,
            Status::Ok
        );
    }

    #[test]
    fn write_sector_reports_verify_and_flash_failures() {
        let data = [0x3Cu8; SECTOR_LEN];
        let p = write_payload(Region::Bond, 0, &data);
        let mut m = maint(true);
        m.flash.corrupt = true;
        assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::Verify);
        // A mismatch in the last step of the compare is found too.
        let mut m = maint(true);
        m.flash.corrupt = true;
        let mut late = [0xFFu8; SECTOR_LEN];
        late[SECTOR_LEN - 1] = 0x00;
        let p = write_payload(Region::Bond, 0, &late);
        assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::Verify);

        let mut m = maint(true);
        m.flash.fail_erase = true;
        assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::Flash);
        assert_eq!(m.flash().programs, 0);
        let mut m = maint(true);
        m.flash.fail_program = true;
        assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::Flash);
        let mut m = maint(true);
        m.flash.fail_read = true;
        assert_eq!(call(&mut m, Cmd::WriteSector, &p).0, Status::Flash);
        assert_eq!(
            call(&mut m, Cmd::Read, &read_payload(Region::Bond, 0, 4)).0,
            Status::Flash
        );
    }

    #[test]
    fn sha256_hashes_the_requested_range() {
        let mut m = maint(true);
        for (r, off, len) in [
            (Region::Lfs, 0u32, LFS),
            (Region::Bond, 5, 1000),
            (Region::Ext, EXT - 1, 1),
            (Region::Bond, BOND, 0),
            (Region::Lfs, 0, 255),
            (Region::Lfs, 0, 257),
        ] {
            let want = sha256(&m.flash().window(r)[off as usize..(off + len) as usize]);
            let p = ShaArgs {
                region: r,
                offset: off,
                len,
            }
            .encode();
            let (s, got, _) = call(&mut m, Cmd::Sha256, &p);
            assert_eq!((s, got), (Status::Ok, want.to_vec()), "{r} {off} {len}");
        }
    }

    #[test]
    fn sha256_refuses_ranges_outside_the_region() {
        let mut m = maint(true);
        for (off, len) in [
            (0, BOND + 1),
            (BOND, 1),
            (u32::MAX, 2),
            (1, u32::MAX),
            (0, u32::MAX),
        ] {
            let p = ShaArgs {
                region: Region::Bond,
                offset: off,
                len,
            }
            .encode();
            assert_eq!(
                call(&mut m, Cmd::Sha256, &p).0,
                Status::Range,
                "{off} {len}"
            );
        }
    }

    #[test]
    fn to_bootloader_replies_then_asks_for_the_reset() {
        let mut m = maint(true);
        let (s, p, after) = call(&mut m, Cmd::ToBootloader, &[]);
        assert_eq!((s, p.len(), after), (Status::Ok, 0, After::Bootloader));
        let (s, _, after) = call(&mut m, Cmd::ToBootloader, &[1]);
        assert_eq!((s, after), (Status::BadArgs, After::Nothing));
    }

    #[test]
    fn refuse_builds_a_status_only_reply() {
        let mut out = [0u8; 32];
        let n = Maint::<Mock>::refuse(5, Status::BadCmd, &mut out);
        let (r, _) = decode_response(&out[..n]).unwrap();
        assert_eq!((r.status, r.seq, r.payload.len()), (Status::BadCmd, 5, 0));
    }

    /// xorshift64*.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
    }

    #[test]
    fn random_requests_never_leave_the_windows() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let mut m = maint(true);
        let mut out = std::vec![0u8; MAX_FRAME];
        let mut payload = std::vec![0u8; 8192];
        for round in 0..30_000 {
            let cmd = Cmd::ALL[(rng.next() % 5) as usize];
            // Mostly plausible shapes, with hostile offsets and lengths.
            let len = match cmd {
                Cmd::WriteSector if round % 3 != 0 => 5 + SECTOR_LEN,
                Cmd::WriteSector => (rng.next() % 5200) as usize,
                _ => (rng.next() % 12) as usize,
            };
            for b in &mut payload[..len] {
                *b = (rng.next() >> 20) as u8;
            }
            if len > 0 && round % 4 != 0 {
                payload[0] = 1 + (rng.next() % 3) as u8;
            }
            if len >= 5 && round % 5 == 0 {
                let off = [
                    0u32,
                    0x1000,
                    0x3000,
                    0x4000,
                    0x1F000,
                    0x2_0000,
                    u32::MAX - 0xFFF,
                    u32::MAX,
                ];
                payload[1..5].copy_from_slice(&off[(rng.next() % 8) as usize].to_le_bytes());
            }
            let req = Request {
                cmd,
                seq: round as u8,
                payload: &payload[..len],
            };
            let (n, _) = m.handle(&req, &mut out);
            assert!(n > 0);
            decode_response(&out[..n]).unwrap();
        }
        // Everything outside the windows is as built.
        let fresh = Mock::new(true);
        for i in 0..3 {
            let (b, l) = (fresh.base[i], fresh.len[i] as usize);
            assert!(m.flash().mem[b + l..b + l + GAP].iter().all(|&x| x == 0xC5));
        }
        assert!(m.flash().mem[..GAP].iter().all(|&x| x == 0xC5));
    }

    #[test]
    fn a_short_output_buffer_gets_no_reply() {
        let mut m = maint(true);
        let mut out = [0u8; 100];
        let req = Request {
            cmd: Cmd::Info,
            seq: 1,
            payload: &[],
        };
        assert_eq!(m.handle(&req, &mut out), (0, After::Nothing));
    }
}
