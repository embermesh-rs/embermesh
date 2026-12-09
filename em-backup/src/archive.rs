//! A backup as one ustar archive: `board.txt`, the layout's files and `.crc`, at the root.
//!
//! These are the bytes `cargo xtask backup` writes into a directory, so `tar -x` of an archive
//! gives a directory xtask can restore from.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::layout::{Layout, MAX_STOCK};
use crate::manifest::{
    BOARD_FILE, MANIFEST, MAX_TEXT, REQUIRED, check_board_text, make_manifest, parse_manifest,
};
use crate::tar;
use crate::{Error, ErrorKind, Result};

fn err(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::Archive, msg)
}

/// What `board.txt` of a backup says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupMeta {
    /// The board name.
    pub board: String,
    /// The chip name.
    pub chip: String,
    /// The `source` line; empty for a legacy backup without `board.txt`.
    pub source: String,
    /// The id of the node the backup was read from, if recorded.
    pub device: Option<String>,
    /// The names of the files in the backup (not `.crc`), `board.txt` included if present.
    pub files: Vec<String>,
}

/// An unpacked backup. The file contents borrow from the tar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unpacked<'a> {
    /// What `board.txt` says.
    pub meta: BackupMeta,
    /// Every file listed by `.crc`, with its contents, in the order of the manifest.
    pub files: Vec<(&'a str, &'a [u8])>,
}

/// The most a file of `layout` named `name` may have, or `None` if the layout has no such file.
fn cap(layout: &Layout, name: &str) -> Option<usize> {
    if name == BOARD_FILE {
        return Some(MAX_TEXT);
    }
    let f = layout.file(name)?;
    Some(f.size.unwrap_or(MAX_STOCK) as usize)
}

/// Checks `files` (everything but `.crc`) against `layout` and returns the `board.txt` entry.
fn check_files<'f, 'a>(
    layout: &Layout,
    files: &'f [(&'a str, &'a [u8])],
) -> Result<&'f (&'a str, &'a [u8])> {
    for (i, (name, data)) in files.iter().enumerate() {
        if *name == MANIFEST {
            return Err(err(format!("{MANIFEST} is made by the packer")));
        }
        let Some(max) = cap(layout, name) else {
            return Err(err(format!("{}: not a file of {}", name, layout.board)));
        };
        if files[..i].iter().any(|(n, _)| n == name) {
            return Err(err(format!("{name}: repeated")));
        }
        if data.len() > max {
            return Err(err(format!("{name}: too big")));
        }
    }
    let board = files
        .iter()
        .find(|(n, _)| *n == BOARD_FILE)
        .ok_or_else(|| err(format!("{BOARD_FILE} is missing")))?;
    let text = core::str::from_utf8(board.1)
        .map_err(|_| Error::new(ErrorKind::BoardTxt, format!("{BOARD_FILE}: not ASCII")))?;
    check_board_text(text, layout)?;
    Ok(board)
}

/// `board.txt` first, then the layout's order.
fn ordered<'a>(
    layout: &Layout,
    files: &[(&'a str, &'a [u8])],
    board: (&'a str, &'a [u8]),
) -> Vec<(&'a str, &'a [u8])> {
    let mut ordered: Vec<(&str, &[u8])> = Vec::with_capacity(files.len() + 1);
    ordered.push(board);
    for spec in layout.files {
        if let Some(f) = files.iter().find(|(n, _)| *n == spec.name) {
            ordered.push(*f);
        }
    }
    ordered
}

/// Builds the archive of a backup: `files` (`board.txt` and the layout's files) plus the `.crc`
/// that lists them.
///
/// # Errors
///
/// A name the layout does not have, a repeated name, `.crc` among the files (it is made here),
/// a missing `board.txt` or `lfs.bin`, a `board.txt` that is not for this board, or a file of
/// the wrong size.
pub fn pack_archive(layout: &Layout, files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let board = *check_files(layout, files)?;
    let mut ordered = ordered(layout, files, board);
    let crc = make_manifest(layout, &ordered)?;
    ordered.push((MANIFEST, crc.as_bytes()));
    tar::pack(&ordered)
}

