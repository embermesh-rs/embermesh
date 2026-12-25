//! The files of an app, read from the card once: what is hashed is what runs.
//!
//! The hash is
//!
//! ```text
//! SHA-256( "embermesh/app/v1\0" | count u32 LE |
//!          for each file, ascending by name bytes:
//!            name length u8 | name (uppercase, "MAIN.LUA") | length u32 LE | bytes )
//! ```
//!
//! `APP.CFG` is one of the files, so the hash covers the name, the version, the permissions and the
//! memory. Assets are not covered: they can change without a new question to the user.

use alloc::string::String;
use alloc::vec::Vec;

use sha2::{Digest, Sha256};

use crate::cfg::{AppId, Broken, Cfg, Perms, parse};

/// The most bytes in `APP.CFG` and all `.LUA` files together.
pub const CODE_MAX: usize = 256 * 1024;
/// The most `.LUA` files.
pub const LUA_FILES_MAX: usize = 32;
/// What an app's memory must hold besides its sources. A source takes 5 bytes more than its name
/// and its text.
pub const HEAP_MIN: usize = 48 * 1024;
const SOURCE_EXTRA: usize = 5;

/// A file as it was read from the card.
#[derive(Clone, PartialEq, Eq)]
pub struct FileBuf {
    /// Its 8.3 name, uppercase: `APP.CFG`, `MAIN.LUA`.
    pub name: heapless::String<12>,
    /// All of its bytes.
    pub data: Vec<u8>,
}

impl core::fmt::Debug for FileBuf {
    /// Without the name and the content.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "<{} bytes>", self.data.len())
    }
}

/// The hash of an app's files, in whatever order they are, as described above. It checks nothing:
/// [`Package::build`] does, and only its hash decides anything.
pub fn hash_files(files: &[FileBuf]) -> [u8; 32] {
    let mut sorted: Vec<&FileBuf> = files.iter().collect();
    sorted.sort_unstable_by_key(|f| f.name.as_bytes());
    hash_sorted(sorted.into_iter())
}

/// An insertion sort: there are few files, and the standard library's sort costs about 2 KiB of flash
/// more.
fn sort_by_name(files: &mut [FileBuf]) {
    for i in 1..files.len() {
        for j in (1..=i).rev() {
            if files[j - 1].name.as_bytes() <= files[j].name.as_bytes() {
                break;
            }
            files.swap(j - 1, j);
        }
    }
}

/// [`hash_files`] for files in the order of their names.
fn hash_sorted<'a>(files: impl ExactSizeIterator<Item = &'a FileBuf>) -> [u8; 32] {
    let mut h = hash_start(files.len());
    for f in files {
        hash_head(&mut h, f);
        h.update(&f.data);
    }
    h.finalize().into()
}

/// What comes before the first of `count` files.
fn hash_start(count: usize) -> Sha256 {
    let mut h = Sha256::new();
    h.update(b"embermesh/app/v1\0");
    h.update((count as u32).to_le_bytes());
    h
}

/// What comes before the bytes of a file.
fn hash_head(h: &mut Sha256, f: &FileBuf) {
    // At most 12 bytes; a file on a FAT card is shorter than 4 GiB.
    h.update([f.name.len() as u8]);
    h.update(f.name.as_bytes());
    h.update((f.data.len() as u32).to_le_bytes());
}

const CFG_NAME: &str = "APP.CFG";
const MAIN_NAME: &str = "MAIN.LUA";

/// Whether an app's `name` is that of a source: an id and `.LUA`.
fn is_source(name: &str) -> bool {
    name.strip_suffix(".LUA")
        .is_some_and(|base| AppId::new(base.as_bytes()).is_some())
}

/// A checked app. This is the only way to an app that can run: it owns the bytes that were hashed,
/// and nothing changes them.
pub struct Package {
    cfg: Cfg,
    files: Vec<FileBuf>,
    hash: [u8; 32],
}

impl core::fmt::Debug for Package {
    /// Without the description and the content.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Package")
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

/// An app whose files are checked and being hashed, a piece at a time: hashing [`CODE_MAX`] bytes at
/// once can take longer than a device may stand still. It owns the files until it is a [`Package`].
pub struct Hashing {
    cfg: Cfg,
    files: Vec<FileBuf>,
    hash: Sha256,
    /// The file that is next, or being hashed.
    file: usize,
    /// So many bytes of it are done.
    at: usize,
}

impl core::fmt::Debug for Hashing {
    /// Without the files.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Hashing")
            .field("file", &self.file)
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

impl Hashing {
    /// Hashes about `max` bytes more, and one at least. Whether there is more to do.
    pub fn step(&mut self, max: usize) -> bool {
        let mut left = max.max(1);
        while let Some(f) = self.files.get(self.file) {
            if left == 0 {
                return true;
            }
            if self.at == 0 {
                hash_head(&mut self.hash, f);
            }
            let n = left.min(f.data.len() - self.at);
            self.hash.update(&f.data[self.at..self.at + n]);
            self.at += n;
            left -= n;
            if self.at == f.data.len() {
                self.file += 1;
                self.at = 0;
            }
        }
        false
    }

