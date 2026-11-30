//! `cargo xtask nrf54 ...`: back up, flash, restore and recover the nRF54L15 over SWD.
//!
//! These are Rust ports of `fw-nrf/tools/nrf54-{backup,flash,recover}.sh` (and the parts of
//! `nrf54-common.sh` and `words2bin.py` they use). Contracts, as in the scripts:
//!
//! - every `probe-rs` command is pinned to one probe (`NRF54_PROBE`) and the nRF54L15, and runs
//!   with a time limit;
//! - nothing writes UICR (0x00FFD000) or anything outside the windows a command names;
//! - only `recover` erases the whole chip, and only after the backup has been verified.

pub mod args;
mod hash;
mod manifest;
mod probe;

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use args::{FlashTarget, Nrf54Command, RecoverImage};
use manifest::{
    BOND_ADDR, BOND_SIZE, FULL_ADDR, FULL_SIZE, LFS_ADDR, LFS_SIZE, MANIFEST, crc_hex, lists,
    make_manifest, read_regular, verify_manifest, write_private,
};
use probe::{Format, Probe, limit};

use crate::flash::run_bounded;
use crate::{Error, Result};

/// `POWER.GPREGRET[1]` (POWER_S 0x5010E000 + 0x504): the boot marker the next image would see.
const GPREGRET1_ADDR: u32 = 0x5010_E504;
/// The marker word of `.em_retained`: the fourth word of the block at 0x20039FE0. The three
/// clock words stay, so the clock carries across a reflash.
const MARKER_ADDR: u32 = 0x2003_9FEC;
/// Default seconds to wait before the attach check after a flash.
const ATTACH_WAIT_S: u64 = 60;

/// The backup windows: file name, address, size in bytes.
const REGIONS: [(&str, u32, u32); 3] = [
    ("lfs.bin", LFS_ADDR, LFS_SIZE),
    ("bond.bin", BOND_ADDR, BOND_SIZE),
    ("full.bin", FULL_ADDR, FULL_SIZE),
];

/// Runs one `nrf54` command.
pub fn run(root: &Path, cmd: &Nrf54Command) -> Result<()> {
    let probe = Probe::from_env()?;
    match cmd {
        Nrf54Command::Backup(dir) => backup(&probe, dir),
        Nrf54Command::Flash(target) => flash(&probe, root, target),
        Nrf54Command::Restore(dir) => restore(&probe, root, dir),
        Nrf54Command::Recover(dir, image) => {
            check_recover_program(
                std::env::var("PROBE_RS").ok().as_deref(),
                std::env::var("NRF54_TEST").ok().as_deref(),
            )?;
            recover(&probe, root, dir, *image)
        }
    }
}

/// A private (mode 700) directory that is removed, with its contents, when dropped.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn create_in(parent: &Path, prefix: &str) -> Result<PrivateDir> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        for n in 0..100u32 {
            let path = parent.join(format!(
                "{prefix}{}-{}",
                std::process::id(),
                nanos.wrapping_add(n)
            ));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(PrivateDir(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(Error::from(format!(
                        "cannot create {}: {e}",
                        path.display()
                    )));
                }
            }
        }
        Err(Error::from("cannot find a free temporary directory name"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs the image guard on an ELF (`--hex`: a HEX file): the unmodified `elf-guard.py`, so one
/// definition of the allowed windows serves the scripts and the xtask commands.
fn guard(root: &Path, hex: bool, file: &Path) -> Result<()> {
    let mut c = Command::new("python3");
    c.arg("-I").arg(root.join("fw-nrf/tools/elf-guard.py"));
    if hex {
        c.arg("--hex");
    }
    c.arg(file).stdin(Stdio::null());
    run_bounded(&mut c, limit::CHECK)
}

/// What git says about the backup directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitState {
    /// `git` is not installed.
    Missing,
    /// Not inside a git work tree.
    Outside,
    /// Inside a work tree, and git ignores the backup files.
    Ignored,
    /// Inside a work tree, and git would track the backup files.
    Tracked,
}

/// Backups hold private keys: refuse a directory git could track. Without git the tool cannot
/// tell, so it refuses unless `allow_no_git`.
fn git_verdict(state: GitState, allow_no_git: bool, dir: &Path) -> Result<()> {
    match state {
        GitState::Outside | GitState::Ignored => Ok(()),
        GitState::Tracked => Err(Error::from(format!(
            "{} is inside a git work tree and not ignored: backups hold private keys",
            dir.display()
        ))),
        GitState::Missing if allow_no_git => Ok(()),
        GitState::Missing => Err(Error::from(format!(
            "git not found, cannot tell whether {} is tracked (NRF54_ALLOW_NO_GIT=1 to override)",
            dir.display()
        ))),
    }
}

/// Runs `git` in `dir`; `None` if git is not installed, else whether it exited 0.
fn git_ok(dir: &Path, args: &[&std::ffi::OsStr]) -> Result<Option<bool>> {
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::from(format!("git: {e}"))),
    };
    let end = Instant::now() + Duration::from_secs(limit::CHECK);
    loop {
        if let Some(st) = child.try_wait()? {
            return Ok(Some(st.success()));
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.try_wait();
            return Err(Error::from("git did not finish in time"));
        }
        sleep(Duration::from_millis(20));
    }
}

