//! The littlefs2 storage router: `/lfs` on the internal flash and, on the XIAO companion,
//! `/ext` on QSPI (P4-DESIGN section 5).
//!
//! File placement: `contacts3`, `channels2` and `adv_blobs` live on `/ext` when it is usable and
//! otherwise on `/lfs` (ZephCore's fallback); everything else lives on `/lfs`. Each operation
//! mounts its volume, runs and unmounts; nothing stays mounted between calls.
//!
//! A volume that is not usable (degraded) answers every read with
//! [`StoreError::NotFound`] and discards every write with a warning; the device behind it is
//! never written until [`Storage::format`] revives it. What the role does without files (a fresh
//! identity kept in RAM) is the role's business.

pub mod device;
mod superblock;
pub mod volume;

use embermesh::storage::{FreeBlocks, Storage, StorageUsage, StoreError, WriteSource};
use littlefs2::fs::{File, Filesystem};
use littlefs2::io::{Error as LfsError, SeekFrom};
use littlefs2::path::{Path, PathBuf};
use zeroize::Zeroize;

pub use device::{BlockDevice, FlashFault, NoExt, RAM_BLOCK_SIZE, RamBlockDevice};
use volume::{Probe, Volume, store_error};

/// What mounting one volume found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeHealth {
    /// Mounted as found.
    Mounted,
    /// Every byte was erased: formatted (disk version 2.1) and mounted.
    FormattedBlank,
    /// Not usable: reads miss, writes are discarded; only `format` revives it.
    Degraded(DegradedWhy),
    /// No such volume on this board.
    Absent,
}

impl core::fmt::Display for VolumeHealth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Mounted => f.write_str("mounted"),
            Self::FormattedBlank => f.write_str("formatted (was blank)"),
            Self::Degraded(DegradedWhy::Unmountable(code)) => {
                write!(f, "degraded (cannot mount, littlefs error {code})")
            }
            Self::Degraded(DegradedWhy::SimOnly) => f.write_str("degraded (simulator volume)"),
            Self::Absent => f.write_str("absent"),
        }
    }
}

impl core::fmt::Display for StoreReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "/lfs {}, /ext {}, {} files migrated",
            self.internal, self.ext, self.migrated
        )
    }
}

/// Why a volume is degraded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DegradedWhy {
    /// Holds data but littlefs refused to mount it (the littlefs error code).
    Unmountable(i32),
    /// The internal volume carries `/SIM_ONLY`.
    SimOnly,
}

/// The mount outcome of every volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreReport {
    /// The internal `/lfs`.
    pub internal: VolumeHealth,
    /// The external `/ext`.
    pub ext: VolumeHealth,
    /// Files moved from internal to external (ZephCore `migrateToExternalFS`).
    pub migrated: u8,
}

/// Files that live on `/ext` when it is usable.
const EXT_FILES: [&str; 3] = ["/contacts3", "/channels2", "/adv_blobs"];
/// The marker the simulator leaves on the internal volume.
const SIM_ONLY: &Path = littlefs2::path!("/SIM_ONLY");
/// Bytes of one `adv_blobs` record (ZephCore `BlobRec`).
const BLOB_REC: usize = 180;
/// `adv_blobs` slots with `/ext`.
const EXT_BLOB_SLOTS: u16 = 100;
/// `adv_blobs` slots on the internal volume.
const INT_BLOB_SLOTS: u16 = 20;
/// Longest path (without the `.tmp` suffix) the store accepts.
const PATH_MAX: usize = 120;

fn is_ext_path(path: &str) -> bool {
    EXT_FILES.contains(&path)
}

fn lfs_path(path: &str) -> Result<PathBuf, StoreError> {
    if path.len() > PATH_MAX || !path.starts_with('/') {
        return Err(StoreError::Io);
    }
    PathBuf::try_from(path).map_err(|_| StoreError::Io)
}

