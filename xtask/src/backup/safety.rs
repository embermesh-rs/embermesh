//! What keeps backup files safe: private scratch directories that are removed on exit and on
//! Ctrl-C, the git check (backups hold private keys), the output directory of a backup (files
//! staged privately, manifest last), and the private file helpers.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::layout::Layout;
use super::manifest::{
    BOARD_FILE, MANIFEST, board_text_from, check_board, device_fits, make_manifest, valid_device,
    verify_manifest,
};
use super::probe::limit;
use crate::platform::{self, DirGuard};
use crate::{Error, Result};

/// What an interrupt must remove, like the scripts' `trap ... EXIT`.
enum Cleanup {
    /// A scratch directory, with its contents. The guard holds it until it is removed; it is kept
    /// here so that the signal handler can let it go too.
    Dir(PathBuf, DirGuard),
    /// The key-bearing files of an unfinished backup: removed unless `unless` exists.
    Files {
        files: Vec<PathBuf>,
        unless: PathBuf,
    },
}

impl Cleanup {
    fn run(self) {
        match self {
            Cleanup::Dir(p, guard) => {
                guard.release();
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
                Cleanup::Dir(p, _) => p.starts_with(root),
                Cleanup::Files { files, .. } => files.iter().all(|f| f.starts_with(root)),
            });
    pending().extend(keep);
    for (_, c) in run {
        c.run();
    }
}

/// The child processes that are running now (`espflash`, `probe-rs`): the signal handler kills
/// them, so a SIGTERM to this process does not leave a flash tool writing on its own.
static RUNNING: Mutex<Vec<(u64, Arc<Mutex<Child>>)>> = Mutex::new(Vec::new());

fn running() -> std::sync::MutexGuard<'static, Vec<(u64, Arc<Mutex<Child>>)>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A child process that the signal handler kills and reaps. It is forgotten when dropped.
pub struct Tracked {
    child: Arc<Mutex<Child>>,
    id: u64,
}

impl Tracked {
    /// Starts tracking `child`.
    pub fn new(child: Child) -> Tracked {
        let child = Arc::new(Mutex::new(child));
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        running().push((id, Arc::clone(&child)));
        Tracked { child, id }
    }

    /// `Child::try_wait`.
    pub fn try_wait(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait()
    }

    /// Takes the piped stdout of the child.
    pub fn take_stdout(&self) -> Option<std::process::ChildStdout> {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stdout
            .take()
    }

    /// Kills the child and reaps it if it has exited (one non-blocking wait: a wedged tty can
    /// keep a process unreapable, and the tool must not hang on it).
    pub fn kill(&self) {
        let mut c = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = c.kill();
        let _ = c.try_wait();
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        running().retain(|(i, _)| *i != self.id);
    }
}

/// Kills and reaps every tracked child.
fn kill_running() {
    for (_, c) in running().iter() {
        let mut c = c.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = c.kill();
        // Reap it, but never hang on a process that cannot be reaped.
        for _ in 0..50 {
            if !matches!(c.try_wait(), Ok(None)) {
                break;
            }
            sleep(Duration::from_millis(10));
        }
    }
}

/// Kills the running tool and cleans up, once. A second caller waits until the first is done, so
/// neither ends the process under the other.
fn stop_and_clean() {
    static DONE: Once = Once::new();
    DONE.call_once(|| {
        kill_running();
        cleanup_all();
    });
}

/// On SIGINT and SIGTERM: kill the running tool, clean up, then exit with the shell's status for
/// the signal. On Windows also when the console window is closed; there it is done before the system
/// is answered, as the process ends right after. (At a logoff or shutdown Windows may end the process
/// without telling it.)
pub fn install_signal_cleanup() -> Result<()> {
    let cannot = |e: &dyn std::fmt::Display| {
        Error::from(format!("cannot install the interrupt handler: {e}"))
    };
    ctrlc::set_handler(|| {
        stop_and_clean();
        std::process::exit(130);
    })
    .map_err(|e| cannot(&e))?;
    // After the handler above, which would take these events too and answer at once.
    platform::on_session_end(stop_and_clean).map_err(|e| cannot(&e))
}

/// A private directory (mode 700; on Windows open to the user and the system only) that is
/// removed, with its contents, when dropped. Until then it is held where it is ([`DirGuard`]).
#[derive(Debug)]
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
            match platform::create_held_dir(&path) {
                Ok(guard) => {
                    let id = register(Cleanup::Dir(path.clone(), guard));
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
        // This lets the directory go too.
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
            "git not found, cannot tell whether {} is tracked (EMBERMESH_ALLOW_NO_GIT=1 to \
             override)",
            dir.display()
        ))),
    }
}

