//! The littlefs2 storage router: `/lfs` on the internal flash and, on the XIAO companion,
//! `/ext` on QSPI.
//!
//! File placement: the contacts files (`contacts3`, its `.NNN` chunks, `.mig` and `.tmp` files),
//! `channels2` and `adv_blobs` live on `/ext` when it is usable and
//! otherwise on `/lfs` (ZephCore's fallback); everything else lives on `/lfs`. Each operation
//! mounts its volume, runs and unmounts; nothing stays mounted between calls.
//!
//! A volume that is not usable (degraded) answers every read with
//! [`StoreError::NotFound`] and discards every write with a warning; the device behind it is
//! never written until [`Storage::format`] revives it. What the role does without files (a fresh
//! identity kept in RAM) is the role's business.

#[cfg(feature = "lfs-cache")]
mod block_cache;
pub mod device;
mod superblock;
pub mod volume;

use embermesh::datastore::{
    LEGACY_SPLIT, MIG_MARK_OURS, contacts_chunk_path, is_contacts_path, paths,
};
use embermesh::storage::{FreeBlocks, Patch, Storage, StorageUsage, StoreError, WriteSource};
use littlefs2::fs::{File, Filesystem};
use littlefs2::io::{Error as LfsError, SeekFrom};
use littlefs2::path::{Path, PathBuf};
use zeroize::Zeroize;

#[cfg(feature = "lfs-cache")]
use block_cache::Memo;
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

/// Single files that live on `/ext` when it is usable (the contacts files are matched by
/// [`is_contacts_path`]).
const EXT_FILES: [&str; 2] = ["/channels2", "/adv_blobs"];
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
    EXT_FILES.contains(&path) || is_contacts_path(path)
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

/// Whether `file` holds exactly `want`.
#[cfg(feature = "lfs-cache")]
fn holds<S: littlefs2::driver::Storage>(
    file: &File<'_, '_, S>,
    want: &[u8],
) -> littlefs2::io::Result<bool> {
    if file.len()? != want.len() {
        return Ok(false);
    }
    let mut buf = [0u8; 64];
    let mut same = true;
    let mut rest = want;
    while same && !rest.is_empty() {
        let n = file.read(&mut buf)?;
        same = n > 0 && rest.get(..n) == Some(&buf[..n]);
        rest = rest.get(n..).unwrap_or_default();
    }
    buf.zeroize();
    Ok(same)
}

/// Copies `old` to `new` with `patches` (ascending, not overlapping) laid over it. A piece that
/// reaches past the end of `old` is refused.
fn copy_patched<S: littlefs2::driver::Storage>(
    old: &File<'_, '_, S>,
    new: &File<'_, '_, S>,
    patches: &[Patch<'_>],
) -> littlefs2::io::Result<()> {
    let len = old.len()?;
    if patches
        .iter()
        .any(|p| (p.offset as usize).saturating_add(p.data.len()) > len)
    {
        return Err(LfsError::INVALID);
    }
    let mut buf = [0u8; 128];
    let mut pos = 0usize;
    loop {
        let n = old.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        for p in patches {
            let start = p.offset as usize;
            let (lo, hi) = (start.max(pos), (start + p.data.len()).min(pos + n));
            if lo < hi {
                buf[lo - pos..hi - pos].copy_from_slice(&p.data[lo - start..hi - start]);
            }
        }
        put(new, &buf[..n])?;
        pos += n;
    }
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

/// What goes into the temporary file of [`Slot::replace_file`].
trait Fill {
    /// Writes the new contents to `new`; `fs` is the mounted volume.
    fn run<S: littlefs2::driver::Storage>(
        self,
        fs: &Filesystem<'_, S>,
        new: &File<'_, '_, S>,
    ) -> littlefs2::io::Result<()>;
}

/// Everything `src` yields.
struct FromSource<'a, W: WriteSource>(&'a mut W);

impl<W: WriteSource> Fill for FromSource<'_, W> {
    fn run<S: littlefs2::driver::Storage>(
        self,
        _fs: &Filesystem<'_, S>,
        new: &File<'_, '_, S>,
    ) -> littlefs2::io::Result<()> {
        drain(new, self.0).map(|_| ())
    }
}

/// The file at `path` with `patches` laid over it.
struct Patched<'a, 'b> {
    path: &'a Path,
    patches: &'a [Patch<'b>],
}