fn tmp_path(path: &str) -> Result<PathBuf, StoreError> {
    let mut s = heapless::String::<{ PATH_MAX + 4 }>::new();
    s.push_str(path)
        .and_then(|()| s.push_str(".tmp"))
        .map_err(|_| StoreError::Io)?;
    lfs_path(&s)
}

/// Creates every missing directory above `path`.
fn make_parents<S: littlefs2::driver::Storage>(
    fs: &Filesystem<'_, S>,
    path: &str,
) -> littlefs2::io::Result<()> {
    for (i, _) in path.match_indices('/').filter(|&(i, _)| i > 0) {
        let dir = PathBuf::try_from(&path[..i]).map_err(|_| LfsError::INVALID)?;
        match fs.create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e == LfsError::ENTRY_ALREADY_EXISTED => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn put<S: littlefs2::driver::Storage>(
    file: &File<'_, '_, S>,
    mut data: &[u8],
) -> littlefs2::io::Result<()> {
    while !data.is_empty() {
        let n = file.write(data)?;
        if n == 0 {
            return Err(LfsError::IO);
        }
        data = &data[n..];
    }
    Ok(())
}

/// Streams `src` into `file`, then zeroizes the staging buffer.
fn drain<S: littlefs2::driver::Storage, W: WriteSource>(
    file: &File<'_, '_, S>,
    src: &mut W,
) -> littlefs2::io::Result<usize> {
    let mut buf = [0u8; 128];
    let mut total = 0;
    let r = loop {
        let n = src.next_chunk(&mut buf).min(buf.len());
        if n == 0 {
            break Ok(total);
        }
        if let Err(e) = put(file, &buf[..n]) {
            break Err(e);
        }
        total += n;
    };
    buf.zeroize();
    r
}

/// One volume with its health.
struct Slot<D: BlockDevice> {
    vol: Volume<D>,
    health: VolumeHealth,
}

impl<D: BlockDevice> Slot<D> {
    /// Probes `dev` read-only and decides the health; a blank region is formatted.
    fn open(dev: D, internal: bool) -> Self {
        let mut vol = Volume::new(dev);
        let health = match vol.probe() {
            Probe::Mountable => {
                let sim = internal && vol.with_fs(|fs| Ok(fs.exists(SIM_ONLY))).unwrap_or(false);
                if sim {
                    VolumeHealth::Degraded(DegradedWhy::SimOnly)
                } else {
                    vol.set_writable(true);
                    VolumeHealth::Mounted
                }
            }
            Probe::Blank => match vol.format() {
                Ok(()) => VolumeHealth::FormattedBlank,
                Err(_) => VolumeHealth::Degraded(DegradedWhy::Unmountable(LfsError::IO.code())),
            },
            Probe::Unmountable(code) => VolumeHealth::Degraded(DegradedWhy::Unmountable(code)),
        };
        if let VolumeHealth::Degraded(why) = health {
            log::warn!("storage: volume degraded ({why:?}); reads miss and writes are discarded");
        }
        Self { vol, health }
    }

    fn usable(&self) -> bool {
        matches!(
            self.health,
            VolumeHealth::Mounted | VolumeHealth::FormattedBlank
        )
    }

    fn discard(&self, what: &str, path: &str) {
        log::warn!("storage: degraded volume, {what} of {path} discarded");
    }

    fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        if !self.usable() {
            return Err(StoreError::NotFound);
        }
        let p = lfs_path(path)?;
        self.vol
            .with_fs(|fs| {
                fs.open_file_and_then(&p, |file| {
                    let len = file.len()?;
                    let start = usize::try_from(offset).unwrap_or(usize::MAX);
                    if start >= len || buf.is_empty() {
                        return Ok(0);
                    }
                    file.seek(SeekFrom::Start(offset))?;
                    let mut got = 0;
                    while got < buf.len() {
                        let n = file.read(&mut buf[got..])?;
                        if n == 0 {
                            break;
                        }
                        got += n;
                    }
                    Ok(got)
                })
            })
            .map_err(store_error)
    }

    fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        if !self.usable() {
            return Err(StoreError::NotFound);
        }
        let p = lfs_path(path)?;
        let n = self
            .vol
            .with_fs(|fs| fs.metadata(&p).map(|m| m.len()))
            .map_err(store_error)?;
        u32::try_from(n).map_err(|_| StoreError::Corrupt)
    }

    fn exists(&mut self, path: &str) -> Result<bool, StoreError> {
        let p = lfs_path(path)?;
        self.vol
            .with_fs(|fs| Ok(fs.exists(&p)))
            .map_err(store_error)
    }

    fn write_atomic<S: WriteSource>(&mut self, path: &str, src: &mut S) -> Result<(), StoreError> {
        if !self.usable() {
            self.discard("atomic write", path);
            return Ok(());
        }
        let p = lfs_path(path)?;
        let tmp = tmp_path(path)?;
        self.vol
            .with_fs(|fs| {
                make_parents(fs, path)?;
                let r = fs.create_file_and_then(&tmp, |file| {
                    drain(file, src)?;
                    file.sync()
                });
                match r.and_then(|()| fs.rename(&tmp, &p)) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        // Best effort: the old file is intact; do not leave the partial copy.
                        let _ = fs.remove(&tmp);
                        Err(e)
                    }
                }
            })
            .map_err(store_error)
    }

    fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        if !self.usable() {
            self.discard("in-place write", path);
            return Ok(());
        }
        let p = lfs_path(path)?;
        self.vol
            .with_fs(|fs| {
                make_parents(fs, path)?;
                // Truncate on open: littlefs commits the new contents only at `sync`, so a power
                // cut keeps the old file, and the old blocks are not copied forward. Writing over
                // the old file without truncating made littlefs carry the unread tail into new
                // blocks, needing a second full copy of the file in free space (HIL-4, D87).
                // A write error (NoSpace, device) marks the file errored in littlefs, so the
                // close that follows commits nothing and the old file survives (tested). A source
                // Every error `drain` can return comes from `put`: a littlefs write error, which
                // marks the file errored (no commit on close), or a zero-length write, which
                // littlefs returns only past its 2 GiB file limit, far beyond these volumes. So
                // no drain error can commit a partial file (the power-cut sweep in the tests
                // covers every device operation). A source that merely ends early is
                // indistinguishable from a finished one: it is
                // committed as given.
                fs.open_file_with_options_and_then(
                    |o| o.write(true).create(true).truncate(true),
                    &p,
                    |file| {
                        drain(file, src)?;
                        file.sync()
                    },
                )
            })
            .map_err(store_error)
    }

    fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        if !self.usable() {
            self.discard("write", path);
            return Ok(());
        }
        let p = lfs_path(path)?;
        self.vol
            .with_fs(|fs| {
                fs.open_file_with_options_and_then(
                    |o| o.write(true),
                    &p,
                    |file| {
                        file.seek(SeekFrom::Start(offset))?;
                        put(file, data)?;
                        file.sync()
                    },
                )
            })
            .map_err(store_error)
    }

    fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        if !self.usable() {
            self.discard("remove", path);
            return Ok(());
        }
        let p = lfs_path(path)?;
        self.vol.with_fs(|fs| fs.remove(&p)).map_err(store_error)
    }

    fn free_blocks(&mut self) -> Result<Option<FreeBlocks>, StoreError> {
        if !self.usable() {
            return Ok(None); // writes are discarded: nothing to run out of
        }
        let free = self
            .vol
            .with_fs(|fs| fs.available_blocks())
            .map_err(store_error)?;
        Ok(Some(FreeBlocks {
            free: u32::try_from(free).unwrap_or(u32::MAX),
            block_size: u32::try_from(D::BLOCK_SIZE).unwrap_or(u32::MAX),
        }))
    }

    fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        if !self.usable() {
            return Err(StoreError::Io);
        }
        let (total, free) = self
            .vol
            .with_fs(|fs| Ok((fs.total_blocks(), fs.available_blocks()?)))
            .map_err(store_error)?;
        let kb = |blocks: usize| {
            u32::try_from(blocks as u64 * D::BLOCK_SIZE as u64 / 1024).unwrap_or(u32::MAX)
        };
        Ok(StorageUsage {
            used_kb: kb(total.saturating_sub(free)),
            total_kb: kb(total),
        })
    }

    /// Wipes and formats (disk 2.1); a degraded volume is revived.
    fn format(&mut self) -> Result<(), StoreError> {
        self.vol.format()?;
        self.health = VolumeHealth::Mounted;
        Ok(())
    }
}

