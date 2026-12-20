//! The erase and verify plan of the `wipe` tool image: which flash windows it clears, in which
//! order, and how it proves they are blank.
//!
//! The windows are the same ones the `maint` image offers (the bond store, `/lfs` and, when the
//! board has one, the external flash; a board whose external flash cannot be opened gets no
//! plan), and the flash is reached through the same
//! [`Flash`] trait, so nothing outside those windows can be formed. The order is: `/lfs` first
//! (it holds the node identity and the contacts), then the bond store, then the external flash
//! (the slowest). A wipe cut short by a power loss therefore never leaves the identity behind
//! with the bonds gone; the image runs again at the next boot anyway.
//!
//! A sector that already reads blank is not erased again: the image runs on every boot of a
//! wiped node, and this keeps those runs from wearing the flash. After the erase pass every
//! byte of every window is read back, and a window is only reported blank if all of it is 0xFF.

use em_maint::{Region, SECTOR_LEN};

use super::maint::{Flash, IoError};

/// Erase and verify rounds before the wipe gives up.
pub const MAX_PASSES: u8 = 3;
/// Bytes read per step while checking for blank (stack use).
const STEP: usize = 256;
/// The most windows a plan holds: one per [`Region`].
const MAX_WINDOWS: usize = 3;

/// One flash window to clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// The region.
    pub region: Region,
    /// Its length in bytes, a multiple of [`SECTOR_LEN`].
    pub len: u32,
}

/// Why a plan could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// A window length is zero or not a multiple of the sector size.
    BadLength(Region),
    /// The board has external flash, but it could not be opened (the QSPI bring-up failed or
    /// the part did not answer with the board's JEDEC id): a wipe without it would leave the
    /// data on it behind and still look finished.
    ExtUnreachable,
}

/// The board's external flash, as the wipe image found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtFlash {
    /// The board has none.
    Absent,
    /// The board has one, but it could not be opened.
    Unreachable,
    /// The board has one and it is open: its length in bytes.
    Open(u32),
}

impl ExtFlash {
    /// From whether the board declares external flash and, if it was opened, its length.
    #[must_use]
    pub fn new(declared: bool, opened_len: Option<u32>) -> Self {
        match (declared, opened_len) {
            (_, Some(len)) => Self::Open(len),
            (true, None) => Self::Unreachable,
            (false, None) => Self::Absent,
        }
    }
}

/// The windows to clear, in the order they are cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    windows: [Option<Window>; MAX_WINDOWS],
}

impl Plan {
    /// The plan for a board: `/lfs`, then the bond store, then the external flash if it is on
    /// offer (`ext_len` is `None` when the board has none or the part did not answer with its
    /// JEDEC id).
    ///
    /// # Errors
    ///
    /// [`PlanError::BadLength`] if a length is zero or not a whole number of sectors.
    pub fn new(lfs_len: u32, bond_len: u32, ext_len: Option<u32>) -> Result<Self, PlanError> {
        let mut windows = [None; MAX_WINDOWS];
        let wanted = [
            (Region::Lfs, Some(lfs_len)),
            (Region::Bond, Some(bond_len)),
            (Region::Ext, ext_len),
        ];
        let mut n = 0;
        for (region, len) in wanted {
            let Some(len) = len else { continue };
            if len == 0 || !(len as usize).is_multiple_of(SECTOR_LEN) {
                return Err(PlanError::BadLength(region));
            }
            windows[n] = Some(Window { region, len });
            n += 1;
        }
        Ok(Self { windows })
    }

    /// The plan for a board, refusing one whose external flash could not be opened.
    ///
    /// # Errors
    ///
    /// [`PlanError::ExtUnreachable`] for [`ExtFlash::Unreachable`], or any error of
    /// [`Plan::new`].
    pub fn for_board(lfs_len: u32, bond_len: u32, ext: ExtFlash) -> Result<Self, PlanError> {
        let ext_len = match ext {
            ExtFlash::Absent => None,
            ExtFlash::Unreachable => return Err(PlanError::ExtUnreachable),
            ExtFlash::Open(len) => Some(len),
        };
        Self::new(lfs_len, bond_len, ext_len)
    }

    /// The windows, in order.
    pub fn windows(&self) -> impl Iterator<Item = Window> + '_ {
        self.windows.iter().flatten().copied()
    }
}

/// Why a wipe failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WipeError {
    /// A flash read or erase failed.
    Io,
    /// A byte was not 0xFF after every round.
    NotBlank {
        /// The region.
        region: Region,
        /// Offset of the first sector that is not blank.
        offset: u32,
    },
}

impl From<IoError> for WipeError {
    fn from(_: IoError) -> Self {
        WipeError::Io
    }
}

/// Whether the sector at `offset` reads as all 0xFF.
fn sector_blank<F: Flash>(flash: &mut F, region: Region, offset: u32) -> Result<bool, IoError> {
    let mut buf = [0u8; STEP];
    let mut at = offset;
    for _ in 0..SECTOR_LEN / STEP {
        flash.read(region, at, &mut buf)?;
        if buf.iter().any(|&b| b != 0xFF) {
            return Ok(false);
        }
        at += STEP as u32;
    }
    Ok(true)
}

