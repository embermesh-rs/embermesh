//! One littlefs2 volume over a [`BlockDevice`]: read-only probe, blank check, format (disk
//! version 2.1) and a mount per operation.

use embermesh::storage::StoreError;
use littlefs2::consts::{U4, U64};
use littlefs2::driver::Storage as LfsStorage;
use littlefs2::fs::{Config, Filesystem};
use littlefs2::io::Error as LfsError;

#[cfg(feature = "lfs-cache")]
use super::block_cache::{BlockCache, Memo};
use super::device::{BlockDevice, FlashFault};
use super::superblock;

/// Disk version written by [`Volume::format`]: 2.1, what Zephyr's littlefs writes.
pub const FORMAT_DISK_VERSION: u32 = 0x0002_0001;

/// What a read-only mount of a region found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// littlefs mounted it.
    Mountable,
    /// Every byte of the region is erased (0xFF): nothing can be lost by formatting.
    Blank,
    /// Holds data littlefs refused to mount (the littlefs error code).
    Unmountable(i32),
}

/// The littlefs driver over a borrowed device. With `writable` false every write and erase is
/// refused, which is how the read-only probe is done (littlefs has no read-only mount flag; a
/// mount alone writes nothing).
pub(crate) struct Adapter<'a, D: BlockDevice> {
    dev: &'a mut D,
    writable: bool,
    #[cfg(feature = "lfs-cache")]
    cache: &'a mut BlockCache,
}

impl<D: BlockDevice> LfsStorage for Adapter<'_, D> {
    const READ_SIZE: usize = D::READ_SIZE;
    const WRITE_SIZE: usize = D::PROG_SIZE;
    const BLOCK_SIZE: usize = D::BLOCK_SIZE;
    const BLOCK_COUNT: usize = D::BLOCK_COUNT;
    const BLOCK_CYCLES: isize = 512;
    type CACHE_SIZE = U64;
    type LOOKAHEAD_SIZE = U4;

    fn read(&mut self, off: usize, buf: &mut [u8]) -> littlefs2::io::Result<usize> {
        let off = u32::try_from(off).map_err(|_| LfsError::INVALID)?;
        #[cfg(feature = "lfs-cache")]
        self.cache.read(self.dev, off, buf).map_err(io)?;
        #[cfg(not(feature = "lfs-cache"))]
        self.dev.read(off, buf).map_err(io)?;
        Ok(buf.len())
    }

    fn write(&mut self, off: usize, data: &[u8]) -> littlefs2::io::Result<usize> {
        if !self.writable {
            return Err(LfsError::IO);
        }
        #[cfg(feature = "lfs-cache")]
        self.cache.programming::<D>(off, data.len());
        let off = u32::try_from(off).map_err(|_| LfsError::INVALID)?;
        self.dev.write(off, data).map_err(io)?;
        Ok(data.len())
    }

    fn erase(&mut self, off: usize, len: usize) -> littlefs2::io::Result<usize> {
        if !self.writable {
            return Err(LfsError::IO);
        }
        #[cfg(feature = "lfs-cache")]
        self.cache.erasing::<D>(off, len);
        let off = u32::try_from(off).map_err(|_| LfsError::INVALID)?;
        let len32 = u32::try_from(len).map_err(|_| LfsError::INVALID)?;
        self.dev.erase(off, len32).map_err(io)?;
        Ok(len)
    }
}

fn io(f: FlashFault) -> LfsError {
    match f {
        FlashFault::OutOfRange | FlashFault::Misaligned => LfsError::INVALID,
        FlashFault::Failed | FlashFault::Timeout | FlashFault::ReadOnly => LfsError::IO,
    }
}

/// Maps a littlefs error to the storage error a role sees.
pub(crate) fn store_error(e: LfsError) -> StoreError {
    if e == LfsError::NO_SUCH_ENTRY {
        StoreError::NotFound
    } else if e == LfsError::NO_SPACE || e == LfsError::FILE_TOO_BIG {
        StoreError::NoSpace
    } else if e == LfsError::CORRUPTION {
        StoreError::Corrupt
    } else {
        StoreError::Io
    }
}