/// Builds the archive of a backup like [`pack_archive`], but keeps the `.crc` bytes `manifest`
/// as they are (any line order) instead of making one. The manifest is checked, not compared
/// byte for byte: it must parse, list `lfs.bin`, list exactly `files`, and every line must
/// match its file's size and SHA-256.
///
/// # Errors
///
/// Those of [`pack_archive`], plus a manifest that is not ASCII, does not parse, lists a file
/// that is not in `files`, misses one that is, or does not match a file.
pub fn pack_archive_with_manifest(
    layout: &Layout,
    files: &[(&str, &[u8])],
    manifest: &[u8],
) -> Result<Vec<u8>> {
    let board = *check_files(layout, files)?;
    let text = core::str::from_utf8(manifest)
        .ok()
        .filter(|t| t.is_ascii())
        .ok_or_else(|| Error::new(ErrorKind::Manifest, format!("{MANIFEST}: not ASCII")))?;
    let listed = parse_manifest(text, layout)?;
    if !listed.iter().any(|e| e.name == REQUIRED) {
        return Err(Error::new(
            ErrorKind::Manifest,
            format!("{MANIFEST} has no {REQUIRED} entry"),
        ));
    }
    for e in &listed {
        let (_, data) = files.iter().find(|(n, _)| *n == e.name).ok_or_else(|| {
            Error::new(
                ErrorKind::Manifest,
                format!("{}: listed in {MANIFEST} but not in the archive", e.name),
            )
        })?;
        e.check(data)?;
    }
    if let Some((n, _)) = files
        .iter()
        .find(|(n, _)| !listed.iter().any(|e| e.name == *n))
    {
        return Err(Error::new(
            ErrorKind::Manifest,
            format!("{n}: not listed in {MANIFEST}"),
        ));
    }
    let mut ordered = ordered(layout, files, board);
    ordered.push((MANIFEST, manifest));
    tar::pack(&ordered)
}

