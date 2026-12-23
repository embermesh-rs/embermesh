//! Host storage backends: files in a directory, or RAM.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use embermesh::storage::{Storage, StorageUsage, StoreError, WriteSource};

/// Largest file `DirStorage` will assemble in memory for a write.
const MAX_FILE: usize = 1 << 20;

/// Why a volume path was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// The path is empty or names the volume root itself.
    Empty,
    /// The path contains `..`, `.`, a drive prefix, a backslash or a NUL byte.
    Escape,
}

/// Maps a volume path (`/prefs.json`, `/repeater/acl`) to a path under `root`.
///
/// # Errors
///
/// [`PathError`] if the path is empty or could leave `root`.
pub fn resolve(root: &Path, path: &str) -> Result<PathBuf, PathError> {
    if path.contains(['\\', '\0']) {
        return Err(PathError::Escape);
    }
    let rel = path.trim_start_matches('/');
    if rel.is_empty() {
        return Err(PathError::Empty);
    }
    let mut out = root.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(p) => out.push(p),
            _ => return Err(PathError::Escape),
        }
    }
    Ok(out)
}

fn io_err(e: &std::io::Error) -> StoreError {
    match e.kind() {
        std::io::ErrorKind::NotFound => StoreError::NotFound,
        _ => StoreError::Io,
    }
}

fn collect<S: WriteSource>(src: &mut S) -> Result<Vec<u8>, StoreError> {
    let mut data = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let n = src.next_chunk(&mut buf);
        if n == 0 {
            return Ok(data);
        }
        if data.len() + n > MAX_FILE {
            return Err(StoreError::NoSpace);
        }
        data.extend_from_slice(&buf[..n]);
    }
}

/// A volume kept as files under a directory. Writes go to a temporary file that is synced and
/// renamed; paths that could leave the directory, or that pass through a symbolic link, are
/// refused (`StoreError::Io`).
#[derive(Debug, Clone)]
pub struct DirStorage {
    root: PathBuf,
    /// The canonical state directory this volume must be a direct child of, if known.
    guard: Option<PathBuf>,
    /// Answer of [`Storage::atomic_replace_preferred`]: `true` models `/ext`, which can hold two
    /// copies of a file; the default `false` models ZephCore's internal volume.
    pub atomic_preferred: bool,
}

/// Size the simulator reports for a volume in [`Storage::usage`], KiB (a 2 MB `/ext`).
pub const SIM_VOLUME_KB: u32 = 2048;

/// Files and directories of the datastore that [`Storage::format`] removes. Anything else in
/// the volume directory (for example the `SIM_ONLY` marker) is left alone.
const DATASTORE_FILES: [&str; 5] = [
    "prefs.json",
    "new_prefs",
    "contacts3",
    "channels2",
    "adv_blobs",
];
const DATASTORE_DIRS: [&str; 3] = ["repeater", "kiss", "probe"];

/// Whether `name` (a file in the volume root) belongs to the datastore: the fixed files, the
/// identities, and the contacts chunks, their temporary files and the migration marker.
fn is_datastore_file(name: &str) -> bool {
    name.starts_with("_main.id")
        || DATASTORE_FILES.contains(&name)
        || embermesh::datastore::is_contacts_path(&std::format!("/{name}"))
}

/// Shrinks `f` to `len` bytes; growth is refused (see [`Storage::truncate`]).
fn shrink(f: &mut Vec<u8>, len: u32) -> Result<(), StoreError> {
    let len = usize::try_from(len).map_err(|_| StoreError::Io)?;
    if len > f.len() {
        return Err(StoreError::Io);
    }
    f.truncate(len);
    Ok(())
}

fn make_dirs(p: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(p)
}

fn create_file_opts() -> fs::OpenOptions {
    let mut o = fs::OpenOptions::new();
    o.write(true);
    #[cfg(unix)]
    o.mode(0o600);
    o
}

impl DirStorage {
    /// A volume rooted at `root`, which is created if missing.
    ///
    /// # Errors
    ///
    /// The I/O error if the directory cannot be created.
    pub fn new(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        make_dirs(&root)?;
        Ok(Self {
            root,
            guard: None,
            atomic_preferred: false,
        })
    }