/// The environment variable that accepts a backup directory when git is missing.
pub const ALLOW_NO_GIT: &str = "EMBERMESH_ALLOW_NO_GIT";
/// Its older name, still honoured when the new one is unset.
pub const ALLOW_NO_GIT_OLD: &str = "NRF54_ALLOW_NO_GIT";

/// Whether the values of [`ALLOW_NO_GIT`] (`new`) and [`ALLOW_NO_GIT_OLD`] (`old`) accept a
/// missing git. A set new name decides alone; the old one counts only when the new is unset.
pub fn allow_no_git(new: Option<&str>, old: Option<&str>) -> bool {
    match new {
        Some(v) => v == "1",
        None => old == Some("1"),
    }
}

/// [`allow_no_git`] from the environment.
pub fn allow_no_git_from_env() -> bool {
    let var = |k: &str| std::env::var(k).ok();
    allow_no_git(
        var(ALLOW_NO_GIT).as_deref(),
        var(ALLOW_NO_GIT_OLD).as_deref(),
    )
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

/// The most bytes of `.crc` and `board.txt` that are read.
pub const TEXT_MAX: u64 = 64 * 1024;

/// A private scratch directory (a dot directory) inside `dir`, a backup directory the user chose
/// and keeps private. It is not made beside it: that place may be a tracked git tree, and a
/// directory killed by SIGKILL would be left there with key copies in it.
pub fn private_in(dir: &Path) -> Result<PrivateDir> {
    PrivateDir::create_in(dir, ".xtask-scratch.")
}

/// Copies the backup `dir` into a new private directory in `parent`, verifies the manifest and
/// `board.txt` on the copies, and returns the copy and the `device` line of `board.txt`. Only the
/// manifest, `board.txt` and the files `names` are copied, each capped at its size in the layout;
/// a symlink or a file that is not regular is refused. What is verified is what is then used.
///
/// # Errors
///
/// `dir` is not a directory, a file cannot be read safely, or the backup does not verify or does
/// not belong to this board.
pub fn copy_verified(
    dir: &Path,
    l: &Layout,
    names: &[&str],
    parent: &Path,
    prefix: &str,
) -> Result<(PrivateDir, Option<String>)> {
    if !dir.is_dir() {
        return Err(Error::from(format!("{}: not a directory", dir.display())));
    }
    let tmp = PrivateDir::create_in(parent, prefix)?;
    let cap = |name: &str| {
        l.file(name)
            .and_then(|f| f.size)
            .map_or(TEXT_MAX, u64::from)
            .max(1)
    };
    for name in [MANIFEST, BOARD_FILE]
        .into_iter()
        .chain(names.iter().copied())
    {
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
            Ok(_) => write_private(&tmp.path().join(name), &read_regular_max(&src, cap(name))?)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::from(format!("{}: {e}", src.display()))),
        }
    }
    // The gate: nothing touches the board before this passes.
    verify_manifest(tmp.path(), l)
        .map_err(|e| Error::from(format!("backup does not verify; refusing ({e})")))?;
    let device = check_board(tmp.path(), l)?;
    Ok((tmp, device))
}

/// A backup belongs to the node it was read from: its identity is in `/lfs`. Putting it on
/// another node gives two nodes one identity, so that needs `--clone-identity`. `me` is the id
/// of the node in the form `board.txt` records it.
///
/// # Errors
///
/// The backup is from another node, or does not say, and `clone` is not set.
pub fn check_device(device: Option<&str>, me: &str, clone: bool) -> Result<()> {
    let problem = match device {
        Some(d) if d == me => return Ok(()),
        Some(d) if valid_device(d) => {
            format!("this backup was read from node {d}, not from {me}")
        }
        _ => "this backup does not say which node it was read from (board.txt has no device \
              id)"
        .to_owned(),
    };
    if clone {
        eprintln!(
            "warning: {problem}. --clone-identity: after this, two nodes will share one identity \
             (the same key); the mesh will not tell them apart"
        );
        return Ok(());
    }
    Err(Error::from(format!(
        "{problem}; restoring it would give two nodes one identity. Nothing was touched. To do it \
         anyway, run again with --clone-identity"
    )))
}

/// A new backup directory: files go into a private scratch directory first and move into place
/// when the data is verified; the manifest comes last. An unfinished one is removed, on error and
/// on Ctrl-C.
pub struct OutDir {
    abs: PathBuf,
    cleanup: Option<BackupCleanup>,
    tmp: PathBuf,
    staged: Vec<&'static str>,
    created: bool,
    /// Holds the directory `abs` while it is used.
    guard: Option<DirGuard>,
}