/// Copies `name` from one filesystem to the other through `tmp` (atomic on the destination).
/// With `pad_to` set the file is `adv_blobs`: only whole records are kept and zero records are
/// appended up to `pad_to` bytes.
fn copy_file<A, B>(
    src: &Filesystem<'_, A>,
    dst: &Filesystem<'_, B>,
    name: &Path,
    tmp: &Path,
    pad_to: Option<usize>,
) -> littlefs2::io::Result<()>
where
    A: littlefs2::driver::Storage,
    B: littlefs2::driver::Storage,
{
    let mut buf = [0u8; 128];
    let r = src.open_file_and_then(name, |sf| {
        dst.create_file_and_then(tmp, |df| {
            let total = sf.len()?;
            let keep = if pad_to.is_some() {
                total / BLOB_REC * BLOB_REC
            } else {
                total
            };
            let mut done = 0;
            while done < keep {
                let want = buf.len().min(keep - done);
                let n = sf.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(LfsError::CORRUPTION);
                }
                put(df, &buf[..n])?;
                done += n;
            }
            if let Some(target) = pad_to {
                buf.fill(0);
                let mut at = keep;
                while at < target {
                    let n = buf.len().min(target - at);
                    put(df, &buf[..n])?;
                    at += n;
                }
            }
            df.sync()
        })
    });
    buf.zeroize();
    match r.and_then(|()| dst.rename(tmp, name)) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = dst.remove(tmp);
            Err(e)
        }
    }
}