    /// The volume of node `name` under `state_dir`: `state_dir/name`, created if missing. The
    /// canonical volume root must be a direct child of the canonical `state_dir`, and
    /// [`Storage::format`] re-checks that before it deletes anything.
    ///
    /// # Errors
    ///
    /// An I/O error, or `InvalidInput` if the name is not a plain directory name or the volume
    /// would not be a direct child of the state directory.
    pub fn in_state_dir(state_dir: &Path, name: &str) -> std::io::Result<Self> {
        let bad = |m| std::io::Error::new(std::io::ErrorKind::InvalidInput, m);
        if !crate::script::valid_name(name) {
            return Err(bad("node name is not a plain directory name"));
        }
        make_dirs(state_dir)?;
        let guard = state_dir.canonicalize()?;
        let root = guard.join(name);
        make_dirs(&root)?;
        let canon = root.canonicalize()?;
        if canon.parent() != Some(guard.as_path()) {
            return Err(bad("volume is not a direct child of the state directory"));
        }
        Ok(Self {
            root: canon,
            guard: Some(guard),
            atomic_preferred: false,
        })
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The host path of a volume path. Refuses `..` escapes and any component below the root
    /// that is a symbolic link (checked with `symlink_metadata`, so links are never followed).
    fn path(&self, p: &str) -> Result<PathBuf, StoreError> {
        let full = resolve(&self.root, p).map_err(|_| StoreError::Io)?;
        let rel = full.strip_prefix(&self.root).map_err(|_| StoreError::Io)?;
        let mut cur = self.root.clone();
        for c in rel.components() {
            cur.push(c);
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => return Err(StoreError::Io),
                Ok(_) => {}
                // Missing components are created later by this storage, never as links.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => return Err(StoreError::Io),
            }
        }
        Ok(full)
    }
}

impl Storage for DirStorage {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        let mut f = fs::File::open(self.path(path)?).map_err(|e| io_err(&e))?;
        f.seek(SeekFrom::Start(u64::from(offset)))
            .map_err(|e| io_err(&e))?;
        let mut n = 0;
        while n < buf.len() {
            match f.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io_err(&e)),
            }
        }
        Ok(n)
    }

    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        let m = fs::metadata(self.path(path)?).map_err(|e| io_err(&e))?;
        u32::try_from(m.len()).map_err(|_| StoreError::Io)
    }

    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        let dst = self.path(path)?;
        let data = collect(src)?;
        if let Some(dir) = dst.parent() {
            make_dirs(dir).map_err(|e| io_err(&e))?;
        }
        let mut tmp_name = dst.file_name().ok_or(StoreError::Io)?.to_os_string();
        tmp_name.push(".tmp");
        let tmp = dst.with_file_name(tmp_name);
        let res = (|| {
            // A stale or planted temporary is removed (a link is removed, never followed),
            // then the new one must not exist.
            if fs::symlink_metadata(&tmp).is_ok() {
                fs::remove_file(&tmp)?;
            }
            let mut f = create_file_opts().create_new(true).open(&tmp)?;
            f.write_all(&data)?;
            f.sync_all()?;
            fs::rename(&tmp, &dst)
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(io_err(&e));
        }
        Ok(())
    }

    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        let dst = self.path(path)?;
        let data = collect(src)?;
        if let Some(dir) = dst.parent() {
            make_dirs(dir).map_err(|e| io_err(&e))?;
        }
        let res = (|| {
            let mut f = create_file_opts().create(true).truncate(false).open(&dst)?;
            f.write_all(&data)?;
            f.set_len(data.len() as u64)?;
            f.sync_all()
        })();
        res.map_err(|e| io_err(&e))
    }

    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        let dst = self.path(path)?;
        let res = (|| {
            // The file must exist; this never creates one.
            let mut f = fs::OpenOptions::new().read(true).write(true).open(&dst)?;
            f.seek(SeekFrom::Start(u64::from(offset)))?;
            f.write_all(data)?;
            f.sync_all()
        })();
        res.map_err(|e| io_err(&e))
    }

    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        let dst = self.path(path)?;
        let f = fs::OpenOptions::new()
            .write(true)
            .open(&dst)
            .map_err(|e| io_err(&e))?;
        let cur = f.metadata().map_err(|e| io_err(&e))?.len();
        if u64::from(len) > cur {
            return Err(StoreError::Io);
        }
        f.set_len(u64::from(len))
            .and_then(|()| f.sync_all())
            .map_err(|e| io_err(&e))
    }

    fn atomic_replace_preferred(&self, _path: &str) -> bool {
        self.atomic_preferred
    }

    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        fn walk(dir: &Path, depth: u8) -> std::io::Result<u64> {
            let mut total = 0;
            for e in fs::read_dir(dir)? {
                let e = e?;
                let ft = e.file_type()?;
                if ft.is_file() {
                    total += e.metadata()?.len();
                } else if ft.is_dir() && depth < 4 {
                    total += walk(&e.path(), depth + 1)?;
                }
            }
            Ok(total)
        }
        let used = walk(&self.root, 0).map_err(|e| io_err(&e))?;
        Ok(StorageUsage {
            used_kb: u32::try_from(used.div_ceil(1024)).unwrap_or(u32::MAX),
            total_kb: SIM_VOLUME_KB,
        })
    }

    /// Links are left out, like everywhere here, and so are names that are not UTF-8.
    async fn list_files(
        &mut self,
        dir: &str,
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), StoreError> {
        let full = if dir == "/" {
            self.root.clone()
        } else {
            self.path(dir)?
        };
        let entries = match fs::read_dir(full) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            r => r.map_err(|e| io_err(&e))?,
        };
        for entry in entries {
            let entry = entry.map_err(|e| io_err(&e))?;
            if entry.file_type().map_err(|e| io_err(&e))?.is_file()
                && let Some(name) = entry.file_name().to_str()
            {
                visit(name);
            }
        }
        Ok(())
    }

    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        fs::remove_file(self.path(path)?).map_err(|e| io_err(&e))
    }

    async fn format(&mut self) -> Result<(), StoreError> {
        if let Some(guard) = &self.guard {
            let canon = self.root.canonicalize().map_err(|e| io_err(&e))?;
            if canon.parent() != Some(guard.as_path()) {
                return Err(StoreError::Io);
            }
        }
        let entries = fs::read_dir(&self.root).map_err(|e| io_err(&e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io_err(&e))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let p = entry.path();
            // `file_type` does not follow links: a link is removed itself, never entered.
            let ft = entry.file_type().map_err(|e| io_err(&e))?;
            let res = if is_datastore_file(name) {
                fs::remove_file(&p)
            } else if DATASTORE_DIRS.contains(&name) {
                if ft.is_dir() {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                }
            } else {
                continue;
            };
            res.map_err(|e| io_err(&e))?;
        }
        Ok(())
    }
}