impl OutDir {
    /// Creates (or takes, if it is empty) the directory `out`, checks it with git, and makes the
    /// scratch directory. `names` are the files a backup may hold, removed again if it does not
    /// finish.
    pub fn prepare(out: &Path, names: Vec<&'static str>, allow_no_git: bool) -> Result<OutDir> {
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
        let created = !out.exists();
        platform::create_private_dir_all(out)?;
        let guard = platform::make_private(out)?;
        // Absolute, so git sees the real location whatever the working directory is.
        let abs = platform::canonicalize(out)?;
        guard.check(&abs)?;
        let mut dir = OutDir {
            cleanup: Some(BackupCleanup::new(&abs, names)),
            tmp: PathBuf::new(),
            abs,
            staged: Vec::new(),
            created,
            guard: Some(guard),
        };
        git_verdict(git_state(&dir.abs)?, allow_no_git, out)?;
        let tmp = PrivateDir::create_in(&dir.abs, ".tmp.")?;
        dir.tmp = tmp.path().to_path_buf();
        if let Some(c) = dir.cleanup.as_mut() {
            c.tmp = Some(tmp);
        }
        Ok(dir)
    }

    /// The private scratch directory, removed with this value (and on Ctrl-C).
    pub fn scratch(&self) -> &Path {
        &self.tmp
    }

    /// Writes one file into the scratch directory.
    pub fn stage(&mut self, name: &'static str, data: &[u8]) -> Result<()> {
        write_private(&self.tmp.join(name), data)?;
        self.staged.push(name);
        Ok(())
    }

    /// Moves the staged files into place, then writes `board.txt` and, last, the manifest.
    /// `device` is the id of the node the data was read from; one `board.txt` cannot record is
    /// refused, so a backup is never left without it.
    pub fn finish(self, l: &Layout, source: &str, device: &str) -> Result<PathBuf> {
        self.finish_with(l, source, device, verify_manifest)
    }

    /// [`OutDir::finish`] with the final check as a parameter. A backup that does not verify is
    /// removed, manifest first, so nothing that looks finished stays behind.
    pub fn finish_with(
        self,
        l: &Layout,
        source: &str,
        device: &str,
        verify: fn(&Path, &Layout) -> Result<()>,
    ) -> Result<PathBuf> {
        if !device_fits(l, device) {
            return Err(Error::from(format!(
                "`{device}` cannot be recorded as the id of the node in {BOARD_FILE}; the backup \
                 was removed"
            )));
        }
        for name in &self.staged {
            fs::rename(self.tmp.join(name), self.abs.join(name))?;
        }
        write_private(
            &self.abs.join(BOARD_FILE),
            board_text_from(l, source, Some(device)).as_bytes(),
        )?;
        let mut names: Vec<&str> = self.staged.clone();
        names.push(BOARD_FILE);
        make_manifest(&self.abs, l, &names)?;
        if verify(&self.abs, l).is_err() {
            // Without the manifest, dropping `self` removes every file of the backup.
            let _ = fs::remove_file(self.abs.join(MANIFEST));
            return Err(Error::from(
                "the manifest of the new backup does not verify; the backup was removed",
            ));
        }
        Ok(self.abs.clone())
    }
}

impl Drop for OutDir {
    fn drop(&mut self) {
        // Removes the unfinished files, then the directory if this run made it and it is empty.
        drop(self.cleanup.take());
        if let Some(guard) = self.guard.take() {
            guard.release();
        }
        if self.created && !self.abs.join(MANIFEST).exists() {
            let _ = fs::remove_dir(&self.abs);
        }
    }
}

/// `<dir>.before-<stamp>`, next to `dir`: where a restore puts the board as it was.
pub fn safety_dir_for(dir: &Path, stamp: &str) -> PathBuf {
    let mut name = dir
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "backup".into());
    name.push(format!(".before-{stamp}"));
    dir.with_file_name(name)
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
    let f = platform::open_regular(path)?;
    let mut data = Vec::new();
    f.take(max.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|e| cannot(&e))?;
    if data.len() as u64 > max {
        return Err(cannot(&format!("longer than {max} bytes")));
    }
    Ok(data)
}

/// Creates `path` exclusively, readable by the user only (mode 600), and writes `data`.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    write_to(path, platform::create_private_file(path), data)
}

/// Like [`write_private`], for encrypted data: on Windows it may also go to a drive that cannot
/// keep other users out (a FAT stick).
pub fn write_sealed(path: &Path, data: &[u8]) -> Result<()> {
    write_to(path, platform::create_sealed_file(path), data)
}