impl Fill for Patched<'_, '_> {
    fn run<S: littlefs2::driver::Storage>(
        self,
        fs: &Filesystem<'_, S>,
        new: &File<'_, '_, S>,
    ) -> littlefs2::io::Result<()> {
        fs.open_file_and_then(self.path, |old| copy_patched(old, new, self.patches))
    }
}

/// One volume with its health.
struct Slot<D: BlockDevice> {
    vol: Volume<D>,
    health: VolumeHealth,
    #[cfg(feature = "lfs-cache")]
    chunks: Memo<u32>,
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
        Self {
            vol,
            health,
            #[cfg(feature = "lfs-cache")]
            chunks: Memo::new(),
        }
    }

    fn usable(&self) -> bool {
        // A device without blocks (`NoExt`) holds no volume. Known at build time, so the image
        // carries no second copy of the volume code for it.
        #[cfg(feature = "lfs-cache")]
        if D::BLOCK_COUNT == 0 {
            return false;
        }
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
        self.replace_file("atomic write", path, true, FromSource(src))
    }

    /// Replaces `path` with the file `fill` writes into a temporary one: sync, then rename. On
    /// any error the old file is kept and the partial copy removed. `parents` creates the
    /// missing directories first.
    fn replace_file(
        &mut self,
        what: &str,
        path: &str,
        parents: bool,
        fill: impl Fill,
    ) -> Result<(), StoreError> {
        if !self.usable() {
            self.discard(what, path);
            return Ok(());
        }
        let p = lfs_path(path)?;
        let tmp = tmp_path(path)?;
        self.vol
            .with_fs(|fs| {
                if parents {
                    make_parents(fs, path)?;
                }
                let r = fs.create_file_and_then(&tmp, |file| {
                    fill.run(fs, file)?;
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
                // blocks, needing a second full copy of the file in free space.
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

    /// Several pieces of an existing file, inside its length, in one pass. One piece is a plain
    /// `write_at`. More
    /// are applied while the file is copied to a temporary one that then replaces it: littlefs
    /// rewrites every block from the first changed one to the end for each separate write, so
    /// this costs one rewrite of the file (one block for the 20-slot `adv_blobs`) and a power
    /// cut leaves the old or the new file whole.
    fn patch_file(&mut self, path: &str, patches: &[Patch<'_>]) -> Result<(), StoreError> {
        if patches.is_empty() {
            return Ok(());
        }
        if !self.usable() {
            self.discard("patch", path);
            return Ok(());
        }
        // One rule for one piece or many: a piece must lie inside the file.
        let len = self.len(path)? as usize;
        if patches
            .iter()
            .any(|p| (p.offset as usize).saturating_add(p.data.len()) > len)
        {
            return Err(StoreError::NoSpace);
        }
        if let [one] = patches {
            return self.write_at(path, one.offset, one.data);
        }
        let p = lfs_path(path)?;
        self.replace_file("patch", path, false, Patched { path: &p, patches })
    }

    /// Shrinks an existing file: littlefs points the file at the block holding the new last
    /// byte and commits that at `sync`, so no block is copied and no free block is needed
    /// (tested); a power cut keeps the old length or the new one.
    fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        if !self.usable() {
            self.discard("truncate", path);
            return Ok(());
        }
        let p = lfs_path(path)?;
        let len = usize::try_from(len).map_err(|_| StoreError::Io)?;
        self.vol
            .with_fs(|fs| {
                fs.open_file_with_options_and_then(
                    |o| o.write(true),
                    &p,
                    |file| {
                        // Growing would write zeros (copying the last block): refused.
                        if len > file.len()? {
                            return Err(LfsError::INVALID);
                        }
                        file.set_len(len)?;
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

    fn list_files(&mut self, dir: &str, visit: &mut dyn FnMut(&str)) -> Result<(), StoreError> {
        if !self.usable() {
            return Err(StoreError::Io);
        }
        let p = lfs_path(dir)?;
        let r = self.vol.with_fs(|fs| {
            fs.read_dir_and_then(&p, |entries| {
                for entry in entries {
                    let entry = entry?;
                    if entry.file_type().is_file() {
                        visit(entry.file_name().as_str());
                    }
                }
                Ok(())
            })
        });
        match r.map_err(store_error) {
            Err(StoreError::NotFound) => Ok(()),
            r => r,
        }
    }

    fn free_blocks(&mut self) -> Result<Option<FreeBlocks>, StoreError> {
        if !self.usable() {
            return Ok(None); // writes are discarded: nothing to run out of
        }
        #[cfg(feature = "lfs-cache")]
        let free = self.vol.free_blocks().map_err(store_error)?;
        #[cfg(not(feature = "lfs-cache"))]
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
        #[cfg(feature = "lfs-cache")]
        let (total, free) = (D::BLOCK_COUNT, self.vol.free_blocks().map_err(store_error)?);
        #[cfg(not(feature = "lfs-cache"))]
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

    /// Whether the file holds exactly `want`, in one mount.
    #[cfg(feature = "lfs-cache")]
    fn file_equals(&mut self, path: &str, want: &[u8]) -> bool {
        let Ok(p) = lfs_path(path) else {
            return false;
        };
        self.usable()
            && self
                .vol
                .with_fs(|fs| fs.open_file_and_then(&p, |file| holds(file, want)))
                .unwrap_or(false)
    }

    /// How many contact chunk files there are in a row from the first, in one mount, or none if
    /// nothing changed the volume since the last time.
    #[cfg(feature = "lfs-cache")]
    fn contacts_chunk_count(&mut self) -> Result<u32, StoreError> {
        if !self.usable() {
            return Ok(0);
        }
        if let Some(n) = self.chunks.get(self.vol.cache()) {
            return Ok(n);
        }
        let n = self
            .vol
            .with_fs(|fs| {
                let mut n = 0;
                while n < embermesh::datastore::CONTACT_CHUNKS_MAX {
                    let p = PathBuf::try_from(contacts_chunk_path(n).as_str())
                        .map_err(|_| LfsError::INVALID)?;
                    match fs.metadata(&p) {
                        Ok(_) => n += 1,
                        Err(e) if e == LfsError::NO_SUCH_ENTRY => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(n)
            })
            .map_err(store_error)?;
        self.chunks.set(self.vol.cache(), n);
        Ok(n)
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

/// Whether a conversion of the contacts to chunks is under way on a volume: `/contacts3.mig`
/// is ZephCore's empty marker or EmberMesh's own.
fn contacts_converting<D: BlockDevice>(s: &mut Slot<D>) -> Result<bool, StoreError> {
    let n = match s.len(paths::CONTACTS_MIG) {
        Ok(n) => n,
        Err(StoreError::NotFound) => return Ok(false),
        Err(e) => return Err(e),
    };
    if n == 0 {
        return Ok(true);
    }
    if !LEGACY_SPLIT || n as usize != MIG_MARK_OURS.len() {
        return Ok(false);
    }
    let mut b = [0u8; MIG_MARK_OURS.len()];
    Ok(s.read(paths::CONTACTS_MIG, 0, &mut b)? == b.len() && b == MIG_MARK_OURS)
}

/// Overflow files of EmberMesh's earlier split contacts layout, `/contacts3.1` up to this one;
/// none in a build that does not convert it (feature `contacts-split` of `embermesh`).
const LEGACY_OVERFLOW_MAX: u32 = if LEGACY_SPLIT { 48 } else { 0 };

/// Path of overflow file `j` of EmberMesh's earlier split contacts layout.
fn legacy_overflow(j: u32) -> heapless::String<24> {
    let mut p = heapless::String::new();
    let _ = core::fmt::Write::write_fmt(&mut p, format_args!("{}.{j}", paths::CONTACTS));
    p
}

/// Removes `path` and its `.tmp`; a file that is not there is not an error.
fn remove_with_tmp<D: BlockDevice>(s: &mut Slot<D>, path: &str) -> Result<(), StoreError> {
    let tmp = tmp_path(path)?;
    for p in [tmp.as_str(), path] {
        match s.remove(p) {
            Ok(()) | Err(StoreError::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Whether a volume holds a contact list: `/contacts3` or chunk 0.
fn has_contacts<D: BlockDevice>(s: &mut Slot<D>) -> Result<bool, StoreError> {
    let (base, chunk) = probe_contacts(s)?;
    Ok(base || chunk)
}

/// Whether `/contacts3` and chunk 0 exist.
fn probe_contacts<D: BlockDevice>(s: &mut Slot<D>) -> Result<(bool, bool), StoreError> {
    Ok((
        s.exists(paths::CONTACTS)?,
        s.exists(&contacts_chunk_path(0))?,
    ))
}

/// Copies one contacts file from `/lfs` to `/ext` (a temp file, then a rename). False, with a
/// warning, if it failed.
fn copy_contacts_file<I: BlockDevice, E: BlockDevice>(
    int: &mut Slot<I>,
    ext: &mut Slot<E>,
    name: &str,
) -> bool {
    let (Ok(p), Ok(tmp)) = (lfs_path(name), tmp_path(name)) else {
        return false;
    };
    let r = int
        .vol
        .with_fs(|ifs| ext.vol.with_fs(|efs| copy_file(ifs, efs, &p, &tmp, None)));
    match r {
        Ok(()) => true,
        Err(e) => {
            log::warn!(
                "storage: migration of {name} failed (littlefs {})",
                e.code()
            );
            false
        }
    }
}

/// Removes every contacts file of a volume (ZephCore's `zephcore_chunks_remove_all`, and the
/// overflow files of the earlier split layout).
fn remove_contacts<D: BlockDevice>(s: &mut Slot<D>) -> Result<(), StoreError> {
    // Highest chunk first: a cut leaves a shorter list, never a gap that a later chunk
    // outlives.
    let mut n = 0;
    while n < embermesh::datastore::CONTACT_CHUNKS_MAX && s.exists(&contacts_chunk_path(n))? {
        n += 1;
    }
    for i in (0..=n).rev() {
        remove_with_tmp(s, &contacts_chunk_path(i))?;
    }
    // Then the files the marker covers: the single file goes before the marker.
    remove_with_tmp(s, paths::CONTACTS)?;
    remove_with_tmp(s, paths::CONTACTS_MIG)?;
    for j in 1..=LEGACY_OVERFLOW_MAX {
        remove_with_tmp(s, &legacy_overflow(j))?;
    }
    Ok(())
}

/// Routes each path to `/lfs` or `/ext` (`/ext` only on the companion).
pub struct LfsStore<I: BlockDevice, E: BlockDevice> {
    internal: Slot<I>,
    ext: Option<Slot<E>>,
    migrated: u8,
    /// The contacts files stay on `/lfs` for this run: it holds a contact list (a conversion
    /// to chunks under way, or one that could not be moved) and `/ext` does not. Worked out at
    /// every open from what the volumes hold, so a power cut cannot leave it wrong.
    contacts_internal: bool,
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
            Some($s)
                if $s.usable()
                    && is_ext_path($path)
                    && !($self.contacts_internal && is_contacts_path($path)) =>
            {
                $body
            }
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
            contacts_internal: false,
        };
        store.migrated = store.migrate().saturating_add(store.migrate_contacts());
        let report = store.report();
        (store, report)
    }

    /// Whether `path` is held on `/ext` when it is usable.
    fn routes_ext(&self, path: &str) -> bool {
        is_ext_path(path) && !(self.contacts_internal && is_contacts_path(path))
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

    /// ZephCore's `migrateToExternalFS` for the contacts, which are now chunk files, then
    /// decides where the contacts live for this run.
    ///
    /// Where `/ext` already holds contacts (`/contacts3` or chunk 0) the internal files are
    /// removed, unless a conversion to chunks is under way on `/lfs`: then they stay (never
    /// deleted while they may be the only copy). Otherwise a finished chunk list is copied
    /// highest chunk first, so chunk 0 appears on `/ext` only once every chunk is there; a
    /// single `/contacts3` (with the overflow files of the earlier split layout, copied before
    /// it) is copied whole and converted to chunks on `/ext` at the next load or save.
    ///
    /// A conversion under way on `/lfs` (the empty marker or the one of the split layout), or
    /// a move that failed, leaves the contacts on `/lfs` for this run (`contacts_internal`):
    /// the conversion finishes there, and the chunks move at a later boot. `/ext` is never
    /// made to look like it holds the list before it does. Returns 1 if contacts were copied.
    fn migrate_contacts(&mut self) -> u8 {
        let Some(ext) = self.ext.as_mut() else {
            return 0;
        };
        if !ext.usable() || !self.internal.usable() {
            return 0;
        }
        let moved = Self::move_contacts(&mut self.internal, ext);
        let int_has = has_contacts(&mut self.internal).unwrap_or(false);
        let ext_has = has_contacts(ext).unwrap_or(false);
        self.contacts_internal = int_has && !ext_has;
        if self.contacts_internal {
            log::warn!("storage: contacts stay on /lfs for this run");
        }
        moved
    }

    fn move_contacts(int: &mut Slot<I>, ext: &mut Slot<E>) -> u8 {
        let (Ok((ext_base, ext_chunk)), Ok((int_base, int_chunk))) =
            (probe_contacts(ext), probe_contacts(int))
        else {
            log::warn!("storage: contacts migration skipped: volume check failed");
            return 0;
        };
        let converting = (int_base || int_chunk) && contacts_converting(int).unwrap_or(true);
        if ext_base || ext_chunk {
            if converting {
                log::warn!("storage: contacts on /lfs are being converted: kept");
            } else if let Err(e) = remove_contacts(int) {
                log::warn!("storage: removing internal contacts failed: {e}");
            }
            return 0;
        }
        if !int_base && !int_chunk {
            return 0;
        }
        if int_base {
            if converting {
                log::warn!("storage: contacts migration to /ext waits for the conversion");
                return 0;
            }
            for j in (1..=LEGACY_OVERFLOW_MAX).rev() {
                let p = legacy_overflow(j);
                if int.exists(&p).unwrap_or(false) && !copy_contacts_file(int, ext, &p) {
                    return 0;
                }
            }
            if !copy_contacts_file(int, ext, paths::CONTACTS) {
                return 0;
            }
        } else {
            let mut n = 0;
            while n < embermesh::datastore::CONTACT_CHUNKS_MAX
                && int.exists(&contacts_chunk_path(n)).unwrap_or(false)
            {
                n += 1;
            }
            for i in (0..n).rev() {
                if !copy_contacts_file(int, ext, &contacts_chunk_path(i)) {
                    return 0;
                }
            }
        }
        log::info!("storage: migrated contacts to /ext");
        if let Err(e) = remove_contacts(int) {
            log::warn!("storage: removing internal contacts failed: {e}");
        }
        1
    }

    /// ZephCore `migrateToExternalFS`: for each of `channels2`, `adv_blobs`, copy it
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
    fn unmountable(&self) -> bool {
        matches!(
            self.internal.health,
            VolumeHealth::Degraded(DegradedWhy::Unmountable(_))
        )
    }

    fn discards_writes(&self) -> bool {
        !self.internal.usable()
    }

    /// The files on the internal volume (no directory is on `/ext`).
    async fn list_files(
        &mut self,
        dir: &str,
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), StoreError> {
        self.internal.list_files(dir, visit)
    }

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

    async fn patch_file(&mut self, path: &str, patches: &[Patch<'_>]) -> Result<(), StoreError> {
        on_slot!(self, path, s => s.patch_file(path, patches))
    }

    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        on_slot!(self, path, s => s.truncate(path, len))
    }

    /// True only for the paths held on `/ext` (ZephCore writes `contacts3` atomically only
    /// there: the internal volume cannot hold two copies).
    fn atomic_replace_preferred(&self, path: &str) -> bool {
        self.routes_ext(path) && self.ext.as_ref().is_some_and(Slot::usable)
    }

    fn block_size(&self, path: &str) -> u32 {
        let on_ext = self.routes_ext(path) && self.ext.as_ref().is_some_and(Slot::usable);
        let bytes = if on_ext { E::BLOCK_SIZE } else { I::BLOCK_SIZE };
        u32::try_from(bytes).unwrap_or(u32::MAX)
    }

    /// Usage of the volume holding contacts and channels (`/ext` if usable, else `/lfs`), as
    /// ZephCore reports it.
    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        on_slot!(self, "/contacts3", s => s.usage())
    }

    async fn free_blocks(&mut self, path: &str) -> Result<Option<FreeBlocks>, StoreError> {
        on_slot!(self, path, s => s.free_blocks())
    }

    fn total_blocks(&self, path: &str) -> Option<u32> {
        let on_ext = self.routes_ext(path) && self.ext.as_ref().is_some_and(Slot::usable);
        let blocks = if on_ext {
            E::BLOCK_COUNT
        } else {
            I::BLOCK_COUNT
        };
        u32::try_from(blocks).ok()
    }

    #[cfg(feature = "lfs-cache")]
    async fn file_equals(&mut self, path: &str, want: &[u8]) -> Option<bool> {
        Some(on_slot!(self, path, s => s.file_equals(path, want)))
    }

    #[cfg(feature = "lfs-cache")]
    async fn contacts_chunk_count(&mut self) -> Result<Option<u32>, StoreError> {
        on_slot!(self, paths::CONTACTS, s => s.contacts_chunk_count()).map(Some)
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
mod hostile_names;
#[cfg(test)]
mod tests;