    /// The app, with whatever was not hashed yet hashed now.
    pub fn finish(mut self) -> Package {
        while self.step(usize::MAX) {}
        Package {
            cfg: self.cfg,
            files: self.files,
            hash: self.hash.finalize().into(),
        }
    }
}

impl Package {
    /// Checks and hashes the `files` of the app in `folder`: its `APP.CFG` and every `.LUA` file, in
    /// any order. `served` as in [`cfg::parse`](crate::cfg::parse).
    ///
    /// A file with any other name is dropped: it is not hashed and cannot run.
    ///
    /// # Errors
    ///
    /// The first thing that is wrong, see [`Broken`]. Two files with one name are
    /// [`Broken::DuplicateFile`], never one of the two. `APP.CFG` comes before the limits, so that an
    /// app for a newer firmware is [`Broken::NeedsNewer`] also when it breaks one of them.
    pub fn build(folder: AppId, files: Vec<FileBuf>, served: Perms) -> Result<Self, Broken> {
        Self::begin(folder, files, served).map(Hashing::finish)
    }

    /// Like [`Package::build`], but only checks: the hashing is left to [`Hashing`].
    ///
    /// # Errors
    ///
    /// As [`Package::build`].
    pub fn begin(folder: AppId, files: Vec<FileBuf>, served: Perms) -> Result<Hashing, Broken> {
        let mut files = files;
        files.retain(|f| f.name == CFG_NAME || is_source(&f.name));
        sort_by_name(&mut files);
        if files.windows(2).any(|w| w[0].name == w[1].name) {
            return Err(Broken::DuplicateFile);
        }
        let text = files.iter().find(|f| f.name == CFG_NAME);
        let cfg = parse(&text.ok_or(Broken::NoCfg)?.data, &folder, served)?;
        if !files.iter().any(|f| f.name == MAIN_NAME) {
            return Err(Broken::NoMain);
        }
        // `APP.CFG` is the one that is no source.
        if files.len() - 1 > LUA_FILES_MAX {
            return Err(Broken::TooManyFiles);
        }
        let sum = |all: usize, n: usize| all.saturating_add(n);
        if files.iter().map(|f| f.data.len()).fold(0, sum) > CODE_MAX {
            return Err(Broken::TooBigCode);
        }
        let loaded = files
            .iter()
            .filter(|f| f.name != CFG_NAME)
            .map(|f| SOURCE_EXTRA + f.name.len() + f.data.len())
            .fold(HEAP_MIN, sum);
        if loaded > usize::from(cfg.memory_kib) * 1024 {
            return Err(Broken::CodeOverMemory);
        }
        let hash = hash_start(files.len());
        Ok(Hashing {
            cfg,
            files,
            hash,
            file: 0,
            at: 0,
        })
    }

    /// What `APP.CFG` says.
    pub fn cfg(&self) -> &Cfg {
        &self.cfg
    }

    /// The hash. Compare all of it: the 8 bytes a page shows are easy to match on purpose.
    pub fn hash(&self) -> &[u8; 32] {
        &self.hash
    }