/// Reads a backup archive for `layout`'s board and checks it: only known names, every size the
/// layout's, `.crc` listing exactly the files present with their SHA-256, `lfs.bin` listed, and
/// `board.txt` (listed, for this board and chip). An archive with no `board.txt` is a legacy
/// backup, accepted for `xiao-nrf54l15` only.
///
/// # Errors
///
/// Anything [`tar::unpack`] refuses, plus the checks above.
pub fn unpack_archive<'a>(layout: &Layout, tar_bytes: &'a [u8]) -> Result<Unpacked<'a>> {
    let entries = tar::unpack(tar_bytes)?;
    let mut crc = None;
    let mut files: Vec<(&'a str, &'a [u8])> = Vec::new();
    for e in &entries {
        if e.name == MANIFEST {
            crc = Some(e.data);
            continue;
        }
        let Some(max) = cap(layout, e.name) else {
            return Err(err(format!("{}: not a file of {}", e.name, layout.board)));
        };
        if e.data.len() > max {
            return Err(err(format!("{}: too big", e.name)));
        }
        files.push((e.name, e.data));
    }
    let crc = crc.ok_or_else(|| err(format!("{MANIFEST} is missing")))?;
    let text = core::str::from_utf8(crc)
        .ok()
        .filter(|t| t.is_ascii())
        .ok_or_else(|| Error::new(ErrorKind::Manifest, format!("{MANIFEST}: not ASCII")))?;
    let listed = parse_manifest(text, layout)?;
    if !listed.iter().any(|e| e.name == REQUIRED) {
        return Err(Error::new(
            ErrorKind::Manifest,
            format!("{MANIFEST} has no {REQUIRED} entry"),
        ));
    }
    let mut out: Vec<(&'a str, &'a [u8])> = Vec::with_capacity(listed.len());
    for e in &listed {
        let (name, data) = files.iter().find(|(n, _)| *n == e.name).ok_or_else(|| {
            err(format!(
                "{}: listed in {MANIFEST} but not in the archive",
                e.name
            ))
        })?;
        e.check(data)?;
        out.push((name, data));
    }
    if let Some((n, _)) = files
        .iter()
        .find(|(n, _)| !listed.iter().any(|e| e.name == *n))
    {
        return Err(err(format!("{n}: not listed in {MANIFEST}")));
    }
    let meta = match out.iter().find(|(n, _)| *n == BOARD_FILE) {
        Some((_, data)) => {
            let text = core::str::from_utf8(data)
                .map_err(|_| Error::new(ErrorKind::BoardTxt, format!("{BOARD_FILE}: not ASCII")))?;
            let info = check_board_text(text, layout)?;
            BackupMeta {
                board: layout.board.to_string(),
                chip: layout.chip.to_string(),
                source: info.source,
                device: info.device,
                files: out.iter().map(|(n, _)| (*n).to_string()).collect(),
            }
        }
        None if layout.board == "xiao-nrf54l15" => BackupMeta {
            board: layout.board.to_string(),
            chip: layout.chip.to_string(),
            source: String::new(),
            device: None,
            files: out.iter().map(|(n, _)| (*n).to_string()).collect(),
        },
        None => {
            return Err(err(format!(
                "backup has no {BOARD_FILE}; only legacy xiao-nrf54l15 backups may lack it, \
                 this is {}",
                layout.board
            )));
        }
    };
    Ok(Unpacked { meta, files: out })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::layout;
    use crate::manifest::board_text;
    use alloc::vec;

    fn s3() -> &'static Layout {
        layout("xiao-esp32s3").unwrap()
    }

    fn files() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let l = s3();
        let t = board_text(l, "web flasher 1; test", Some("AABBCCDDEEFF")).into_bytes();
        (t, vec![1u8; 0x6_0000], vec![2u8; 0x4000])
    }

    fn pack_ok() -> Vec<u8> {
        let (t, lfs, bond) = files();
        pack_archive(
            s3(),
            &[("lfs.bin", &lfs), ("board.txt", &t), ("bond.bin", &bond)],
        )
        .unwrap()
    }

    #[test]
    fn round_trip() {
        let tar = pack_ok();
        let u = unpack_archive(s3(), &tar).unwrap();
        assert_eq!(u.meta.board, "xiao-esp32s3");
        assert_eq!(u.meta.chip, "ESP32-S3");
        assert_eq!(u.meta.source, "web flasher 1; test");
        assert_eq!(u.meta.device.as_deref(), Some("AABBCCDDEEFF"));
        assert_eq!(u.meta.files, ["board.txt", "lfs.bin", "bond.bin"]);
        assert_eq!(u.files[1].1.len(), 0x6_0000);
        // The tar's own order: board.txt, layout order, .crc last.
        let names: Vec<_> = tar::unpack(&tar).unwrap().iter().map(|e| e.name).collect();
        assert_eq!(names, ["board.txt", "lfs.bin", "bond.bin", ".crc"]);
    }

    #[test]
    fn pack_with_manifest_keeps_any_line_order() {
        let (t, lfs, bond) = files();
        let f: [(&str, &[u8]); 3] = [("lfs.bin", &lfs), ("board.txt", &t), ("bond.bin", &bond)];
        let own = make_manifest(
            s3(),
            &[("board.txt", &t), ("lfs.bin", &lfs), ("bond.bin", &bond)],
        )
        .unwrap();
        // Lines in an order the packer would not make.
        let crc = make_manifest(
            s3(),
            &[("bond.bin", &bond), ("lfs.bin", &lfs), ("board.txt", &t)],
        )
        .unwrap();
        assert_ne!(crc, own);
        let tar = pack_archive_with_manifest(s3(), &f, crc.as_bytes()).unwrap();
        let e = tar::unpack(&tar).unwrap();
        assert_eq!(e.last().unwrap().data, crc.as_bytes());
        assert_eq!(unpack_archive(s3(), &tar).unwrap().files.len(), 3);
        // Refused: a changed file, a missing line, an extra line, no lfs.bin line, junk.
        let r = |f: &[(&str, &[u8])], c: &str| {
            pack_archive_with_manifest(s3(), f, c.as_bytes())
                .unwrap_err()
                .to_string()
        };
        let bad: Vec<u8> = lfs.iter().map(|b| b ^ 1).collect();
        let changed: [(&str, &[u8]); 3] =
            [("lfs.bin", &bad), ("board.txt", &t), ("bond.bin", &bond)];
        assert!(r(&changed, &crc).contains("SHA-256"));
        let drop = |name: &str| -> String {
            crc.lines()
                .filter(|l| !l.ends_with(name))
                .map(|l| format!("{l}\n"))
                .collect()
        };
        assert!(r(&f, &drop("bond.bin")).contains("not listed"));
        assert!(r(&f[..2], &own).contains("not in the archive"));
        assert!(r(&f, &drop("lfs.bin")).contains("lfs.bin"));
        assert!(r(&f, "garbage").contains("line 1"));
    }

    #[test]
    fn pack_refuses_bad_input() {
        let (t, lfs, bond) = files();
        let p = |f: &[(&str, &[u8])]| pack_archive(s3(), f).unwrap_err().to_string();
        assert!(p(&[("lfs.bin", &lfs)]).contains("board.txt is missing"));
        assert!(p(&[("board.txt", &t), ("bond.bin", &bond)]).contains("lfs.bin"));
        assert!(p(&[("board.txt", &t), ("lfs.bin", &lfs[1..])]).contains("must be"));
        assert!(
            p(&[("board.txt", &t), ("lfs.bin", &lfs), ("app.bin", b"")]).contains("not a file")
        );
        assert!(p(&[("board.txt", &t), ("lfs.bin", &lfs), ("lfs.bin", &lfs)]).contains("repeated"));
        assert!(p(&[("board.txt", &t), ("lfs.bin", &lfs), (".crc", b"")]).contains("made by"));
        assert!(p(&[("board.txt", &t), ("../lfs.bin", &lfs)]).contains("not a file"));
        let other = board_text(layout("rak3112").unwrap(), "x", None).into_bytes();
        assert!(p(&[("board.txt", &other), ("lfs.bin", &lfs)]).contains("refusing"));
        assert!(p(&[("board.txt", b"\xff\xfe"), ("lfs.bin", &lfs)]).contains("ASCII"));
    }

    #[test]
    fn unpack_is_per_board() {
        let tar = pack_ok();
        let e = unpack_archive(layout("rak3112").unwrap(), &tar).unwrap_err();
        assert!(
            e.to_string().contains("refusing") || e.to_string().contains("must be"),
            "{e}"
        );
    }

    fn rebuild(f: impl Fn(&mut Vec<(String, Vec<u8>)>)) -> Vec<u8> {
        let tar = pack_ok();
        let mut v: Vec<(String, Vec<u8>)> = tar::unpack(&tar)
            .unwrap()
            .iter()
            .map(|e| (e.name.to_string(), e.data.to_vec()))
            .collect();
        f(&mut v);
        let r: Vec<(&str, &[u8])> = v.iter().map(|(n, d)| (n.as_str(), d.as_slice())).collect();
        tar::pack(&r).unwrap()
    }

    #[test]
    fn unpack_refuses_tampering() {
        let u = |t: &[u8]| unpack_archive(s3(), t).unwrap_err().to_string();
        // A flipped byte.
        assert!(u(&rebuild(|v| v[1].1[5] ^= 1)).contains("SHA-256"));
        // A wrong size.
        assert!(
            u(&rebuild(|v| {
                v[1].1.pop();
            }))
            .contains("size")
        );
        assert!(u(&rebuild(|v| v.retain(|e| e.0 != ".crc"))).contains(".crc is missing"));
        assert!(u(&rebuild(|v| v.retain(|e| e.0 != "bond.bin"))).contains("not in the archive"));
        assert!(u(&rebuild(|v| v.push(("app.bin".into(), vec![])))).contains("not a file"));
        assert!(
            u(&rebuild(|v| v.push(("full.bin".into(), vec![0; 0x80_0000])))).contains("not listed")
        );
        assert!(u(&rebuild(|v| v.retain(|e| e.0 != "board.txt"))).contains("not in the archive"));
        assert!(u(&rebuild(|v| v.retain(|e| e.0 != "lfs.bin"))).contains("lfs.bin"));
        // board.txt present but not listed: not trusted.
        let crc_only = rebuild(|v| {
            let c = v.iter().position(|e| e.0 == ".crc").unwrap();
            let text = String::from_utf8(v[c].1.clone()).unwrap();
            v[c].1 = text
                .lines()
                .skip(1)
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes();
        });
        assert!(u(&crc_only).contains("not listed"));
        // No board.txt anywhere, on a board that is not the legacy one.
        let no_board = rebuild(|v| {
            v.retain(|e| e.0 != "board.txt");
            let c = v.iter().position(|e| e.0 == ".crc").unwrap();
            let text = String::from_utf8(v[c].1.clone()).unwrap();
            let kept: Vec<&str> = text.lines().filter(|l| !l.ends_with("board.txt")).collect();
            v[c].1 = (kept.join("\n") + "\n").into_bytes();
        });
        assert!(u(&no_board).contains("no board.txt"));
        // An oversized member.
        assert!(u(&rebuild(|v| v[1].1 = vec![0; 0x6_0001])).contains("too big"));
        // Not a tar at all, and truncations.
        assert!(unpack_archive(s3(), b"hello").is_err());
        let tar = pack_ok();
        for n in [1, 512, 1000, tar.len() / 2, tar.len() - 1500] {
            assert!(unpack_archive(s3(), &tar[..n]).is_err(), "{n}");
        }
    }

    #[test]
    fn dotdot_and_slash_names_never_reach_the_checks() {
        let tar = pack_ok();
        let mut t = tar.clone();
        t[..100].fill(0);
        t[..10].copy_from_slice(b"../lfs.bin");
        // Fix the checksum.
        t[148..156].fill(b' ');
        let sum: u32 = t[..512].iter().map(|b| u32::from(*b)).sum();
        let s = format!("{sum:06o}\0 ");
        t[148..156].copy_from_slice(s.as_bytes());
        assert_eq!(unpack_archive(s3(), &t).unwrap_err().kind(), ErrorKind::Tar);
    }

    #[test]
    fn legacy_xiao54_backup_without_board_txt_is_accepted_only_there() {
        let l = layout("xiao-nrf54l15").unwrap();
        let lfs = vec![3u8; 0x17000];
        let crc = make_manifest(l, &[("lfs.bin", &lfs)]).unwrap();
        let tar = tar::pack(&[("lfs.bin", &lfs), (".crc", crc.as_bytes())]).unwrap();
        let u = unpack_archive(l, &tar).unwrap();
        assert_eq!(u.meta.source, "");
        assert!(unpack_archive(layout("ablabs-xiao-nrf54l15-lr2021").unwrap(), &tar).is_err());
    }
}