/// A littlefs2 volume. The filesystem is mounted for the duration of one operation only.
///
/// A new volume refuses every write and erase until [`Volume::set_writable`] or a successful
/// [`Volume::format`], so a volume that is never trusted (degraded) is never changed.
pub struct Volume<D: BlockDevice> {
    dev: D,
    writable: bool,
    /// Kept across mounts. Everything that changes the device past the [`Adapter`] must clear it.
    #[cfg(feature = "lfs-cache")]
    cache: BlockCache,
    #[cfg(feature = "lfs-cache")]
    free: Memo<usize>,
}

impl<D: BlockDevice> Volume<D> {
    /// A volume over `dev`; nothing is read or written yet, and writes are refused.
    pub const fn new(dev: D) -> Self {
        const {
            assert!(64 % D::READ_SIZE == 0 && 64 % D::PROG_SIZE == 0);
            assert!(D::BLOCK_SIZE % 64 == 0);
        }
        Self {
            dev,
            writable: false,
            #[cfg(feature = "lfs-cache")]
            cache: BlockCache::new(),
            #[cfg(feature = "lfs-cache")]
            free: Memo::new(),
        }
    }

    /// The read cache, whose change count dates a [`Memo`].
    #[cfg(feature = "lfs-cache")]
    pub(super) fn cache(&self) -> &BlockCache {
        &self.cache
    }

    /// Free blocks; the volume is scanned only if something changed it since the last time.
    #[cfg(feature = "lfs-cache")]
    pub(super) fn free_blocks(&mut self) -> littlefs2::io::Result<usize> {
        if let Some(n) = self.free.get(&self.cache) {
            return Ok(n);
        }
        let n = self.with_fs(|fs| fs.available_blocks())?;
        self.free.set(&self.cache, n);
        Ok(n)
    }

    /// The device back.
    pub fn into_device(self) -> D {
        self.dev
    }

    /// The device.
    pub fn device(&self) -> &D {
        &self.dev
    }

    /// The device, mutable (host tests inject faults; firmware powers the flash down).
    pub fn device_mut(&mut self) -> &mut D {
        // The caller may write through it.
        #[cfg(feature = "lfs-cache")]
        self.cache.clear();
        &mut self.dev
    }

    /// Whether device writes are let through.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Lets device writes through (`true`) or refuses them (`false`).
    pub fn set_writable(&mut self, writable: bool) {
        self.writable = writable;
    }

    /// Mounts read-only; if that fails, checks whether the region is blank. Writes nothing.
    pub fn probe(&mut self) -> Probe {
        match self.mount_as(false, |_| Ok(())) {
            Ok(()) => Probe::Mountable,
            Err(e) => match self.is_blank() {
                Ok(true) => Probe::Blank,
                Ok(false) => Probe::Unmountable(e.code()),
                Err(_) => Probe::Unmountable(LfsError::IO.code()),
            },
        }
    }

    /// Whether every byte of the region reads 0xFF.
    ///
    /// # Errors
    ///
    /// [`FlashFault`] if a read fails.
    pub fn is_blank(&mut self) -> Result<bool, FlashFault> {
        let mut buf = [0u8; 256];
        let total = D::BLOCK_SIZE * D::BLOCK_COUNT;
        let mut at = 0;
        while at < total {
            let n = buf.len().min(total - at);
            let off = u32::try_from(at).map_err(|_| FlashFault::OutOfRange)?;
            self.dev.read(off, &mut buf[..n])?;
            if buf[..n].iter().any(|&b| b != 0xFF) {
                return Ok(false);
            }
            at += n;
        }
        Ok(true)
    }

    /// Wipes the region (blocks that already read blank are not erased again) and formats it
    /// with disk version 2.1, then checks that it mounts. Leaves the volume writable. On an
    /// error the writable flag is restored.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the device fails or the new volume does not mount.
    pub fn format(&mut self) -> Result<(), StoreError> {
        self.format_as(FORMAT_DISK_VERSION)
    }