fn git_state(dir: &Path) -> Result<GitState> {
    use std::ffi::OsStr;
    let inside = git_ok(
        dir,
        &["rev-parse".as_ref(), "--is-inside-work-tree".as_ref()],
    )?;
    match inside {
        None => Ok(GitState::Missing),
        Some(false) => Ok(GitState::Outside),
        Some(true) => {
            let probe_file = dir.join("lfs.bin");
            let args: [&OsStr; 4] = [
                "check-ignore".as_ref(),
                "-q".as_ref(),
                "--".as_ref(),
                probe_file.as_os_str(),
            ];
            Ok(if git_ok(dir, &args)? == Some(true) {
                GitState::Ignored
            } else {
                GitState::Tracked
            })
        }
    }
}

/// Removes the key-bearing files of an unfinished backup (no `.crc`) and the scratch directory.
struct BackupCleanup {
    out: PathBuf,
    tmp: Option<PrivateDir>,
    created: bool,
}

impl Drop for BackupCleanup {
    fn drop(&mut self) {
        self.tmp = None;
        if self.created && !self.out.join(MANIFEST).exists() {
            for (name, _, _) in REGIONS {
                let _ = fs::remove_file(self.out.join(name));
            }
        }
    }
}

fn backup(probe: &Probe, out: &Path) -> Result<()> {
    probe.check()?;
    if out.exists() {
        if !out.is_dir() {
            return Err(Error::from(format!(
                "{} exists and is not a directory",
                out.display()
            )));
        }
        if fs::read_dir(out)?.next().is_some() {
            return Err(Error::from(format!(
                "{} is not empty; refusing to mix backups",
                out.display()
            )));
        }
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(out)?;
    fs::set_permissions(out, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let mut cleanup = BackupCleanup {
        out: out.to_path_buf(),
        tmp: None,
        created: true,
    };
    // Absolute, so git sees the real location whatever the working directory is.
    let abs = fs::canonicalize(out)?;
    git_verdict(
        git_state(&abs)?,
        std::env::var("NRF54_ALLOW_NO_GIT").as_deref() == Ok("1"),
        out,
    )?;
    if !probe.has_read() {
        return Err(Error::from("this probe-rs has no 'read' subcommand"));
    }

    let tmp = PrivateDir::create_in(&abs, ".tmp.")?;
    let tmp_path = tmp.path().to_path_buf();
    cleanup.tmp = Some(tmp);
    for (name, addr, size) in REGIONS {
        let words = size / 4;
        eprintln!("reading {name} ({words} words at {addr:#X}), twice");
        let a = probe.read_words(addr, words)?;
        let b = probe.read_words(addr, words)?;
        if a != b {
            return Err(Error::from(format!(
                "{name}: two reads differ ({} vs {})",
                crc_hex(&a),
                crc_hex(&b)
            )));
        }
        write_private(&tmp_path.join(name), &a)?;
    }
    for (name, _, _) in REGIONS {
        fs::rename(tmp_path.join(name), abs.join(name))?;
    }
    // The manifest goes in last: a partial backup has no .crc and recover refuses it.
    make_manifest(&abs, &["lfs.bin", "bond.bin", "full.bin"])?;
    verify_manifest(&abs).map_err(|_| Error::from("manifest does not verify"))?;
    eprintln!("backup ok: {}", out.display());
    Ok(())
}

/// Seconds of `NRF54_ATTACH_WAIT_S` (unset or empty: 60).
fn attach_wait(value: Option<&str>) -> Result<u64> {
    match value {
        None | Some("") => Ok(ATTACH_WAIT_S),
        Some(v) if v.bytes().all(|c| c.is_ascii_digit()) => v
            .parse()
            .map_err(|_| Error::from("NRF54_ATTACH_WAIT_S must be a number of seconds")),
        Some(_) => Err(Error::from(
            "NRF54_ATTACH_WAIT_S must be a number of seconds",
        )),
    }
}

/// Clears the leftover boot marker, `POWER.GPREGRET[1]` and its copy in the retained RAM, by RAM
/// and POWER register writes only, never UICR.
fn clear_boot_marker(probe: &Probe) -> Result<()> {
    probe.write_word(GPREGRET1_ADDR, 0)?;
    probe.write_word(MARKER_ADDR, 0)
}

fn flash(probe: &Probe, root: &Path, target: &FlashTarget) -> Result<()> {
    let elf = match target {
        FlashTarget::Elf(p) => p.clone(),
        FlashTarget::Image(img, dev) => {
            let p = root.join(format!("fw-nrf/out/{}.elf", img.stem(*dev)));
            if !p.is_file() {
                return Err(Error::from(format!(
                    "{}: no such file; run `cargo xtask build {} {}{}` first",
                    p.display(),
                    img.board,
                    img.role,
                    if *dev { " --dev" } else { "" }
                )));
            }
            p
        }
    };
    if !elf.is_file() {
        return Err(Error::from(format!("{}: no such file", elf.display())));
    }
    let wait_s = attach_wait(std::env::var("NRF54_ATTACH_WAIT_S").ok().as_deref())?;

    // Guard and flash the same bytes: a copy nobody else can replace between the two.
    let tmp = PrivateDir::create_in(&std::env::temp_dir(), "xtask-nrf54-")?;
    let copy = tmp.path().join("image.elf");
    write_private(&copy, &fs::read(&elf)?)?;
    guard(root, false, &copy)
        .map_err(|e| Error::from(format!("elf-guard refused {}: {e}", elf.display())))?;
    probe.check()?;
    probe.download(Format::Elf, &copy)?;
    clear_boot_marker(probe)?;
    probe.reset()?;
    sleep(Duration::from_secs(wait_s));
    probe.read_words(0, 1).map_err(|_| {
        Error::from(format!(
            "flashed, but the target cannot be attached after {wait_s}s (SWD unreachable in idle)"
        ))
    })?;
    eprintln!("flash ok, attach ok after {wait_s}s");
    Ok(())
}

/// Copies the backup files into a private directory and verifies the manifest on the copies, so
/// what is verified is what is written.
fn private_verified_copy(dir: &Path) -> Result<PrivateDir> {
    if !dir.is_dir() {
        return Err(Error::from(format!("{}: not a directory", dir.display())));
    }
    let tmp = PrivateDir::create_in(&std::env::temp_dir(), "xtask-nrf54-")?;
    for name in [MANIFEST, "lfs.bin", "bond.bin", "full.bin", "stock.hex"] {
        let src = dir.join(name);
        match fs::symlink_metadata(&src) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(Error::from(format!(
                    "{} is a symlink; refusing",
                    src.display()
                )));
            }
            Ok(m) if !m.is_file() => {
                return Err(Error::from(format!(
                    "{} is not a regular file",
                    src.display()
                )));
            }
            Ok(_) => write_private(&tmp.path().join(name), &read_regular(&src)?)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::from(format!("{}: {e}", src.display()))),
        }
    }
    // The gate: nothing touches the board before this passes.
    verify_manifest(tmp.path())
        .map_err(|e| Error::from(format!("backup does not verify; refusing ({e})")))?;
    Ok(tmp)
}