/// Largest file a [`RamVolume`] holds (a full companion `contacts3` is 350 x 152 = 53,200 B).
pub const RAM_FILE_MAX: usize = 64 * 1024;
/// Most files a [`RamVolume`] holds (companion and repeater layouts plus adv blobs, and the 48
/// contacts overflow files and their migration marker).
pub const RAM_FILES_MAX: usize = 320;

/// The simulator's RAM volume: files on the heap in a sorted map, so a node costs only what it
/// stores. Writes are staged and applied whole, so a refused write keeps the old file.
#[derive(Debug, Default, Clone)]
pub struct RamVolume {
    files: std::collections::BTreeMap<String, Vec<u8>>,
    /// Answer of [`Storage::atomic_replace_preferred`] (see [`DirStorage::atomic_preferred`]).
    pub atomic_preferred: bool,
}

impl RamVolume {
    /// An empty volume.
    pub fn new() -> Self {
        Self::default()
    }

    /// The paths of all files, sorted.
    pub fn paths(&self) -> Vec<&str> {
        self.files.keys().map(String::as_str).collect()
    }

    fn put<S: WriteSource>(&mut self, path: &str, src: &mut S) -> Result<(), StoreError> {
        if path.trim_start_matches('/').is_empty() || path.contains('\0') {
            return Err(StoreError::Io);
        }
        let mut data = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            let n = src.next_chunk(&mut buf);
            if n == 0 {
                break;
            }
            if data.len() + n > RAM_FILE_MAX {
                return Err(StoreError::NoSpace);
            }
            data.extend_from_slice(&buf[..n]);
        }
        if !self.files.contains_key(path) && self.files.len() >= RAM_FILES_MAX {
            return Err(StoreError::NoSpace);
        }
        self.files.insert(path.to_string(), data);
        Ok(())
    }
}