    pub(crate) fn format_as(&mut self, version: u32) -> Result<(), StoreError> {
        let was = self.writable;
        self.writable = true;
        let r = self.wipe_and_format(version);
        if r.is_err() {
            self.writable = was;
        }
        r
    }

    fn wipe_and_format(&mut self, version: u32) -> Result<(), StoreError> {
        // The erases below do not go through the adapter.
        #[cfg(feature = "lfs-cache")]
        self.cache.clear();
        let mut buf = [0u8; 64];
        for block in 0..D::BLOCK_COUNT {
            let off = u32::try_from(block * D::BLOCK_SIZE).map_err(|_| StoreError::Io)?;
            let mut blank = true;
            for chunk in 0..D::BLOCK_SIZE / buf.len() {
                let at = off + u32::try_from(chunk * buf.len()).map_err(|_| StoreError::Io)?;
                self.dev.read(at, &mut buf).map_err(|_| StoreError::Io)?;
                if buf.iter().any(|&b| b != 0xFF) {
                    blank = false;
                    break;
                }
            }
            if !blank {
                let len = u32::try_from(D::BLOCK_SIZE).map_err(|_| StoreError::Io)?;
                self.dev.erase(off, len).map_err(|_| StoreError::Io)?;
            }
        }
        let mut cfg = Config::default();
        cfg.disk_version = version;
        let mut ad = Adapter {
            dev: &mut self.dev,
            writable: true,
            #[cfg(feature = "lfs-cache")]
            cache: &mut self.cache,
        };
        Filesystem::format_with_config(&mut ad, cfg).map_err(store_error)?;
        self.mount_as(true, |_| Ok(())).map_err(store_error)
    }

    /// Mounts for one operation with the volume's own disk version (so a mount never upgrades or
    /// downgrades it), runs `f`, unmounts. Never formats. Writes go through only if the volume is
    /// writable.
    ///
    /// # Errors
    ///
    /// The littlefs error of the mount or of `f`.
    pub(crate) fn with_fs<R>(
        &mut self,
        f: impl FnOnce(&Filesystem<'_, Adapter<'_, D>>) -> littlefs2::io::Result<R>,
    ) -> littlefs2::io::Result<R> {
        self.mount_as(self.writable, f)
    }

    fn mount_as<R>(
        &mut self,
        writable: bool,
        f: impl FnOnce(&Filesystem<'_, Adapter<'_, D>>) -> littlefs2::io::Result<R>,
    ) -> littlefs2::io::Result<R> {
        let mut ad = Adapter {
            dev: &mut self.dev,
            writable,
            #[cfg(feature = "lfs-cache")]
            cache: &mut self.cache,
        };
        let mut cfg = Config::default();
        let mut b0 = [0u8; 64];
        let mut b1 = [0u8; 64];
        if ad.read(0, &mut b0).is_ok()
            && ad.read(D::BLOCK_SIZE, &mut b1).is_ok()
            && let Some(v) = superblock::disk_version(&b0, &b1)
            && superblock::mountable(v)
        {
            cfg.disk_version = v;
        }
        #[cfg(not(feature = "lfs-cache"))]
        return Filesystem::mount_and_then_with_config(&mut ad, cfg, f);
        #[cfg(feature = "lfs-cache")]
        {
            let mut mounted = false;
            let r = Filesystem::mount_and_then_with_config(&mut ad, cfg, |fs| {
                mounted = true;
                f(fs)
            });
            // A block misread once must not stay: the next mount reads the flash again. Other
            // errors of `f` (a missing file, no space) say nothing about the blocks held.
            if let Err(e) = &r
                && (!mounted || *e == LfsError::CORRUPTION)
            {
                self.cache.clear();
            }
            r
        }
    }

    /// The on-disk version of the volume, if its superblock can be read.
    pub fn disk_version(&mut self) -> Option<u32> {
        let mut b0 = [0u8; 64];
        let mut b1 = [0u8; 64];
        self.dev.read(0, &mut b0).ok()?;
        self.dev
            .read(u32::try_from(D::BLOCK_SIZE).ok()?, &mut b1)
            .ok()?;
        superblock::disk_version(&b0, &b1)
    }
}