/// Puts the backup's raw `full.bin` window back at its base address, with sector erase only: no
/// whole-chip erase, so nothing outside `0x0..0x165000` is touched and UICR never is.
fn restore(probe: &Probe, _root: &Path, dir: &Path) -> Result<()> {
    let tmp = private_verified_copy(dir)?;
    if !lists(tmp.path(), "full.bin")? {
        return Err(Error::from("restore: full.bin is not in the manifest"));
    }
    probe.check()?;
    probe.download(Format::Bin(FULL_ADDR), &tmp.path().join("full.bin"))?;
    clear_boot_marker(probe)?;
    probe.reset()?;
    eprintln!("restore ok: full.bin written and verified");
    Ok(())
}

/// One step of `recover`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Erase the whole chip.
    EraseAll,
    /// Download a file of the verified copy, with readback verify.
    Download(Format, &'static str),
    /// Read `/lfs` back and compare with `lfs.bin`.
    CheckLfs,
    /// Reset the target.
    Reset,
    /// Tell the user something.
    Note(&'static str),
}

/// The steps of `recover`, in order. `/lfs` goes last, so nothing else can overwrite it.
fn recover_plan(image: RecoverImage) -> Vec<Step> {
    let mut plan = vec![Step::EraseAll];
    match image {
        RecoverImage::StockHex => plan.push(Step::Download(Format::Hex, "stock.hex")),
        RecoverImage::Full => plan.push(Step::Download(Format::Bin(FULL_ADDR), "full.bin")),
        RecoverImage::None => plan.push(Step::Note(
            "no stock image restored (no --stock-hex, no --restore-full): flash one before booting",
        )),
    }
    plan.extend([
        Step::Download(Format::Bin(LFS_ADDR), "lfs.bin"),
        Step::CheckLfs,
        Step::Reset,
    ]);
    plan
}

/// `recover` refuses a `PROBE_RS` other than `probe-rs` unless `NRF54_TEST=1`.
fn check_recover_program(probe_rs: Option<&str>, test: Option<&str>) -> Result<()> {
    match probe_rs {
        Some(p) if !p.is_empty() && p != "probe-rs" && test != Some("1") => {
            Err(Error::from("refusing a non-default PROBE_RS"))
        }
        _ => Ok(()),
    }
}

fn recover(probe: &Probe, root: &Path, dir: &Path, image: RecoverImage) -> Result<()> {
    let tmp = private_verified_copy(dir)?;
    let t = tmp.path();
    match image {
        RecoverImage::Full if !lists(t, "full.bin")? => {
            return Err(Error::from(
                "--restore-full: full.bin is not in the manifest",
            ));
        }
        RecoverImage::StockHex => {
            if !lists(t, "stock.hex")? {
                return Err(Error::from("--stock-hex: stock.hex is not in the manifest"));
            }
            guard(root, true, &t.join("stock.hex"))
                .map_err(|_| Error::from("elf-guard refused stock.hex"))?;
        }
        _ => {}
    }
    probe.check()?;
    for step in recover_plan(image) {
        match step {
            Step::EraseAll => probe.erase_all()?,
            Step::Download(fmt, name) => probe.download(fmt, &t.join(name))?,
            Step::CheckLfs => {
                let back = probe.read_words(LFS_ADDR, LFS_SIZE / 4)?;
                if back != read_regular(&t.join("lfs.bin"))? {
                    return Err(Error::from("/lfs readback differs from the backup"));
                }
            }
            Step::Reset => probe.reset()?,
            Step::Note(msg) => eprintln!("{msg}"),
        }
    }
    eprintln!("recover ok: /lfs restored and verified");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_verdicts() {
        let d = Path::new("/b/x");
        assert!(git_verdict(GitState::Outside, false, d).is_ok());
        assert!(git_verdict(GitState::Ignored, false, d).is_ok());
        let e = git_verdict(GitState::Tracked, true, d)
            .unwrap_err()
            .to_string();
        assert!(e.contains("inside a git work tree and not ignored"), "{e}");
        let e = git_verdict(GitState::Missing, false, d)
            .unwrap_err()
            .to_string();
        assert!(e.contains("NRF54_ALLOW_NO_GIT=1"), "{e}");
        assert!(git_verdict(GitState::Missing, true, d).is_ok());
    }

    #[test]
    fn git_state_of_real_directories() {
        let base = std::env::temp_dir().join(format!("xtask-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("plain")).unwrap();
        fs::create_dir_all(base.join("repo/ign")).unwrap();
        fs::create_dir_all(base.join("repo/trk")).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(base.join("repo"))
                .args(args)
                .stdout(Stdio::null())
                .status()
                .map(|s| s.success())
        };
        if !matches!(git(&["init", "-q"]), Ok(true)) {
            return; // no git here: nothing to test
        }
        fs::write(base.join("repo/.gitignore"), "ign/\n").unwrap();
        assert_eq!(git_state(&base.join("plain")).unwrap(), GitState::Outside);
        assert_eq!(
            git_state(&base.join("repo/ign")).unwrap(),
            GitState::Ignored
        );
        assert_eq!(
            git_state(&base.join("repo/trk")).unwrap(),
            GitState::Tracked
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn attach_wait_parsing() {
        assert_eq!(attach_wait(None).unwrap(), 60);
        assert_eq!(attach_wait(Some("")).unwrap(), 60);
        assert_eq!(attach_wait(Some("0")).unwrap(), 0);
        assert_eq!(attach_wait(Some("7")).unwrap(), 7);
        for bad in ["-1", "5s", " 5", "99999999999999999999999"] {
            assert!(attach_wait(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn recover_plan_orders_the_steps() {
        use Step::*;
        assert_eq!(
            recover_plan(RecoverImage::StockHex),
            [
                EraseAll,
                Download(Format::Hex, "stock.hex"),
                Download(Format::Bin(LFS_ADDR), "lfs.bin"),
                CheckLfs,
                Reset
            ]
        );
        assert_eq!(
            recover_plan(RecoverImage::Full)[1],
            Download(Format::Bin(0), "full.bin")
        );
        let none = recover_plan(RecoverImage::None);
        assert!(matches!(none[1], Note(m) if m.contains("flash one before booting")));
        // /lfs is the last write, and every plan erases first.
        for image in [
            RecoverImage::None,
            RecoverImage::Full,
            RecoverImage::StockHex,
        ] {
            let p = recover_plan(image);
            assert_eq!(p[0], EraseAll);
            assert_eq!(p[p.len() - 3], Download(Format::Bin(LFS_ADDR), "lfs.bin"));
            assert_eq!(p.iter().filter(|s| **s == EraseAll).count(), 1);
        }
    }

    #[test]
    fn no_write_reaches_uicr() {
        const UICR: u32 = 0x00FF_D000;
        for (_, addr, size) in REGIONS {
            assert!(addr + size <= UICR);
        }
        const { assert!(GPREGRET1_ADDR > 0x5000_0000 && MARKER_ADDR >= 0x2000_0000) };
        const { assert!(MARKER_ADDR < 0x2004_0000) };
    }

    #[test]
    fn recover_refuses_a_foreign_probe_rs() {
        assert!(check_recover_program(None, None).is_ok());
        assert!(check_recover_program(Some(""), None).is_ok());
        assert!(check_recover_program(Some("probe-rs"), None).is_ok());
        let e = check_recover_program(Some("/x/stub"), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("non-default PROBE_RS"));
        assert!(check_recover_program(Some("/x/stub"), Some("0")).is_err());
        assert!(check_recover_program(Some("/x/stub"), Some("1")).is_ok());
    }

    #[test]
    fn unverified_backups_are_refused_before_any_probe_use() {
        let d = std::env::temp_dir().join(format!("xtask-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let err = |d: &Path| {
            private_verified_copy(d)
                .err()
                .map(|e| e.to_string())
                .unwrap()
        };
        assert!(err(&d.join("missing")).contains("not a directory"));
        assert!(err(&d).contains("does not verify"));
        fs::write(d.join("lfs.bin"), vec![1u8; LFS_SIZE as usize]).unwrap();
        make_manifest(&d, &["lfs.bin"]).unwrap();
        assert!(private_verified_copy(&d).is_ok());
        // A symlinked window and a wrong-size window are refused.
        fs::write(d.join("real"), vec![0u8; BOND_SIZE as usize]).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("bond.bin")).unwrap();
        assert!(err(&d).contains("symlink"));
        fs::remove_file(d.join("bond.bin")).unwrap();
        // A file the manifest does not list is not trusted: restore and recover check `lists`.
        fs::write(d.join("full.bin"), [0u8; 16]).unwrap();
        let tmp = private_verified_copy(&d).unwrap();
        assert!(!lists(tmp.path(), "full.bin").unwrap());
        // A listed file that was changed after the backup is refused.
        fs::write(d.join("lfs.bin"), vec![2u8; LFS_SIZE as usize]).unwrap();
        assert!(err(&d).contains("SHA-256 mismatch"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn private_dir_is_private_and_removed() {
        let p = {
            let d = PrivateDir::create_in(&std::env::temp_dir(), "xtask-pd-").unwrap();
            let mode = std::os::unix::fs::MetadataExt::mode(&fs::metadata(d.path()).unwrap());
            assert_eq!(mode & 0o777, 0o700);
            fs::write(d.path().join("f"), b"x").unwrap();
            d.path().to_path_buf()
        };
        assert!(!p.exists());
    }
}