impl Storage for RamVolume {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        let f = self.files.get(path).ok_or(StoreError::NotFound)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(f.len());
        let n = buf.len().min(f.len() - start);
        buf[..n].copy_from_slice(&f[start..start + n]);
        Ok(n)
    }
    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        let f = self.files.get(path).ok_or(StoreError::NotFound)?;
        u32::try_from(f.len()).map_err(|_| StoreError::Io)
    }
    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.put(path, src)
    }
    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.put(path, src)
    }
    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        let f = self.files.get_mut(path).ok_or(StoreError::NotFound)?;
        let start = usize::try_from(offset).map_err(|_| StoreError::NoSpace)?;
        let end = start.checked_add(data.len()).ok_or(StoreError::NoSpace)?;
        if end > RAM_FILE_MAX {
            return Err(StoreError::NoSpace);
        }
        if end > f.len() {
            f.resize(end, 0);
        }
        f[start..end].copy_from_slice(data);
        Ok(())
    }
    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        shrink(self.files.get_mut(path).ok_or(StoreError::NotFound)?, len)
    }
    fn atomic_replace_preferred(&self, _path: &str) -> bool {
        self.atomic_preferred
    }
    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        let used: usize = self.files.values().map(Vec::len).sum();
        Ok(StorageUsage {
            used_kb: u32::try_from(used.div_ceil(1024)).unwrap_or(u32::MAX),
            total_kb: SIM_VOLUME_KB,
        })
    }

    async fn list_files(
        &mut self,
        dir: &str,
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), StoreError> {
        let dir = dir.trim_end_matches('/');
        for name in self
            .files
            .keys()
            .filter_map(|p| p.strip_prefix(dir)?.strip_prefix('/'))
            .filter(|n| !n.contains('/'))
        {
            visit(name);
        }
        Ok(())
    }

    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        self.files
            .remove(path)
            .map(|_| ())
            .ok_or(StoreError::NotFound)
    }
    async fn format(&mut self) -> Result<(), StoreError> {
        self.files.clear();
        Ok(())
    }
}

/// A node's volume: RAM (lost with the process) or a directory.
#[derive(Debug)]
pub enum NodeStorage {
    /// In-memory volume.
    Ram(RamVolume),
    /// Directory-backed volume.
    Dir(DirStorage),
}

impl NodeStorage {
    /// An empty RAM volume.
    pub fn ram() -> Self {
        Self::Ram(RamVolume::new())
    }
}

macro_rules! each {
    ($self:ident, $s:ident => $e:expr) => {
        match $self {
            NodeStorage::Ram($s) => $e,
            NodeStorage::Dir($s) => $e,
        }
    };
}