/// Routes each path to `/lfs` or `/ext` (`/ext` only on the companion).
pub struct LfsStore<I: BlockDevice, E: BlockDevice> {
    internal: Slot<I>,
    ext: Option<Slot<E>>,
    migrated: u8,
}

impl<I: BlockDevice, E: BlockDevice> core::fmt::Debug for LfsStore<I, E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LfsStore")
            .field("report", &self.report())
            .finish_non_exhaustive()
    }
}

/// Runs `$body` with `$s` bound to the slot that holds `$path`.
macro_rules! on_slot {
    ($self:ident, $path:expr, $s:ident => $body:expr) => {
        match $self.ext.as_mut() {
            Some($s) if $s.usable() && is_ext_path($path) => $body,
            _ => {
                let $s = &mut $self.internal;
                $body
            }
        }
    };
}

impl<I: BlockDevice, E: BlockDevice> LfsStore<I, E> {
    /// Probes both volumes read-only (device writes refused). A blank region is formatted (disk
    /// 2.1) and mounted; a non-blank unmountable one is degraded; an internal `/SIM_ONLY` is
    /// degraded ([`DegradedWhy::SimOnly`]); a mounted `/ext` runs ZephCore's
    /// `migrateToExternalFS` (copy internal to external where external lacks the file, then
    /// remove the internal duplicates).
    pub fn open(int: I, ext: Option<E>) -> (Self, StoreReport) {
        let mut store = Self {
            internal: Slot::open(int, true),
            ext: ext.map(|d| Slot::open(d, false)),
            migrated: 0,
        };
        store.migrated = store.migrate();
        let report = store.report();
        (store, report)
    }

    /// The devices back (internal, external).
    pub fn into_devices(self) -> (I, Option<E>) {
        (
            self.internal.vol.into_device(),
            self.ext.map(|s| s.vol.into_device()),
        )
    }

    /// The external device, for chip-level calls such as deep power-down before System OFF.
    /// Do not write through it while the store is in use.
    pub fn ext_mut(&mut self) -> Option<&mut E> {
        self.ext.as_mut().map(|s| s.vol.device_mut())
    }