/// Erases every sector of the plan that is not blank, in plan order.
///
/// # Errors
///
/// [`IoError`] on the first failed read or erase.
pub fn erase_pass<F: Flash>(flash: &mut F, plan: &Plan) -> Result<(), IoError> {
    for w in plan.windows() {
        for offset in (0..w.len).step_by(SECTOR_LEN) {
            if !sector_blank(flash, w.region, offset)? {
                flash.erase_sector(w.region, offset)?;
            }
        }
    }
    Ok(())
}

/// Reads every sector of the plan back.
///
/// # Errors
///
/// [`WipeError::NotBlank`] with the first sector that holds a byte other than 0xFF,
/// [`WipeError::Io`] if a read fails.
pub fn verify_blank<F: Flash>(flash: &mut F, plan: &Plan) -> Result<(), WipeError> {
    for w in plan.windows() {
        for offset in (0..w.len).step_by(SECTOR_LEN) {
            if !sector_blank(flash, w.region, offset)? {
                return Err(WipeError::NotBlank {
                    region: w.region,
                    offset,
                });
            }
        }
    }
    Ok(())
}

/// Erases and verifies, up to [`MAX_PASSES`] rounds, and returns the last round's error if the
/// windows are still not blank.
///
/// # Errors
///
/// The error of the last round: [`WipeError::Io`] or [`WipeError::NotBlank`].
pub fn wipe<F: Flash>(flash: &mut F, plan: &Plan) -> Result<(), WipeError> {
    let mut last = WipeError::Io;
    for _ in 0..MAX_PASSES {
        let round = erase_pass(flash, plan)
            .map_err(WipeError::from)
            .and_then(|()| verify_blank(flash, plan));
        match round {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    const LFS: u32 = 0x2_0000;
    const BOND: u32 = 0x4000;
    const EXT: u32 = 0x8000;
    const S: usize = SECTOR_LEN;

    /// A flash of three windows that records every access. Anything outside a window panics.
    struct Mock {
        mem: [Vec<u8>; 3],
        erased: Vec<(Region, u32)>,
        reads: usize,
        /// Sectors that keep their data when erased.
        stuck: Vec<(Region, u32)>,
        fail_erase: u32,
        fail_read: bool,
    }

    impl Mock {
        fn new(ext: bool) -> Self {
            let data = |len: usize| (0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            Self {
                mem: [
                    data(BOND as usize),
                    data(LFS as usize),
                    if ext { data(EXT as usize) } else { Vec::new() },
                ],
                erased: Vec::new(),
                reads: 0,
                stuck: Vec::new(),
                fail_erase: 0,
                fail_read: false,
            }
        }
        fn window(&mut self, r: Region, off: u32, len: usize) -> &mut [u8] {
            let m = &mut self.mem[r.index()];
            &mut m[off as usize..off as usize + len]
        }
    }

    impl Flash for Mock {
        fn read(&mut self, r: Region, off: u32, buf: &mut [u8]) -> Result<(), IoError> {
            if self.fail_read {
                return Err(IoError);
            }
            self.reads += 1;
            buf.copy_from_slice(self.window(r, off, buf.len()));
            Ok(())
        }
        fn erase_sector(&mut self, r: Region, off: u32) -> Result<(), IoError> {
            assert_eq!(off as usize % S, 0);
            if self.fail_erase > 0 {
                self.fail_erase -= 1;
                return Err(IoError);
            }
            self.erased.push((r, off));
            if !self.stuck.contains(&(r, off)) {
                self.window(r, off, S).fill(0xFF);
            }
            Ok(())
        }
        fn program(&mut self, _: Region, _: u32, _: &[u8]) -> Result<(), IoError> {
            panic!("the wipe never programs");
        }
    }

    fn plan(ext: bool) -> Plan {
        Plan::new(LFS, BOND, ext.then_some(EXT)).unwrap()
    }

    fn all_blank(m: &Mock) -> bool {
        m.mem.iter().all(|w| w.iter().all(|&b| b == 0xFF))
    }

    #[test]
    fn the_order_is_lfs_then_bond_then_ext() {
        let regions: Vec<_> = plan(true).windows().map(|w| w.region).collect();
        assert_eq!(regions, [Region::Lfs, Region::Bond, Region::Ext]);
        let regions: Vec<_> = plan(false).windows().map(|w| w.region).collect();
        assert_eq!(regions, [Region::Lfs, Region::Bond]);
    }

    #[test]
    fn a_board_with_unreachable_external_flash_gets_no_plan() {
        assert_eq!(
            ExtFlash::new(true, None),
            ExtFlash::Unreachable,
            "declared but not opened"
        );
        assert_eq!(
            Plan::for_board(LFS, BOND, ExtFlash::new(true, None)),
            Err(PlanError::ExtUnreachable)
        );
        // A board with external flash that opened clears it last.
        assert_eq!(ExtFlash::new(true, Some(EXT)), ExtFlash::Open(EXT));
        assert_eq!(
            Plan::for_board(LFS, BOND, ExtFlash::new(true, Some(EXT))),
            Ok(plan(true))
        );
        // A board without external flash keeps the internal plan.
        assert_eq!(ExtFlash::new(false, None), ExtFlash::Absent);
        assert_eq!(
            Plan::for_board(LFS, BOND, ExtFlash::new(false, None)),
            Ok(plan(false))
        );
        // A bad length is still refused.
        assert_eq!(
            Plan::for_board(LFS, BOND, ExtFlash::Open(0)),
            Err(PlanError::BadLength(Region::Ext))
        );
    }

    #[test]
    fn plan_rejects_bad_lengths() {
        assert_eq!(
            Plan::new(0, BOND, None),
            Err(PlanError::BadLength(Region::Lfs))
        );
        assert_eq!(
            Plan::new(LFS, BOND + 1, None),
            Err(PlanError::BadLength(Region::Bond))
        );
        assert_eq!(
            Plan::new(LFS, BOND, Some(S as u32 / 2)),
            Err(PlanError::BadLength(Region::Ext))
        );
        assert_eq!(
            Plan::new(LFS, BOND, Some(0)),
            Err(PlanError::BadLength(Region::Ext))
        );
    }

    #[test]
    fn wipes_every_sector_in_order_and_verifies() {
        let mut m = Mock::new(true);
        wipe(&mut m, &plan(true)).unwrap();
        assert!(all_blank(&m));
        let want: Vec<_> = [(Region::Lfs, LFS), (Region::Bond, BOND), (Region::Ext, EXT)]
            .into_iter()
            .flat_map(|(r, len)| (0..len).step_by(S).map(move |o| (r, o)))
            .collect();
        assert_eq!(m.erased, want);
    }

    #[test]
    fn without_ext_the_ext_window_is_never_touched() {
        let mut m = Mock::new(false);
        wipe(&mut m, &plan(false)).unwrap();
        assert!(all_blank(&m));
        assert!(m.erased.iter().all(|(r, _)| *r != Region::Ext));
    }

    #[test]
    fn blank_sectors_are_not_erased_again() {
        let mut m = Mock::new(true);
        wipe(&mut m, &plan(true)).unwrap();
        let first = m.erased.len();
        wipe(&mut m, &plan(true)).unwrap();
        assert_eq!(m.erased.len(), first, "a second run erases nothing");
        // One dirty byte in one sector: only that sector is erased.
        m.mem[Region::Bond.index()][S + 7] = 0x00;
        wipe(&mut m, &plan(true)).unwrap();
        assert_eq!(m.erased[first..], [(Region::Bond, S as u32)]);
    }

    #[test]
    fn a_single_dirty_byte_at_the_end_of_a_window_is_found() {
        let mut m = Mock::new(true);
        wipe(&mut m, &plan(true)).unwrap();
        *m.mem[Region::Ext.index()].last_mut().unwrap() = 0xFE;
        assert_eq!(
            verify_blank(&mut m, &plan(true)),
            Err(WipeError::NotBlank {
                region: Region::Ext,
                offset: EXT - S as u32
            })
        );
    }

    #[test]
    fn verify_does_not_erase() {
        let mut m = Mock::new(true);
        assert_eq!(
            verify_blank(&mut m, &plan(true)),
            Err(WipeError::NotBlank {
                region: Region::Lfs,
                offset: 0
            })
        );
        assert!(m.erased.is_empty());
    }

    #[test]
    fn a_stuck_sector_fails_after_every_round() {
        let mut m = Mock::new(true);
        m.stuck.push((Region::Bond, 0x1000));
        assert_eq!(
            wipe(&mut m, &plan(true)),
            Err(WipeError::NotBlank {
                region: Region::Bond,
                offset: 0x1000
            })
        );
        let tries = m
            .erased
            .iter()
            .filter(|e| **e == (Region::Bond, 0x1000))
            .count();
        assert_eq!(tries, usize::from(MAX_PASSES));
    }

    #[test]
    fn a_failed_erase_is_retried_and_then_succeeds() {
        let mut m = Mock::new(true);
        m.fail_erase = 2;
        wipe(&mut m, &plan(true)).unwrap();
        assert!(all_blank(&m));
    }

    #[test]
    fn persistent_io_errors_fail_with_io() {
        let mut m = Mock::new(true);
        m.fail_erase = u32::MAX;
        assert_eq!(wipe(&mut m, &plan(true)), Err(WipeError::Io));
        let mut m = Mock::new(true);
        m.fail_read = true;
        assert_eq!(wipe(&mut m, &plan(true)), Err(WipeError::Io));
        assert!(m.erased.is_empty());
    }

    #[test]
    fn reads_stay_inside_the_windows() {
        // The mock panics on any slice outside a window; reading everything proves the bounds.
        let mut m = Mock::new(true);
        wipe(&mut m, &plan(true)).unwrap();
        assert!(m.reads > 0);
    }
}