impl Storage for NodeStorage {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        each!(self, s => s.read(path, offset, buf).await)
    }
    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        each!(self, s => s.len(path).await)
    }
    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        each!(self, s => s.write_atomic(path, src).await)
    }
    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        each!(self, s => s.write_in_place(path, src).await)
    }
    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        each!(self, s => s.write_at(path, offset, data).await)
    }
    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        each!(self, s => s.truncate(path, len).await)
    }
    fn atomic_replace_preferred(&self, path: &str) -> bool {
        each!(self, s => s.atomic_replace_preferred(path))
    }
    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        each!(self, s => s.usage().await)
    }
    fn discards_writes(&self) -> bool {
        each!(self, s => s.discards_writes())
    }
    async fn list_files(
        &mut self,
        dir: &str,
        visit: &mut dyn FnMut(&str),
    ) -> Result<(), StoreError> {
        each!(self, s => s.list_files(dir, visit).await)
    }
    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        each!(self, s => s.remove(path).await)
    }
    async fn format(&mut self) -> Result<(), StoreError> {
        each!(self, s => s.format().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_refuses_escapes() {
        let root = Path::new("/r");
        assert_eq!(resolve(root, "/a/b"), Ok(PathBuf::from("/r/a/b")));
        assert_eq!(resolve(root, "//a"), Ok(PathBuf::from("/r/a")));
        assert_eq!(resolve(root, "/../x"), Err(PathError::Escape));
        assert_eq!(resolve(root, "/a/../../x"), Err(PathError::Escape));
        assert_eq!(resolve(root, "/a/./b"), Ok(PathBuf::from("/r/a/b")));
        assert_eq!(resolve(root, "/"), Err(PathError::Empty));
        assert_eq!(resolve(root, ""), Err(PathError::Empty));
        assert_eq!(resolve(root, "/a\\b"), Err(PathError::Escape));
        assert_eq!(resolve(root, "/a\0b"), Err(PathError::Escape));
    }

    fn block_on<F: core::future::Future>(f: F) -> F::Output {
        embermesh::storage::ram::block_on(f)
    }

    fn truncate_contract(s: &mut NodeStorage) {
        use embermesh::storage::SliceSource;
        assert_eq!(block_on(s.truncate("/a", 0)), Err(StoreError::NotFound));
        block_on(s.write_atomic("/a", &mut SliceSource::new(b"abcdef"))).unwrap();
        block_on(s.truncate("/a", 6)).unwrap();
        assert_eq!(block_on(s.len("/a")), Ok(6));
        block_on(s.truncate("/a", 2)).unwrap();
        assert_eq!(block_on(s.len("/a")), Ok(2));
        assert_eq!(block_on(s.truncate("/a", 3)), Err(StoreError::Io));
        let mut b = [0u8; 8];
        assert_eq!(block_on(s.read("/a", 0, &mut b)), Ok(2));
        assert_eq!(&b[..2], b"ab");
        block_on(s.truncate("/a", 0)).unwrap();
        assert_eq!(block_on(s.len("/a")), Ok(0));
    }

    #[test]
    fn truncate_shrinks_and_refuses_growth_on_every_backend() {
        truncate_contract(&mut NodeStorage::ram());
        let dir = std::env::temp_dir().join(format!("em-host-trunc-{}", std::process::id()));
        truncate_contract(&mut NodeStorage::Dir(DirStorage::new(&dir).unwrap()));
        let _ = fs::remove_dir_all(&dir);
    }

    fn listing_contract(s: &mut NodeStorage) {
        use embermesh::extension::{ExtStore, Section};
        use embermesh::storage::SliceSource;
        fn names(s: &mut NodeStorage, dir: &str) -> Vec<String> {
            let mut v = Vec::new();
            block_on(s.list_files(dir, &mut |n| v.push(n.to_owned()))).unwrap();
            v.sort();
            v
        }
        assert!(!s.discards_writes(), "both keep what is written");
        assert_eq!(names(s, "/x"), [""; 0], "a missing directory");
        for p in ["/x/b", "/x/a.tmp", "/x/sub/c", "/xy"] {
            block_on(s.write_atomic(p, &mut SliceSource::new(b"1"))).unwrap();
        }
        assert_eq!(names(s, "/x"), ["a.tmp", "b"]);
        assert_eq!(names(s, "/"), ["xy"]);

        // The extension store cleans up on them.
        let mut st = ExtStore::new(&mut *s);
        block_on(async {
            st.commit(0, &[Section { id: 0, data: b"d" }])
                .await
                .unwrap();
            st.write_file("keep", b"k").await.unwrap();
            st.write_file("drop", b"d").await.unwrap();
            st.clean_up().await.unwrap();
            st.remove_files(|n| n == "keep").await.unwrap();
        });
        assert_eq!(names(s, "/x"), ["b", "f-keep", "i00", "s0000a"]);
    }

    #[test]
    fn listing_gives_the_files_of_one_directory_on_every_backend() {
        listing_contract(&mut NodeStorage::ram());
        let dir = std::env::temp_dir().join(format!("em-host-list-{}", std::process::id()));
        let mut s = DirStorage::new(&dir).unwrap();
        listing_contract(&mut NodeStorage::Dir(s.clone()));
        for bad in ["/..", "/x/../..", ""] {
            let listed = block_on(s.list_files(bad, &mut |_| ()));
            assert_eq!(listed, Err(StoreError::Io), "{bad:?}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("xy"), dir.join("x/link")).unwrap();
            std::os::unix::fs::symlink(dir.join("x"), dir.join("dirlink")).unwrap();
            block_on(s.list_files("/x", &mut |n| assert_ne!(n, "link"))).unwrap();
            let listed = block_on(s.list_files("/dirlink", &mut |_| ()));
            assert_eq!(listed, Err(StoreError::Io), "a link is not followed");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_removes_the_contacts_chunks_and_marker() {
        use embermesh::storage::SliceSource;
        let dir = std::env::temp_dir().join(format!("em-host-fmt-{}", std::process::id()));
        let mut s = DirStorage::new(&dir).unwrap();
        for p in [
            "/contacts3",
            "/contacts3.000",
            "/contacts3.012.tmp",
            "/contacts3.mig",
            "/keep",
        ] {
            block_on(s.write_atomic(p, &mut SliceSource::new(b"x"))).unwrap();
        }
        block_on(s.format()).unwrap();
        for p in [
            "/contacts3",
            "/contacts3.000",
            "/contacts3.012.tmp",
            "/contacts3.mig",
        ] {
            assert_eq!(block_on(s.len(p)), Err(StoreError::NotFound), "{p}");
        }
        assert_eq!(block_on(s.len("/keep")), Ok(1), "not a datastore file");
        assert!(!is_datastore_file("contacts30") && !is_datastore_file("keep"));
        let _ = fs::remove_dir_all(&dir);
    }
}