fn write_to(path: &Path, file: std::io::Result<fs::File>, data: &[u8]) -> Result<()> {
    let mut f = file.map_err(|e| Error::from(format!("cannot create {}: {e}", path.display())))?;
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
        assert!(e.contains("EMBERMESH_ALLOW_NO_GIT=1"), "{e}");
        assert!(git_verdict(GitState::Missing, true, d).is_ok());
    }

    #[test]
    fn allow_no_git_has_a_chip_neutral_name_and_keeps_the_old_one() {
        assert!(!allow_no_git(None, None));
        assert!(allow_no_git(Some("1"), None));
        assert!(allow_no_git(None, Some("1")));
        // The new name, once set, decides alone.
        assert!(!allow_no_git(Some("0"), Some("1")));
        assert!(!allow_no_git(Some(""), Some("1")));
        assert!(allow_no_git(Some("1"), Some("0")));
        for v in ["true", "yes", " 1", "01"] {
            assert!(!allow_no_git(Some(v), None), "{v}");
            assert!(!allow_no_git(None, Some(v)), "{v}");
        }
    }

    #[test]
    fn safety_dir_sits_next_to_the_backup() {
        let p = safety_dir_for(Path::new("/b/x/"), "20261129T000000Z");
        assert_eq!(p, Path::new("/b/x.before-20261129T000000Z"));
        let p = safety_dir_for(Path::new("rel"), "S");
        assert_eq!(p, Path::new("rel.before-S"));
    }

    #[test]
    fn a_backup_whose_device_cannot_be_recorded_is_removed() {
        use crate::backup::layout::{XIAO_S3, layout};
        use crate::table::Board;
        let base = std::env::temp_dir().join(format!("xtask-outdev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cases: [(&Layout, &str); 4] = [
            (layout(Board::Rak3401), "ABC123"),
            (layout(Board::Rak3401), "123456789ABC"),
            (&XIAO_S3, "0123456789ABCDEF"),
            (&XIAO_S3, "68ee8f4b7e6c"),
        ];
        for (i, (l, dev)) in cases.into_iter().enumerate() {
            let out = base.join(format!("o{i}"));
            let mut dir = OutDir::prepare(&out, vec!["lfs.bin"], true).unwrap();
            let size = l.file("lfs.bin").unwrap().size.unwrap() as usize;
            dir.stage("lfs.bin", &vec![0u8; size]).unwrap();
            let e = dir.finish(l, "t", dev).unwrap_err().to_string();
            assert!(e.contains("cannot be recorded"), "{e}");
            assert!(!out.exists(), "{dev}: nothing left behind");
        }
        // A good id: board.txt records it and the manifest comes last.
        let out = base.join("ok");
        let mut dir = OutDir::prepare(&out, vec!["lfs.bin"], true).unwrap();
        let size = XIAO_S3.file("lfs.bin").unwrap().size.unwrap() as usize;
        dir.stage("lfs.bin", &vec![0u8; size]).unwrap();
        let p = dir.finish(&XIAO_S3, "t", "123456789ABC").unwrap();
        let text = fs::read_to_string(p.join(BOARD_FILE)).unwrap();
        assert!(text.contains("device=123456789ABC\n"), "{text}");
        verify_manifest(&p, &XIAO_S3).unwrap();
        fs::remove_dir_all(&base).unwrap();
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
            assert!(platform::is_private(d.path()));
            fs::write(d.path().join("f"), b"x").unwrap();
            d.path().to_path_buf()
        };
        assert!(!p.exists());
    }

    #[test]
    fn a_running_child_is_tracked_until_it_is_dropped_and_can_be_killed() {
        let c = platform::sleep_command(30).spawn().unwrap();
        let t = Tracked::new(c);
        let id = t.id;
        assert!(running().iter().any(|(i, _)| *i == id));
        assert!(t.try_wait().unwrap().is_none());
        t.kill();
        let mut status = None;
        for _ in 0..200 {
            status = t.try_wait().unwrap();
            if status.is_some() {
                break;
            }
            sleep(Duration::from_millis(10));
        }
        assert!(status.is_some_and(|s| !s.success()), "killed and reaped");
        drop(t);
        assert!(!running().iter().any(|(i, _)| *i == id));
    }

    #[test]
    fn the_scratch_for_a_backup_is_inside_it() {
        let root = std::env::temp_dir().join(format!("xtask-inside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let d = private_in(&root).unwrap();
        assert!(d.path().starts_with(&root));
        assert!(
            d.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".xtask-scratch.")
        );
        assert!(platform::is_private(d.path()));
        #[cfg(unix)]
        assert!(platform::is_mine(&fs::metadata(d.path()).unwrap()));
        drop(d);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }
}
