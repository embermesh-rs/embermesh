//! End-to-end tests of backup, restore and recover against the simulated board
//! (`sim.rs`, built on `em-maint`): the real flows, the real frame codec, no hardware.
//! Serial numbers are placeholders.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use em_maint::Region;
use em_maint::args::{FLAG_WRITE_DISABLED, RegionInfo};

use super::sim::{Fault, Mode, Shared, SimStation, info_text, lock, noise};
use super::uf2::{self, APP_LIMIT, PAYLOAD, Writer};
use super::{AppPlan, RestoreRun, backup, restore};
use crate::backup::layout::{Layout, layout};
use crate::backup::manifest::verify_manifest;
use crate::backup::safety::cleanup_under;
use crate::table::{Board, Role};

const SERIAL: &str = "0123456789ABCDEF";
const BOND: usize = 0xD_0000;
const LFS: usize = 0xD_4000;
const SECTOR: usize = 4096;

/// A temporary root with the maint image under `fw-nrf/out`, and a simulated board.
struct Rig {
    root: PathBuf,
    board: Board,
    sim: Shared,
    runs: std::cell::Cell<u32>,
}

impl Rig {
    fn new(tag: &str, board: Board) -> Rig {
        let root = std::env::temp_dir().join(format!("xtask-n52-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("fw-nrf/out")).unwrap();
        let base = layout(board).file("app.bin").unwrap().addr;
        let maint = image_uf2(base, &noise(9, 0x3000));
        let bin = crate::table::find(board, Role::Maint).unwrap().bin;
        fs::write(root.join(format!("fw-nrf/out/{bin}.uf2")), &maint).unwrap();
        let sim = super::sim::Sim::new(board, SERIAL, &maint);
        Rig {
            root,
            board,
            sim,
            runs: std::cell::Cell::new(0),
        }
    }

    fn l(&self) -> &'static Layout {
        layout(self.board)
    }

    fn base(&self) -> u32 {
        self.l().file("app.bin").unwrap().addr
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn st(&self) -> SimStation {
        SimStation(self.sim.clone())
    }

    fn backup(&self, name: &str) -> crate::Result<PathBuf> {
        let dir = self.dir(name);
        backup(&mut self.st(), &self.root, self.board, SERIAL, &dir, true).map(|()| dir)
    }

    fn restore_with(&self, dir: &Path, plan: AppPlan, require_drive: bool) -> crate::Result<()> {
        let n = self.runs.get() + 1;
        self.runs.set(n);
        let run = RestoreRun {
            dir,
            plan,
            safety: None,
            require_drive,
            allow_no_git: true,
            stamp: format!("S{n}"),
        };
        restore(&mut self.st(), &self.root, self.board, SERIAL, &run)
    }

    fn restore(&self, dir: &Path, plan: AppPlan) -> crate::Result<()> {
        self.restore_with(dir, plan, false)
    }

    /// The safety directory of the `n`-th restore of `dir`.
    fn safety(&self, dir: &Path, n: u32) -> PathBuf {
        let mut name = dir.file_name().unwrap().to_os_string();
        name.push(format!(".before-S{n}"));
        dir.with_file_name(name)
    }

    fn flash(&self) -> Vec<u8> {
        lock(&self.sim).flash.clone()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A UF2 of `data` at `base`, in the app area.
fn image_uf2(base: u32, data: &[u8]) -> Vec<u8> {
    let mut w = Writer::new(base, APP_LIMIT);
    for (i, c) in data.chunks(PAYLOAD).enumerate() {
        let mut b = [0xFFu8; PAYLOAD];
        b[..c.len()].copy_from_slice(c);
        w.push(base + (i * PAYLOAD) as u32, &b).unwrap();
    }
    w.finish()
}

fn read(dir: &Path, name: &str) -> Vec<u8> {
    fs::read(dir.join(name)).unwrap()
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

fn err(r: crate::Result<impl std::fmt::Debug>) -> String {
    r.unwrap_err().to_string()
}

#[test]
fn backup_reads_every_region_and_puts_the_app_back() {
    let rig = Rig::new("bk", Board::Xiao);
    let before = rig.flash();
    let ext = lock(&rig.sim).ext.clone().unwrap();
    let app = lock(&rig.sim).app();
    let dir = rig.backup("b1").unwrap();

    assert_eq!(read(&dir, "lfs.bin"), before[LFS..LFS + 0x2_0000]);
    assert_eq!(read(&dir, "bond.bin"), before[BOND..BOND + 0x4000]);
    assert!(read(&dir, "ext.bin") == ext);
    assert!(read(&dir, "app.bin") == app);
    let board = String::from_utf8(read(&dir, "board.txt")).unwrap();
    assert!(
        board.contains("board=xiao-nrf52840\nchip=nRF52840\n"),
        "{board}"
    );
    assert!(
        board.contains("board-id=Seeed_XIAO_nRF52840_Sense"),
        "{board}"
    );
    assert!(board.contains("bootloader=UF2 Bootloader 0.6.1"), "{board}");
    verify_manifest(&dir, rig.l()).unwrap();
    assert_eq!(
        names(&dir),
        [
            ".crc",
            "app.bin",
            "board.txt",
            "bond.bin",
            "ext.bin",
            "lfs.bin"
        ]
    );
    // Private: the directory 700, every file 600.
    assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    for n in names(&dir) {
        assert_eq!(
            fs::metadata(dir.join(&n)).unwrap().mode() & 0o777,
            0o600,
            "{n}"
        );
    }

    let s = lock(&rig.sim);
    assert_eq!(s.mode, Mode::App);
    assert!(s.flash == before, "the board ends as it started");
    assert!(s.ext.as_ref() == Some(&ext));
    assert!(s.writes.is_empty(), "a backup writes no data");
    let base = rig.base();
    assert_eq!(s.flashed.len(), 2, "maint, then the app");
    assert_eq!(s.flashed[0], (base, base + 0x3000));
    assert_eq!(s.flashed[1].0, base);
    assert!(s.flashed[1].1 > base + 0x5123 && s.flashed[1].1 <= APP_LIMIT);
}

#[test]
fn a_board_without_qspi_has_no_ext_file() {
    let rig = Rig::new("rak", Board::Rak3401);
    let dir = rig.backup("b1").unwrap();
    assert_eq!(
        names(&dir),
        [".crc", "app.bin", "board.txt", "bond.bin", "lfs.bin"]
    );
    assert!(read(&dir, "app.bin") == lock(&rig.sim).app());
}

#[test]
fn restore_writes_only_the_sectors_that_differ() {
    let rig = Rig::new("rs", Board::Xiao);
    let before = rig.flash();
    let ext = lock(&rig.sim).ext.clone().unwrap();
    let dir = rig.backup("b1").unwrap();
    // The node drifts: three sectors of /lfs, one of the bond store, two of /ext, and a
    // different app.
    let (mutated_app, mutated_lfs);
    {
        let mut s = lock(&rig.sim);
        s.flash[LFS + 3 * SECTOR + 5] ^= 0xFF;
        s.flash[LFS + 17 * SECTOR] ^= 1;
        s.flash[LFS + 31 * SECTOR + 4095] ^= 1;
        s.flash[BOND + SECTOR + 7] ^= 1;
        let e = s.ext.as_mut().unwrap();
        e[100 * SECTOR + 1] ^= 1;
        e[101 * SECTOR] ^= 1;
        let base = rig.base() as usize;
        s.flash[base..base + 0x2000].copy_from_slice(&noise(77, 0x2000));
        mutated_app = s.app();
        mutated_lfs = s.flash[LFS..LFS + 0x2_0000].to_vec();
    }
    rig.restore(&dir, AppPlan::Default).unwrap();

    let s = lock(&rig.sim);
    // Ext first, then the bond store, /lfs (identity) last; nothing else.
    assert_eq!(
        s.writes,
        [
            (Region::Ext, (100 * SECTOR) as u32),
            (Region::Ext, (101 * SECTOR) as u32),
            (Region::Bond, SECTOR as u32),
            (Region::Lfs, (3 * SECTOR) as u32),
            (Region::Lfs, (17 * SECTOR) as u32),
            (Region::Lfs, (31 * SECTOR) as u32),
        ]
    );
    assert_eq!(s.mode, Mode::App);
    assert!(s.flash == before, "data and the backup's app are back");
    assert!(s.ext.as_ref() == Some(&ext));
    drop(s);
    // The safety backup holds the board as it was before the restore.
    let safety = rig.safety(&dir, 1);
    verify_manifest(&safety, rig.l()).unwrap();
    assert!(read(&safety, "lfs.bin") == mutated_lfs);
    assert!(read(&safety, "app.bin") == mutated_app);
    assert_eq!(fs::metadata(&safety).unwrap().mode() & 0o777, 0o700);
    // A second restore of the same backup writes nothing.
    rig.restore(&dir, AppPlan::Default).unwrap();
    assert_eq!(lock(&rig.sim).writes.len(), 6);
}

#[test]
fn lost_replies_are_rewritten_and_confirmed_by_sha() {
    let rig = Rig::new("lost", Board::Rak3401);
    let before = rig.flash();
    let dir = rig.backup("b1").unwrap();
    {
        let mut s = lock(&rig.sim);
        for i in 1..=4 {
            s.flash[LFS + i * SECTOR + 9] ^= 0x5A;
        }
        // Each sector's first try goes wrong in a different way; the second try is clean.
        s.faults.insert(1, Fault::DropReplyAfterWrite);
        s.faults.insert(3, Fault::DropReplyHalfWritten);
        s.faults.insert(5, Fault::DropReplyAfterErase);
        s.faults.insert(7, Fault::VerifyFails);
    }
    rig.restore(&dir, AppPlan::Default).unwrap();
    let s = lock(&rig.sim);
    let sectors: Vec<u32> = s.writes.iter().map(|(_, o)| *o / SECTOR as u32).collect();
    assert_eq!(
        sectors,
        [1, 1, 2, 2, 3, 3, 4, 4],
        "each sector was written again"
    );
    assert!(s.flash == before);
}

#[test]
fn a_sector_that_never_takes_the_data_stops_the_restore_and_a_rerun_finishes_it() {
    let rig = Rig::new("stuck", Board::Rak3401);
    let before = rig.flash();
    let dir = rig.backup("b1").unwrap();
    {
        let mut s = lock(&rig.sim);
        s.flash[LFS + SECTOR] ^= 1;
        for i in 1..=3 {
            s.faults.insert(i, Fault::DropReplyHalfWritten);
        }
    }
    let e = err(rig.restore(&dir, AppPlan::Default));
    assert!(e.contains("restore stopped part-way"), "{e}");
    assert!(e.contains("does not hold the data"), "{e}");
    assert!(e.contains("run the same command again"), "{e}");
    assert_eq!(
        lock(&rig.sim).mode,
        Mode::Maint,
        "the board is left on maint"
    );

    // The board is on maint now; running the command again finishes the job.
    lock(&rig.sim).faults.clear();
    rig.restore(&dir, AppPlan::Default).unwrap();
    let s = lock(&rig.sim);
    assert_eq!(s.mode, Mode::App);
    assert!(s.flash == before);
    drop(s);
    // The second safety backup was taken while maint ran: it has no app.bin, and it verifies.
    let safety = rig.safety(&dir, 2);
    verify_manifest(&safety, rig.l()).unwrap();
    assert!(!safety.join("app.bin").exists());
    // Such a backup cannot give an app by default: asked before the board is touched.
    let flashed = lock(&rig.sim).flashed.len();
    let e = err(rig.restore(&safety, AppPlan::Default));
    assert!(e.contains("has no app.bin"), "{e}");
    assert_eq!(lock(&rig.sim).flashed.len(), flashed);
    // With the app named it restores.
    rig.restore(&safety, AppPlan::Backup).unwrap_err();
    rig.restore(&safety, AppPlan::None).unwrap();
    assert_eq!(lock(&rig.sim).mode, Mode::Bootloader);
}

/// Tampers with what maint reports, and expects every command to refuse before it changes
/// anything.
fn refused_info(tag: &str, tamper: impl Fn(&mut super::sim::Sim), expect: &str) {
    let rig = Rig::new(tag, Board::Rak3401);
    let before = rig.flash();
    let dir = rig.backup("b1").unwrap();
    tamper(&mut lock(&rig.sim));

    let e = err(rig.restore(&dir, AppPlan::Default));
    assert!(e.contains(expect), "{tag}: {e}");
    {
        let s = lock(&rig.sim);
        assert!(s.writes.is_empty(), "{tag}: nothing written");
        assert_eq!(s.mode, Mode::App, "{tag}: the app is back");
        assert!(s.flash == before, "{tag}");
    }
    assert!(
        !rig.safety(&dir, 1).exists(),
        "{tag}: no half-made safety directory"
    );
    let out = rig.dir("b2");
    let e = err(rig.backup("b2"));
    assert!(e.contains(expect), "{tag}: {e}");
    assert!(!out.exists(), "{tag}: an unfinished backup leaves nothing");
    assert!(lock(&rig.sim).flash == before, "{tag}");
}

#[test]
fn info_that_differs_from_the_layout_is_refused() {
    refused_info("pv", |s| s.info.protocol = 2, "protocol 2");
    refused_info(
        "lfsbase",
        |s| {
            s.info = s.info.with_region(RegionInfo {
                region: Region::Lfs,
                base: 0xD_8000,
                len: 0x2_0000,
            });
        },
        "expects",
    );
    refused_info(
        "lfslen",
        |s| {
            s.info = s.info.with_region(RegionInfo {
                region: Region::Lfs,
                base: 0xD_4000,
                len: 0x4_0000,
            });
        },
        "expects",
    );
    refused_info(
        "ext",
        |s| {
            s.info = s.info.with_region(RegionInfo {
                region: Region::Ext,
                base: 0,
                len: 0x20_0000,
            });
        },
        "wrong maint image",
    );
    refused_info("id", |s| s.info.device_id = [9; 8], "device id");
}

#[test]
fn a_wrong_drive_serial_is_refused_before_anything_is_written() {
    let rig = Rig::new("serial", Board::Rak3401);
    let before = rig.flash();
    let dir = rig.backup("b1").unwrap();
    let flashed = lock(&rig.sim).flashed.len();
    lock(&rig.sim).drive_serial = "FEDCBA9876543210".into();
    let e = err(rig.backup("b2"));
    assert!(e.contains("reports serial `FEDCBA9876543210`"), "{e}");
    assert!(e.contains("nothing was written"), "{e}");
    let e = err(rig.restore(&dir, AppPlan::Default));
    assert!(e.contains("reports serial"), "{e}");
    let s = lock(&rig.sim);
    assert_eq!(s.flashed.len(), flashed, "no UF2 was flashed");
    assert!(s.writes.is_empty());
    assert!(s.flash == before);
    drop(s);
    assert!(!rig.dir("b2").exists());
    assert!(!rig.safety(&dir, 1).exists());
}

#[test]
fn a_backup_for_another_board_is_refused_before_the_board_is_touched() {
    let rak = Rig::new("other-rak", Board::Rak3401);
    let dir = rak.backup("b1").unwrap();
    let xiao = Rig::new("other-xiao", Board::Xiao);
    let before = xiao.flash();
    let e = err(xiao.restore(&dir, AppPlan::Default));
    // The sizes are the first thing that differs between the layouts' manifests.
    assert!(
        e.contains("backup is for board") || e.contains("does not verify") || e.contains("bytes"),
        "{e}"
    );
    let s = lock(&xiao.sim);
    assert!(s.flashed.is_empty() && s.writes.is_empty());
    assert_eq!(s.mode, Mode::App);
    assert!(s.flash == before);
    drop(s);

    // Same sizes, other name: a hand-made board.txt for a T1 on a RAK.
    let t1 = Rig::new("other-t1", Board::HeltecT1);
    let tdir = t1.backup("t1").unwrap();
    let rak2 = Rig::new("other-rak2", Board::Rak3401);
    let e = err(rak2.restore(&tdir, AppPlan::Default));
    assert!(e.contains("backup is for board \"heltec-t1\""), "{e}");
    assert!(lock(&rak2.sim).flashed.is_empty());
}

#[test]
fn a_backup_without_board_txt_or_with_a_bad_manifest_is_refused() {
    let rig = Rig::new("nobt", Board::Rak3401);
    let before = rig.flash();
    // No board.txt: only legacy xiao54 backups may lack it.
    let dir = rig.dir("hand");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("lfs.bin"), noise(1, 0x2_0000)).unwrap();
    fs::write(dir.join("bond.bin"), noise(2, 0x4000)).unwrap();
    crate::backup::manifest::make_manifest(&dir, rig.l(), &["lfs.bin", "bond.bin"]).unwrap();
    let e = err(rig.restore(&dir, AppPlan::None));
    assert!(e.contains("no board.txt"), "{e}");
    // A flipped byte.
    let good = rig.backup("b1").unwrap();
    let mut lfs = read(&good, "lfs.bin");
    lfs[100] ^= 1;
    fs::write(good.join("lfs.bin"), lfs).unwrap();
    let e = err(rig.restore(&good, AppPlan::Default));
    assert!(e.contains("does not verify"), "{e}");
    let s = lock(&rig.sim);
    assert!(s.writes.is_empty() && s.mode == Mode::App);
    assert_eq!(s.flashed.len(), 2, "only the backup's own maint round trip");
    assert!(s.flash == before);
}

#[test]
fn ctrl_c_during_a_backup_removes_the_key_files() {
    let rig = Rig::new("sig", Board::Rak3401);
    let before = rig.flash();
    let dir = rig.dir("b1");
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    {
        let (root, dir, seen) = (
            fs::canonicalize(&rig.root).unwrap(),
            dir.clone(),
            seen.clone(),
        );
        // Read 70 is after /lfs (64 reads, twice) was verified and staged.
        lock(&rig.sim).on_read = Some((
            70,
            Box::new(move || {
                let before = names(&dir);
                cleanup_under(&root);
                let mut after = names(&dir);
                after.extend(before.into_iter().map(|n| format!("was:{n}")));
                *seen.lock().unwrap() = after;
            }),
        ));
    }
    let e = err(rig.backup("b1"));
    assert!(e.contains("interrupted"), "{e}");
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|n| n.starts_with("was:.tmp.")),
        "the scratch directory existed: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|n| n == "was:app.bin" || n.starts_with("was:.tmp."))
    );
    let left: Vec<_> = seen.iter().filter(|n| !n.starts_with("was:")).collect();
    assert!(
        left.is_empty(),
        "the signal handler removed everything: {left:?}"
    );
    // The run goes on to put the original app back on the real board.
    assert!(!dir.exists());
    assert_eq!(lock(&rig.sim).mode, Mode::App);
    assert!(lock(&rig.sim).flash == before);
}

#[test]
fn ctrl_c_during_the_safety_backup_leaves_no_files_and_changes_nothing() {
    let rig = Rig::new("sig2", Board::Rak3401);
    let before = rig.flash();
    let dir = rig.backup("b1").unwrap();
    let safety = rig.safety(&dir, 1);
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    {
        let (root, safety, seen) = (
            fs::canonicalize(&rig.root).unwrap(),
            safety.clone(),
            seen.clone(),
        );
        let reads = lock(&rig.sim).reads;
        lock(&rig.sim).on_read = Some((
            reads + 70,
            Box::new(move || {
                cleanup_under(&root);
                *seen.lock().unwrap() = names(&safety);
            }),
        ));
    }
    let e = err(rig.restore(&dir, AppPlan::Default));
    assert!(
        e.contains("safety backup failed, nothing was changed"),
        "{e}"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "{:?}",
        seen.lock().unwrap()
    );
    let s = lock(&rig.sim);
    assert!(s.writes.is_empty());
    assert!(s.flash == before);
}

#[test]
fn a_device_that_refuses_writes_is_reported_and_nothing_is_written() {
    let rig = Rig::new("wdt", Board::Rak3401);
    let before = rig.flash();
    let dir = rig.backup("b1").unwrap();
    {
        let mut s = lock(&rig.sim);
        s.info.flags = FLAG_WRITE_DISABLED;
        s.info.wdt_ms = 100;
        s.flash[LFS + SECTOR] ^= 1;
    }
    let e = err(rig.restore(&dir, AppPlan::Default));
    assert!(e.contains("a watchdog of 100 ms"), "{e}");
    assert!(e.contains("flash maint again"), "{e}");
    let s = lock(&rig.sim);
    assert!(s.writes.is_empty());
    assert_eq!(s.mode, Mode::App);
    assert_eq!(
        s.flash[LFS + SECTOR] ^ before[LFS + SECTOR],
        1,
        "data left as it was"
    );
    drop(s);
    // Reads work with the flag set: a backup is still possible.
    rig.backup("b2").unwrap();
}

#[test]
fn reads_that_differ_fail_the_backup_and_the_app_goes_back() {
    let rig = Rig::new("corrupt", Board::Rak3401);
    let before = rig.flash();
    lock(&rig.sim).corrupt_read = Some(5);
    let e = err(rig.backup("b1"));
    assert!(e.contains("two reads differ"), "{e}");
    assert!(!rig.dir("b1").exists());
    let s = lock(&rig.sim);
    assert_eq!(s.mode, Mode::App);
    assert!(s.flash == before);
}

#[test]
fn bootloader_ids_of_other_boards_are_refused_and_unknown_ones_recorded() {
    let rig = Rig::new("ids", Board::Xiao);
    lock(&rig.sim).info_uf2 = info_text("RAK4631", "WisBlock_RAK4631-R");
    let e = err(rig.backup("b1"));
    assert!(
        e.contains("not a xiao-nrf52840") && e.contains("nothing was written"),
        "{e}"
    );
    assert!(lock(&rig.sim).flashed.is_empty());
    assert!(!rig.dir("b1").exists());

    lock(&rig.sim).info_uf2 = info_text("Mystery Board", "Mystery_Board_v9");
    let dir = rig.backup("b2").unwrap();
    let board = String::from_utf8(read(&dir, "board.txt")).unwrap();
    assert!(board.contains("board-id=Mystery_Board_v9"), "{board}");
}

#[test]
fn a_board_running_maint_or_without_an_app_cannot_be_backed_up() {
    let rig = Rig::new("nomaint", Board::Rak3401);
    let base = rig.base() as usize;
    lock(&rig.sim).flash[base..APP_LIMIT as usize].fill(0xFF);
    let e = err(rig.backup("b1"));
    assert!(e.contains("has no app"), "{e}");
    assert!(!rig.dir("b1").exists());

    // Put maint on the board by hand.
    let rig = Rig::new("onmaint", Board::Rak3401);
    let maint = fs::read(rig.root.join("fw-nrf/out").join(format!(
        "{}.uf2",
        crate::table::find(Board::Rak3401, Role::Maint).unwrap().bin
    )))
    .unwrap();
    {
        let mut s = lock(&rig.sim);
        s.mode = Mode::Bootloader;
        s.take_uf2(&maint).unwrap();
        assert_eq!(s.mode, Mode::Maint);
    }
    let e = err(rig.backup("b1"));
    assert!(e.contains("running the maint tool image"), "{e}");
}

#[test]
fn the_app_options() {
    let rig = Rig::new("apps", Board::Rak3401);
    let base = rig.base();
    let dir = rig.backup("b1").unwrap();
    let original = lock(&rig.sim).app();
    let b = base as usize;

    // --app none: the data is restored and the board waits in the bootloader.
    lock(&rig.sim).flash[LFS] ^= 1;
    rig.restore(&dir, AppPlan::None).unwrap();
    assert_eq!(lock(&rig.sim).mode, Mode::Bootloader);

    // --data-only: the app that was on the board stays (here, one made up for the test).
    {
        let mut s = lock(&rig.sim);
        s.mode = Mode::App;
        s.flash[b..b + 0x2000].copy_from_slice(&noise(77, 0x2000));
        s.flash[LFS] ^= 1;
    }
    let mine = lock(&rig.sim).app();
    rig.restore(&dir, AppPlan::Original).unwrap();
    assert!(lock(&rig.sim).app() == mine);
    assert_eq!(lock(&rig.sim).mode, Mode::App);

    // --image: only what the file holds, its pages cleaned up behind it.
    let img = rig.dir("img.uf2");
    fs::write(&img, image_uf2(base, &noise(55, 0x1800))).unwrap();
    rig.restore(&dir, AppPlan::Image(img.clone())).unwrap();
    {
        let s = lock(&rig.sim);
        let app = s.app();
        assert_eq!(app[..0x1800], noise(55, 0x1800)[..]);
        assert!(
            app[0x1800..0x6000].iter().all(|x| *x == 0xFF),
            "old pages erased"
        );
    }

    // --app <role>: from fw-nrf/out.
    let bin = crate::table::find(Board::Rak3401, Role::Companion)
        .unwrap()
        .stem(false);
    fs::write(
        rig.root.join(format!("fw-nrf/out/{bin}.uf2")),
        image_uf2(base, &noise(66, 0x4000)),
    )
    .unwrap();
    rig.restore(&dir, AppPlan::Role(Role::Companion)).unwrap();
    assert_eq!(lock(&rig.sim).app()[..0x4000], noise(66, 0x4000)[..]);
    let e = err(rig.restore(&dir, AppPlan::Role(Role::Repeater)));
    assert!(e.contains("build it first"), "{e}");

    // --app backup puts the original back.
    rig.restore(&dir, AppPlan::Backup).unwrap();
    assert!(lock(&rig.sim).app() == original);
}

#[test]
fn an_app_image_outside_the_app_area_is_refused_before_the_board_is_touched() {
    let rig = Rig::new("badimg", Board::Rak3401);
    let base = rig.base();
    let dir = rig.backup("b1").unwrap();
    let flashed = lock(&rig.sim).flashed.len();

    let block = |addr: u32| -> (u32, [u8; PAYLOAD]) { (addr, [7; PAYLOAD]) };
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "reaches the bond store",
            uf2::encode(&[block(base), block(0xD_0000)], uf2::FAMILY),
            "must stay below",
        ),
        (
            "reaches /lfs",
            uf2::encode(&[block(base), block(0xD_4000)], uf2::FAMILY),
            "must stay below",
        ),
        (
            "starts at the wrong base",
            uf2::encode(&[block(0x27000), block(0x27100)], uf2::FAMILY),
            "lowest address",
        ),
        (
            "has another family",
            uf2::encode(&[block(base)], 0x239A_0029),
            "family",
        ),
        ("is not a UF2", vec![1, 2, 3], "multiple of 512"),
        ("is empty", Vec::new(), "multiple of 512"),
        (
            "is all blank",
            uf2::encode(&[(base, [0xFF; PAYLOAD])], uf2::FAMILY),
            "empty",
        ),
    ];
    for (what, bytes, expect) in cases {
        let f = rig.dir("bad.uf2");
        fs::write(&f, bytes).unwrap();
        let e = err(rig.restore(&dir, AppPlan::Image(f)));
        assert!(e.contains(expect), "{what}: {e}");
        let s = lock(&rig.sim);
        assert_eq!(s.flashed.len(), flashed, "{what}: nothing flashed");
        assert!(s.writes.is_empty(), "{what}");
    }
    assert!(err(rig.restore(&dir, AppPlan::Image(rig.dir("missing.uf2")))).contains("cannot read"));
}

#[test]
fn recover_starts_from_the_drive_the_user_opened() {
    let rig = Rig::new("rec", Board::Rak3401);
    let before = rig.flash();
    let dir = rig.backup("b1").unwrap();
    {
        let mut s = lock(&rig.sim);
        s.flash[LFS + 5 * SECTOR] ^= 1;
        s.flash[BOND] ^= 1;
    }
    // Without the double-tap: refused, and the board is not touched (no 1200-baud touch).
    let flashed = lock(&rig.sim).flashed.len();
    let e = err(rig.restore_with(&dir, AppPlan::BackupOrNone, true));
    assert!(e.contains("double-tap reset"), "{e}");
    assert_eq!(lock(&rig.sim).flashed.len(), flashed);
    assert_eq!(lock(&rig.sim).mode, Mode::App);

    // The user double-taps: the drive is there.
    lock(&rig.sim).mode = Mode::Bootloader;
    rig.restore_with(&dir, AppPlan::BackupOrNone, true).unwrap();
    let s = lock(&rig.sim);
    assert_eq!(s.mode, Mode::App);
    assert!(s.flash == before);
}