    /// The mount outcome of every volume as it is now.
    pub fn report(&self) -> StoreReport {
        StoreReport {
            internal: self.internal.health,
            ext: self.ext.as_ref().map_or(VolumeHealth::Absent, |s| s.health),
            migrated: self.migrated,
        }
    }

    /// Slots for a new `adv_blobs` file: 100 if `/ext` is mounted, else 20.
    pub fn adv_blob_slots(&self) -> u16 {
        if self.ext.as_ref().is_some_and(Slot::usable) {
            EXT_BLOB_SLOTS
        } else {
            INT_BLOB_SLOTS
        }
    }

    /// ZephCore `migrateToExternalFS`: for each of `contacts3`, `channels2`, `adv_blobs`, copy it
    /// to `/ext` if only the internal volume has it (extending `adv_blobs` to 100 records),
    /// then remove the internal copy; where both have it, remove the internal one. Returns the
    /// number of files copied. A file that cannot be checked or copied stays where it is.
    fn migrate(&mut self) -> u8 {
        let Some(ext) = self.ext.as_mut() else {
            return 0;
        };
        if !ext.usable() || !self.internal.usable() {
            return 0;
        }
        let mut moved = 0;
        for name in EXT_FILES {
            let (Ok(on_int), Ok(on_ext)) = (self.internal.exists(name), ext.exists(name)) else {
                log::warn!("storage: migration skipped {name}: volume check failed");
                continue;
            };
            if !on_int {
                continue;
            }
            if !on_ext {
                let (Ok(p), Ok(tmp)) = (lfs_path(name), tmp_path(name)) else {
                    continue;
                };
                let pad = (name == "/adv_blobs").then_some(usize::from(EXT_BLOB_SLOTS) * BLOB_REC);
                let r = self
                    .internal
                    .vol
                    .with_fs(|ifs| ext.vol.with_fs(|efs| copy_file(ifs, efs, &p, &tmp, pad)));
                match r {
                    Ok(()) => {
                        log::info!("storage: migrated {name} to /ext");
                        moved += 1;
                    }
                    Err(e) => {
                        log::warn!(
                            "storage: migration of {name} failed (littlefs {})",
                            e.code()
                        );
                        continue;
                    }
                }
            }
            if let Err(e) = self.internal.remove(name) {
                log::warn!("storage: removing internal {name} failed: {e}");
            }
        }
        moved
    }
}

impl<I: BlockDevice, E: BlockDevice> Storage for LfsStore<I, E> {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        on_slot!(self, path, s => s.read(path, offset, buf))
    }

    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        on_slot!(self, path, s => s.len(path))
    }

    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        on_slot!(self, path, s => s.write_atomic(path, src))
    }

    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        on_slot!(self, path, s => s.write_in_place(path, src))
    }

    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        on_slot!(self, path, s => s.write_at(path, offset, data))
    }

    /// True only for the paths held on `/ext` (ZephCore writes `contacts3` atomically only
    /// there: the internal volume cannot hold two copies).
    fn atomic_replace_preferred(&self, path: &str) -> bool {
        is_ext_path(path) && self.ext.as_ref().is_some_and(Slot::usable)
    }

    /// Usage of the volume holding contacts and channels (`/ext` if usable, else `/lfs`), as
    /// ZephCore reports it.
    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        on_slot!(self, "/contacts3", s => s.usage())
    }

    async fn free_blocks(&mut self, path: &str) -> Result<Option<FreeBlocks>, StoreError> {
        on_slot!(self, path, s => s.free_blocks())
    }

    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        on_slot!(self, path, s => s.remove(path))
    }

    /// Wipes and formats every volume (disk 2.1); degraded ones are revived. Both are tried;
    /// the first error is returned.
    async fn format(&mut self) -> Result<(), StoreError> {
        let a = self.internal.format();
        let b = match self.ext.as_mut() {
            Some(e) => e.format(),
            None => Ok(()),
        };
        a.and(b)
    }
}

#[cfg(test)]
mod tests;