    /// The very buffers that were hashed, for the interpreter: lowercase names (`main.lua`), without
    /// `APP.CFG`.
    pub fn into_sources(self) -> Vec<(String, Vec<u8>)> {
        self.files
            .into_iter()
            .filter(|f| f.name != CFG_NAME)
            .map(|f| (f.name.to_ascii_lowercase(), f.data))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{format, vec};

    use super::*;

    fn file(name: &str, data: &[u8]) -> FileBuf {
        FileBuf {
            name: name.try_into().expect("a short name"),
            data: data.to_vec(),
        }
    }

    #[test]
    fn debug_output_has_only_lengths() {
        let cfg = "api=1\nid=DICE\nname=Secret\nversion=1\n";
        let files = vec![file("APP.CFG", cfg.as_bytes()), file("MAIN.LUA", b"hush()")];
        let shown = format!("{:?}", files[1]);
        assert_eq!(shown, "<6 bytes>");
        let folder = AppId::new(b"DICE").expect("an id");
        let p = Package::build(folder, files, Perms::NONE).expect("a good app");
        let shown = format!("{p:?}");
        assert!(shown.contains("<6 bytes>"), "{shown}");
        for no in ["Secret", "DICE", "MAIN", "hush", "104"] {
            assert!(!shown.contains(no), "{shown}");
        }
    }

    #[test]
    fn the_hash_is_the_documented_one() {
        // Computed with Python's hashlib from the description of the format.
        let want = "c2c27fc142f947cda5ffd2f4d7efe7d25800854016bdb06f0bec1ea0c98fbee9";
        let (cfg, main) = (file("APP.CFG", b"api=1\n"), file("MAIN.LUA", b"return 1"));
        for files in [[cfg.clone(), main.clone()], [main, cfg]] {
            let hex: String = hash_files(&files)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(hex, want);
        }
    }

    #[test]
    fn the_hash_sees_names_and_where_files_end() {
        let one = hash_files(&[file("A.LUA", b"xy"), file("B.LUA", b"")]);
        for other in [
            [file("A.LUA", b"x"), file("B.LUA", b"y")],
            [file("A.LUA", b""), file("B.LUA", b"xy")],
            [file("A.LUA", b"xy"), file("C.LUA", b"")],
        ] {
            assert_ne!(hash_files(&other), one);
        }
        assert_ne!(hash_files(&[file("A.LUA", b"xy")]), one);
    }
    const CFG: &str = "api=1\nid=SNAKE\nname=Snake\nversion=1.2\n";

    fn snake() -> AppId {
        AppId::new(b"SNAKE").expect("an id")
    }

    fn build(files: Vec<FileBuf>) -> Result<Package, Broken> {
        Package::build(snake(), files, Perms::FULLSCREEN)
    }

    /// An app with `more` files.
    fn app(more: Vec<FileBuf>) -> Vec<FileBuf> {
        let mut files = vec![
            file("APP.CFG", CFG.as_bytes()),
            file("MAIN.LUA", b"return 1"),
        ];
        files.extend(more);
        files
    }

    fn app_with_cfg(cfg: &str, main: usize) -> Vec<FileBuf> {
        vec![
            file("APP.CFG", cfg.as_bytes()),
            file("MAIN.LUA", &vec![b' '; main]),
        ]
    }

    #[test]
    fn a_package_has_the_hash_and_the_bytes_of_its_files() {
        let files = app(vec![file("UTIL.LUA", b"-- u"), file("A-1.LUA", b"")]);
        let want = hash_files(&files);
        for turn in 0..files.len() {
            let mut files = files.clone();
            files.rotate_left(turn);
            let p = build(files).expect("a good app");
            assert_eq!(p.hash(), &want, "the order of reading does not matter");
            assert_eq!(p.cfg().name, "Snake");
            let sources = p.into_sources();
            let names: Vec<&str> = sources.iter().map(|s| s.0.as_str()).collect();
            assert_eq!(names, ["a-1.lua", "main.lua", "util.lua"]);
            assert_eq!(sources[1].1, b"return 1");
            assert_eq!(sources[2].1, b"-- u");
        }
    }

    #[test]
    fn hashing_in_pieces_gives_the_same_hash() {
        let files = app(vec![file("A.LUA", b""), file("B.LUA", &[b'-'; 300])]);
        let want = hash_files(&files);
        for piece in [0, 1, 2, 63, 64, 65, 100, 1000, usize::MAX] {
            let mut h =
                Package::begin(snake(), files.clone(), Perms::FULLSCREEN).expect("a good app");
            let mut steps = 1;
            while h.step(piece) {
                steps += 1;
            }
            let bytes: usize = files.iter().map(|f| f.data.len()).sum();
            assert!(steps <= bytes / piece.max(1) + 1, "{piece}: {steps} steps");
            assert!(!h.step(piece), "it stays done");
            assert_eq!(h.finish().hash(), &want, "in pieces of {piece}");
            // Whoever does not wait gets the same.
            let mut h =
                Package::begin(snake(), files.clone(), Perms::FULLSCREEN).expect("a good app");
            h.step(piece);
            assert_eq!(h.finish().hash(), &want);
        }
    }

    #[test]
    fn the_hash_of_a_package_is_the_documented_one() {
        // Computed with Python's hashlib from the description of the format.
        let want = "639f79f3f93a2fb681d1dbdced97f41471f6120e36ce1f60752f7bfe043fcf1c";
        let p = build(app(vec![file("UTIL.LUA", b"-- u")])).expect("a good app");
        let hex: String = p.hash().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, want);
    }

