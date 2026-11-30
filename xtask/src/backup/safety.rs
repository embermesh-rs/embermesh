//! What keeps backup files safe: private scratch directories that are removed on exit and on
//! Ctrl-C, the git check (backups hold private keys), and the private file helpers.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::manifest::MANIFEST;
use super::probe::limit;
use crate::{Error, Result};

/// What an interrupt must remove, like the scripts' `trap ... EXIT`.
enum Cleanup {
    /// A scratch directory, with its contents.
    Dir(PathBuf),
    /// The key-bearing files of an unfinished backup: removed unless `unless` exists.
    Files {
        files: Vec<PathBuf>,
        unless: PathBuf,
    },
}

impl Cleanup {
    fn run(&self) {
        match self {
            Cleanup::Dir(p) => {
                let _ = fs::remove_dir_all(p);
            }
            Cleanup::Files { files, unless } => {
                if !unless.exists() {
                    for f in files {
                        let _ = fs::remove_file(f);
                    }
                }
            }
        }
    }
}

/// Everything to clean up if the process is interrupted (`Drop` does not run on Ctrl-C).
static PENDING: Mutex<Vec<(u64, Cleanup)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn pending() -> std::sync::MutexGuard<'static, Vec<(u64, Cleanup)>> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn register(c: Cleanup) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    pending().push((id, c));
    id
}

fn unregister(id: u64) {
    pending().retain(|(i, _)| *i != id);
}

/// Runs and forgets the pending cleanups whose id `wanted` accepts.
fn cleanup_where(wanted: impl Fn(u64) -> bool) {
    let (run, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut *pending())
        .into_iter()
        .partition(|(id, _)| wanted(*id));
    pending().extend(keep);
    for (_, c) in run {
        c.run();
    }
}

/// Runs and forgets every pending cleanup.
fn cleanup_all() {
    cleanup_where(|_| true);
}

/// What the signal handler runs, limited to the cleanups of paths below `root`: the registry is
/// process-wide, and tests running in parallel have live entries of their own in it.
#[cfg(test)]
pub(super) fn cleanup_under(root: &Path) {
    let (run, keep): (Vec<_>, Vec<_>) =
        std::mem::take(&mut *pending())
            .into_iter()
            .partition(|(_, c)| match c {
                Cleanup::Dir(p) => p.starts_with(root),
                Cleanup::Files { files, .. } => files.iter().all(|f| f.starts_with(root)),
            });
    pending().extend(keep);
    for (_, c) in run {
        c.run();
    }
}

/// On SIGINT and SIGTERM: clean up, then exit with the shell's status for the signal.
pub fn install_signal_cleanup() -> Result<()> {
    ctrlc::set_handler(|| {
        cleanup_all();
        std::process::exit(130);
    })
    .map_err(|e| Error::from(format!("cannot install the interrupt handler: {e}")))
}

/// A private (mode 700) directory that is removed, with its contents, when dropped.
pub struct PrivateDir(PathBuf, u64);

impl PrivateDir {
    /// Creates a new directory below `parent`, named from `prefix`.
    pub fn create_in(parent: &Path, prefix: &str) -> Result<PrivateDir> {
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
                Ok(()) => {
                    let id = register(Cleanup::Dir(path.clone()));
                    return Ok(PrivateDir(path, id));
                }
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

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        unregister(self.1);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// What git says about the backup directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitState {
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
pub fn git_verdict(state: GitState, allow_no_git: bool, dir: &Path) -> Result<()> {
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

/// Whether `dir` or a parent holds a `.git` (a directory, or the file of a worktree).
fn has_git_marker(dir: &Path) -> bool {
    dir.ancestors().any(|d| d.join(".git").exists())
}

/// Asks git whether it would track the backup files in `dir`.
pub fn git_state(dir: &Path) -> Result<GitState> {
    use std::ffi::OsStr;
    let inside = git_ok(
        dir,
        &["rev-parse".as_ref(), "--is-inside-work-tree".as_ref()],
    )?;
    match inside {
        None => Ok(GitState::Missing),
        // rev-parse fails inside a broken repository too (exit 128 with a `.git` present, for
        // example a corrupt or unsafe-owner repository): that is not "outside", so refuse.
        Some(false) if has_git_marker(dir) => Ok(GitState::Tracked),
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
pub struct BackupCleanup {
    out: PathBuf,
    names: Vec<&'static str>,
    /// The scratch directory, removed with this guard.
    pub tmp: Option<PrivateDir>,
    id: u64,
}

impl BackupCleanup {
    /// Guards the files `names` of the backup in `out`.
    pub fn new(out: &Path, names: Vec<&'static str>) -> BackupCleanup {
        let id = register(Cleanup::Files {
            files: names.iter().map(|n| out.join(n)).collect(),
            unless: out.join(MANIFEST),
        });
        BackupCleanup {
            out: out.to_path_buf(),
            names,
            tmp: None,
            id,
        }
    }
}

impl Drop for BackupCleanup {
    fn drop(&mut self) {
        unregister(self.id);
        self.tmp = None;
        if !self.out.join(MANIFEST).exists() {
            for name in &self.names {
                let _ = fs::remove_file(self.out.join(name));
            }
        }
    }
}

/// Reads a regular file; a symlink at `path` is refused, and the opened file must be the one
/// that was checked.
pub fn read_regular(path: &Path) -> Result<Vec<u8>> {
    read_regular_max(path, u64::MAX - 1)
}

/// Like [`read_regular`], but a file longer than `max` bytes is refused (the read stops at
/// `max + 1`, so a file that grows while it is read cannot fill memory).
pub fn read_regular_max(path: &Path, max: u64) -> Result<Vec<u8>> {
    let cannot =
        |e: &dyn std::fmt::Display| Error::from(format!("cannot open {}: {e}", path.display()));
    let link = fs::symlink_metadata(path).map_err(|e| cannot(&e))?;
    if link.file_type().is_symlink() {
        return Err(cannot(&"is a symlink"));
    }
    let f = File::open(path).map_err(|e| cannot(&e))?;
    let meta = f.metadata().map_err(|e| cannot(&e))?;
    if !meta.is_file() {
        return Err(Error::from(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    if (meta.dev(), meta.ino()) != (link.dev(), link.ino()) {
        return Err(cannot(&"changed while opening"));
    }
    let mut data = Vec::new();
    f.take(max.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|e| cannot(&e))?;
    if data.len() as u64 > max {
        return Err(cannot(&format!("longer than {max} bytes")));
    }
    Ok(data)
}

/// Creates `path` exclusively with mode 600 and writes `data`.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::from(format!("cannot create {}: {e}", path.display())))?;
    f.write_all(data)
        .and_then(|()| f.sync_all())
        .map_err(|e| Error::from(format!("cannot write {}: {e}", path.display())))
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
        // A `.git` that git cannot read is not "outside": refuse.
        fs::create_dir_all(base.join("plain/broken/.git")).unwrap();
        assert_eq!(
            git_state(&base.join("plain/broken")).unwrap(),
            GitState::Tracked
        );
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
    fn an_interrupt_removes_scratch_dirs_and_unfinished_backup_files() {
        let base = std::env::temp_dir().join(format!("xtask-sig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let scratch = PrivateDir::create_in(&base, ".tmp.").unwrap();
        fs::write(scratch.path().join("full.bin"), b"key").unwrap();
        let keep = scratch.path().to_path_buf();
        let _backup = BackupCleanup::new(&base, vec!["lfs.bin", "bond.bin", "full.bin"]);
        fs::write(base.join("lfs.bin"), b"key").unwrap();
        // What the signal handler runs, limited to this test's entries: the registry is
        // process-wide, and other tests running in parallel have live scratch dirs in it.
        let mine = [scratch.1, _backup.id];
        cleanup_where(|id| mine.contains(&id));
        assert!(!keep.exists(), "scratch directory removed");
        assert!(
            !base.join("lfs.bin").exists(),
            "unfinished backup file removed"
        );
        // With a manifest the backup is finished and stays.
        let done = BackupCleanup::new(&base, vec!["lfs.bin"]);
        fs::write(base.join("lfs.bin"), b"ok").unwrap();
        fs::write(base.join(MANIFEST), b"").unwrap();
        let mine = [done.id];
        cleanup_where(|id| mine.contains(&id));
        assert!(base.join("lfs.bin").exists());
        drop(done);
        drop(scratch);
        fs::remove_dir_all(&base).unwrap();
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