    #[test]
    fn every_changed_byte_changes_the_hash() {
        let files = app(vec![file("UTIL.LUA", b"-- u")]);
        let want = *build(files.clone()).expect("a good app").hash();
        for f in 0..files.len() {
            for at in 0..files[f].data.len() {
                for bit in 0..8 {
                    let mut files = files.clone();
                    files[f].data[at] ^= 1 << bit;
                    assert_ne!(hash_files(&files), want);
                    if let Ok(p) = build(files) {
                        assert_ne!(p.hash(), &want);
                    }
                }
            }
        }
        let renamed = app(vec![file("UTIM.LUA", b"-- u")]);
        assert_ne!(build(renamed).expect("a good app").hash(), &want);
        assert_ne!(build(app(vec![])).expect("a good app").hash(), &want);
    }

    #[test]
    fn a_file_name_is_there_once() {
        for name in ["APP.CFG", "MAIN.LUA", "UTIL.LUA"] {
            let mut files = app(vec![file("UTIL.LUA", b"")]);
            files.push(file(name, b"other"));
            assert_eq!(build(files).err(), Some(Broken::DuplicateFile), "{name}");
        }
    }

    #[test]
    fn files_that_are_no_part_of_an_app_neither_count_nor_run() {
        let want = *build(app(vec![])).expect("a good app").hash();
        for name in [
            "TILES.BIN",
            "main.lua",
            "UTILIT~1.LUA",
            ".LUA",
            "LUA",
            "_A.LUA",
            "A.LUA.LUA",
            "../A.LUA",
            "app.cfg",
            "",
        ] {
            let p = build(app(vec![file(name, b"x"), file(name, b"y")])).expect("a good app");
            assert_eq!(p.hash(), &want, "{name:?}");
            assert_eq!(p.into_sources().len(), 1, "{name:?}");
        }
    }

    #[test]
    fn what_is_missing_or_wrong_is_named() {
        assert_eq!(build(vec![]).err(), Some(Broken::NoCfg));
        assert_eq!(
            build(vec![file("MAIN.LUA", b"")]).err(),
            Some(Broken::NoCfg)
        );
        assert_eq!(
            build(vec![file("APP.CFG", CFG.as_bytes())]).err(),
            Some(Broken::NoMain)
        );
        for (cfg, want) in [
            ("", Broken::BadCfg),
            ("api=9", Broken::NeedsNewer),
            ("api=1\nid=OTHER\nname=a\nversion=1\n", Broken::IdMismatch),
        ] {
            assert_eq!(build(app_with_cfg(cfg, 0)).err(), Some(want));
        }
        let asks = format!("{CFG}permissions=contacts\n");
        assert_eq!(
            build(app_with_cfg(&asks, 0)).err(),
            Some(Broken::NeedsNewer)
        );
    }

    #[test]
    fn an_app_has_at_most_32_sources() {
        let more = |n: usize| -> Vec<FileBuf> {
            (0..n).map(|i| file(&format!("F{i}.LUA"), b"")).collect()
        };
        assert!(build(app(more(LUA_FILES_MAX - 1))).is_ok());
        assert_eq!(
            build(app(more(LUA_FILES_MAX))).err(),
            Some(Broken::TooManyFiles)
        );
    }

    #[test]
    fn code_and_description_have_a_limit_together() {
        let cfg = format!("{CFG}memory=1024\n");
        let most = CODE_MAX - cfg.len();
        assert!(build(app_with_cfg(&cfg, most)).is_ok());
        assert_eq!(
            build(app_with_cfg(&cfg, most + 1)).err(),
            Some(Broken::TooBigCode)
        );
        let newer = app_with_cfg("api=2", CODE_MAX + 1);
        assert_eq!(build(newer).err(), Some(Broken::NeedsNewer));
    }

    #[test]
    fn the_sources_leave_room_in_the_memory() {
        let most = 256 * 1024 - HEAP_MIN - 5 - "main.lua".len();
        assert!(build(app_with_cfg(CFG, most)).is_ok());
        assert_eq!(
            build(app_with_cfg(CFG, most + 1)).err(),
            Some(Broken::CodeOverMemory)
        );
        // Another source costs its name and 5 bytes, even when it is empty.
        let two = |main: usize| {
            let mut files = app_with_cfg(CFG, main);
            files.push(file("A.LUA", b""));
            build(files)
        };
        assert!(two(most - 10).is_ok());
        assert_eq!(two(most - 9).err(), Some(Broken::CodeOverMemory));
    }
}
