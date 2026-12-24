//! End-to-end tests of backup, flash, restore and recover against a stub `probe-rs` that logs
//! its arguments and answers `list`, `read` and `download` without touching any board.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::args::RecoverImage;
use super::layout::{Layout, layout};
use super::manifest::{BOARD_FILE, MANIFEST, board_text, make_manifest, verify_manifest};
use super::nrf54::{backup, flash, recover, restore};
use super::probe::Probe;
use super::safety::{GitState, git_state, write_private};
use crate::Result;
use crate::table::Board;

const LFS_SIZE: u32 = 0x17000;
const BOND_SIZE: u32 = 0x4000;
const FULL_SIZE: u32 = 0x165000;

fn xl() -> &'static Layout {
    layout(Board::Xiao54)
}

const SELECTOR: &str = "2886:0066:0123ABCD";

/// The word the stub reads at index `i`, whatever the address.
fn pattern(words: u32) -> Vec<u8> {
    (0..u64::from(words))
        .flat_map(|i| {
            u32::try_from((i * 7919) % 2_147_483_647)
                .unwrap()
                .to_le_bytes()
        })
        .collect()
}

/// A temporary directory, a stub, and its log.
struct Rig {
    dir: PathBuf,
    probe: Probe,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!("xtask-e2e-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("stub.sh");
        let log = dir.join("calls.log");
        let script = format!(
            r#"#!/bin/bash
log='{}'
echo "$*" >> "$log"
# Injected failures: `$log.fail.<sub>` fails that subcommand; `$log.fail.attach` fails a read
# after a reset (the attach check).
[ -f "$log.fail.$1" ] && exit 1
if [ "$1" = read ] && [ -f "$log.fail.attach" ] && grep -q '^reset' "$log"; then exit 1; fi
case "$1" in
list)
    if [ -f "$log.list" ]; then cat "$log.list"; else
        echo "The following debug probes were found:"
        echo "[0]: Test CMSIS-DAP -- 2886:0066-1:0123ABCD (CMSIS-DAP)"
    fi ;;
read)
    [ "$2" = --help ] && exit 0
    awk -v n="${{@: -1}}" 'BEGIN {{ for (i = 0; i < n; i++) printf "%08X\n", (i * 7919) % 2147483647 }}' ;;
download) cp "${{@: -1}}" "$log.dl.$(basename "${{@: -1}}")" ;;
esac
"#,
            log.display()
        );
        fs::write(&stub, script).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
        // A test thread that forks while the script is still open for writing holds it until
        // its own exec, and exec of the script then fails with ETXTBSY. Run it until it starts.
        let mut tries = 0;
        while let Err(e) = std::process::Command::new(&stub).arg("warm-up").status() {
            tries += 1;
            assert!(e.raw_os_error() == Some(26) && tries < 500, "{e}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = fs::remove_file(&log);
        let probe = Probe::new(stub.as_os_str(), SELECTOR, "nRF54L15").unwrap();
        Rig { dir, probe }
    }

    /// Every stub call, as argument lists.
    fn calls(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.split_whitespace().map(str::to_owned).collect())
            .collect()
    }

    /// The subcommand of every call, `read --help` as `read-help`.
    fn kinds(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|c| match c.as_slice() {
                [r, h, ..] if r == "read" && h == "--help" => "read-help".to_owned(),
                [k, ..] => k.clone(),
                [] => String::new(),
            })
            .collect()
    }

    /// The file the stub saw in the last argument of a download, by name.
    fn downloaded(&self, name: &str) -> Vec<u8> {
        fs::read(self.dir.join(format!("calls.log.dl.{name}"))).unwrap()
    }

    /// A manifest-verified backup directory; `lfs.bin` equals what the stub reads back.
    fn backup_dir(&self, lfs_ok: bool, hex: bool) -> PathBuf {
        let d = self.dir.join("bk");
        fs::create_dir_all(&d).unwrap();
        let lfs = if lfs_ok {
            pattern(LFS_SIZE / 4)
        } else {
            vec![9; LFS_SIZE as usize]
        };
        write_private(&d.join("lfs.bin"), &lfs).unwrap();
        write_private(&d.join("bond.bin"), &vec![3; BOND_SIZE as usize]).unwrap();
        let full: Vec<u8> = (0..FULL_SIZE).map(|i| (i % 251) as u8).collect();
        write_private(&d.join("full.bin"), &full).unwrap();
        let mut names = vec!["lfs.bin", "bond.bin", "full.bin"];
        if hex {
            // One data record at 0x1000, then the end record.
            write_private(&d.join("stock.hex"), b":0400000001020304F2\n:00000001FF\n").unwrap();
            names.push("stock.hex");
        }
        make_manifest(&d, xl(), &names).unwrap();
        verify_manifest(&d, xl()).unwrap();
        d
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn err<T>(r: Result<T>) -> String {
    r.err().expect("expected an error").to_string()
}

#[test]
fn backup_only_reads_and_writes_a_verified_manifest() {
    let rig = Rig::new("backup");
    let out = rig.dir.join("out");
    backup(xl(), &rig.probe, &out, true).unwrap();
    let kinds = rig.kinds();
    assert_eq!(kinds[0], "list");
    assert_eq!(kinds[1], "read-help");
    assert!(kinds[2..].iter().all(|k| k == "read"), "{kinds:?}");
    assert_eq!(kinds.len(), 2 + 6, "three regions, each read twice");
    verify_manifest(&out, xl()).unwrap();
    assert_eq!(
        fs::read(out.join("lfs.bin")).unwrap(),
        pattern(LFS_SIZE / 4)
    );
    assert_eq!(
        fs::read(out.join("full.bin")).unwrap().len(),
        FULL_SIZE as usize
    );
    let leftovers: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 5, "{leftovers:?}");
    assert_eq!(
        fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn backup_refuses_before_reading_unless_exactly_one_probe() {
    let rig = Rig::new("noprobe");
    fs::write(
        rig.dir.join("calls.log.list"),
        "No debug probes were found.\n",
    )
    .unwrap();
    let out = rig.dir.join("out");
    assert!(err(backup(xl(), &rig.probe, &out, true)).contains("expected exactly one probe"));
    assert_eq!(rig.kinds(), ["list"]);
    assert!(!out.exists());
    // Two matching probes are refused as well.
    let two = "[0]: a -- 2886:0066-1:0123ABCD\n[1]: b -- 2886:0066-2:0123ABCD\n";
    fs::write(rig.dir.join("calls.log.list"), two).unwrap();
    assert!(err(backup(xl(), &rig.probe, &out, true)).contains("found 2"));
}

#[test]
fn backup_refuses_a_used_directory() {
    let rig = Rig::new("used");
    let out = rig.dir.join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("x"), b"x").unwrap();
    assert!(err(backup(xl(), &rig.probe, &out, true)).contains("is not empty"));
    assert!(err(backup(xl(), &rig.probe, &out.join("x"), true)).contains("not a directory"));
    assert_eq!(rig.kinds(), ["list", "list"], "no read happened");
}

/// `dir` as a path relative to the working directory.
fn relative(dir: &Path) -> PathBuf {
    let up = std::env::current_dir().unwrap().components().count() - 1;
    let mut p = PathBuf::new();
    for _ in 0..up {
        p.push("..");
    }
    p.join(dir.strip_prefix("/").unwrap())
}

#[test]
fn backup_git_check_works_with_a_relative_directory() {
    let rig = Rig::new("relgit");
    // Outside any work tree, reached by a relative path.
    let outside = relative(&rig.dir.join("out"));
    backup(xl(), &rig.probe, &outside, false).unwrap();

    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    if !matches!(git_state(here), Ok(GitState::Tracked | GitState::Ignored)) {
        return; // not a git checkout: nothing more to test
    }
    let id = std::process::id();
    // Inside this work tree and not ignored: refused, and no key-bearing file is left behind.
    let tracked = PathBuf::from(format!("xtask-e2e-untracked-{id}"));
    let e = err(backup(xl(), &rig.probe, &tracked, false));
    assert!(e.contains("inside a git work tree and not ignored"), "{e}");
    let files = fs::read_dir(&tracked).unwrap().count();
    let _ = fs::remove_dir_all(&tracked);
    assert_eq!(files, 0);
    // Inside it but ignored (`target/` at the repository root): allowed.
    let ignored = PathBuf::from(format!("../target/xtask-e2e-ignored-{id}"));
    backup(xl(), &rig.probe, &ignored, false).unwrap();
    let _ = fs::remove_dir_all(&ignored);
}

#[test]
fn restore_writes_full_bin_at_zero_and_never_erases() {
    let rig = Rig::new("restore");
    let bk = rig.backup_dir(true, false);
    restore(xl(), &rig.probe, &bk, 0).unwrap();
    assert_eq!(
        rig.kinds(),
        [
            "list", "download", "write", "write", "write", "write", "reset", "read"
        ]
    );
    let calls = rig.calls();
    let dl = calls[1].join(" ");
    assert!(
        dl.contains("--binary-format bin --base-address 0x0 --verify "),
        "{dl}"
    );
    assert!(dl.ends_with("full.bin"), "{dl}");
    assert!(calls.iter().all(|c| c[0] != "erase"));
    assert_eq!(
        rig.downloaded("full.bin"),
        fs::read(bk.join("full.bin")).unwrap()
    );
    assert!(
        !rig.dir.join("calls.log.dl.lfs.bin").exists(),
        "only full.bin is written"
    );
    assert_eq!(calls[2][6..], ["b32", "0x5010E504", "0"]);
    assert_eq!(calls[3][6..], ["b32", "0x20039FEC", "0"]);
    assert_eq!(calls[4][6..], ["b32", "0x20039BEC", "0"]);
    assert_eq!(calls[5][6..], ["b32", "0x200393EC", "0"]);
    assert_eq!(
        calls[7][calls[7].len() - 2..],
        ["0x0", "1"],
        "attach check reads one word"
    );
}

#[test]
fn no_probe_command_runs_before_the_manifest_gate_passes() {
    let rig = Rig::new("gate");
    let bk = rig.backup_dir(true, true);
    // Without full.bin or stock.hex listed, those options are refused.
    make_manifest(&bk, xl(), &["lfs.bin", "bond.bin"]).unwrap();
    assert!(err(restore(xl(), &rig.probe, &bk, 0)).contains("full.bin is not in the manifest"));
    assert!(
        err(recover(
            xl(),
            &rig.probe,
            Path::new("/nonexistent"),
            &bk,
            RecoverImage::Full
        ))
        .contains("--restore-full: full.bin is not in the manifest")
    );
    assert!(
        err(recover(
            xl(),
            &rig.probe,
            Path::new("/nonexistent"),
            &bk,
            RecoverImage::StockHex
        ))
        .contains("--stock-hex: stock.hex is not in the manifest")
    );
    // A changed byte, a missing manifest, a symlink: refused.
    make_manifest(&bk, xl(), &["lfs.bin", "bond.bin", "full.bin"]).unwrap();
    let mut full = fs::read(bk.join("full.bin")).unwrap();
    full[1000] ^= 0xFF;
    fs::remove_file(bk.join("full.bin")).unwrap();
    write_private(&bk.join("full.bin"), &full).unwrap();
    assert!(err(restore(xl(), &rig.probe, &bk, 0)).contains("backup does not verify"));
    assert!(
        err(recover(
            xl(),
            &rig.probe,
            Path::new("/nonexistent"),
            &bk,
            RecoverImage::None
        ))
        .contains("backup does not verify")
    );
    fs::remove_file(bk.join(".crc")).unwrap();
    assert!(err(restore(xl(), &rig.probe, &bk, 0)).contains("backup does not verify"));
    assert!(err(restore(xl(), &rig.probe, &rig.dir.join("none"), 0)).contains("not a directory"));
    assert!(
        rig.calls().is_empty(),
        "the stub was never run: {:?}",
        rig.calls()
    );
}

#[test]
fn recover_erases_first_and_writes_lfs_last() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let rig = Rig::new("recover");
    let bk = rig.backup_dir(true, true);
    recover(xl(), &rig.probe, root, &bk, RecoverImage::Full).unwrap();
    assert_eq!(
        rig.kinds(),
        ["list", "erase", "download", "download", "read", "reset"]
    );
    let c = rig.calls();
    assert!(c[1].contains(&"--allow-erase-all".to_owned()));
    assert!(c[2].join(" ").contains("--base-address 0x0 "));
    assert!(c[3].join(" ").contains("--base-address 0x14E000 "));
    assert_eq!(c[4][c[4].len() - 2..], ["0x14E000", "23552"]);
    assert_eq!(
        rig.downloaded("lfs.bin"),
        fs::read(bk.join("lfs.bin")).unwrap()
    );

    let hex = Rig::new("recover-hex");
    let bk = hex.backup_dir(true, true);
    recover(xl(), &hex.probe, root, &bk, RecoverImage::StockHex).unwrap();
    assert!(
        hex.calls()[2]
            .join(" ")
            .contains("--binary-format hex --verify")
    );

    let none = Rig::new("recover-none");
    let bk = none.backup_dir(true, false);
    recover(xl(), &none.probe, root, &bk, RecoverImage::None).unwrap();
    assert_eq!(none.kinds(), ["list", "erase", "download", "read", "reset"]);
}

#[test]
fn recover_stops_before_reset_when_lfs_reads_back_wrong() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let rig = Rig::new("recover-bad");
    let bk = rig.backup_dir(false, false);
    let e = err(recover(xl(), &rig.probe, root, &bk, RecoverImage::None));
    assert!(e.contains("/lfs readback differs from the backup"), "{e}");
    assert!(!rig.kinds().contains(&"reset".to_owned()));
}

/// Writes `board.txt` with `text` into `bk` and lists it in a new manifest.
fn with_board_file(bk: &Path, text: &str) {
    let _ = fs::remove_file(bk.join(BOARD_FILE));
    write_private(&bk.join(BOARD_FILE), text.as_bytes()).unwrap();
    let _ = fs::remove_file(bk.join(MANIFEST));
    make_manifest(bk, xl(), &["lfs.bin", "bond.bin", "full.bin", BOARD_FILE]).unwrap();
}

#[test]
fn backup_writes_board_txt_and_lists_it() {
    let rig = Rig::new("board-written");
    let out = rig.dir.join("out");
    backup(xl(), &rig.probe, &out, true).unwrap();
    assert_eq!(
        fs::read_to_string(out.join(BOARD_FILE)).unwrap(),
        "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=xtask backup\n"
    );
    let crc = fs::read_to_string(out.join(MANIFEST)).unwrap();
    assert!(crc.lines().any(|l| l.ends_with(" board.txt")), "{crc}");
    // The backup it wrote restores.
    restore(xl(), &rig.probe, &out, 0).unwrap();
}

#[test]
fn restore_and_recover_refuse_a_backup_for_another_board() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let rig = Rig::new("board-mismatch");
    let bk = rig.backup_dir(true, false);
    for text in [
        "format=1\nboard=heltec-t1\nchip=nRF54L15\nsource=x\n",
        "format=1\nboard=xiao-nrf54l15\nchip=nRF52840\nsource=x\n",
    ] {
        with_board_file(&bk, text);
        assert!(err(restore(xl(), &rig.probe, &bk, 0)).contains("refusing"));
        assert!(err(recover(xl(), &rig.probe, root, &bk, RecoverImage::None)).contains("refusing"));
    }
    // Malformed, repeated, unknown, and unsupported-format files are refused as well.
    for text in [
        "format=2\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=x\n",
        "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\n",
        "format=1\nformat=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=x\n",
        "format=1\nboard=xiao-nrf54l15\nchip=nRF54L15\nsource=x\nextra=1\n",
        "garbage\n",
    ] {
        with_board_file(&bk, text);
        assert!(restore(xl(), &rig.probe, &bk, 0).is_err(), "{text}");
    }
    assert!(rig.calls().is_empty(), "the stub was never run");
    // A board.txt the manifest does not list is not trusted.
    let legacy = rig.dir.join("unlisted");
    fs::create_dir_all(&legacy).unwrap();
    write_private(&legacy.join("lfs.bin"), &pattern(LFS_SIZE / 4)).unwrap();
    make_manifest(&legacy, xl(), &["lfs.bin"]).unwrap();
    write_private(&legacy.join(BOARD_FILE), board_text(xl()).as_bytes()).unwrap();
    assert!(
        err(recover(xl(), &rig.probe, root, &legacy, RecoverImage::None))
            .contains("not in the manifest")
    );
}

#[test]
fn a_backup_without_board_txt_is_a_legacy_xiao54_backup() {
    let rig = Rig::new("board-legacy");
    let bk = rig.backup_dir(true, false);
    assert!(!bk.join(BOARD_FILE).exists());
    restore(xl(), &rig.probe, &bk, 0).unwrap();
    // A matching board.txt is accepted too.
    with_board_file(&bk, &board_text(xl()));
    restore(xl(), &rig.probe, &bk, 0).unwrap();
}

#[test]
fn the_lr2021_carrier_needs_board_txt_naming_it() {
    let lr = layout(Board::Xiao54Lr2021);
    let rig = Rig::new("board-lr2021");
    let bk = rig.backup_dir(true, false);
    // No board.txt: only xiao54 has legacy backups.
    let e = err(restore(lr, &rig.probe, &bk, 0));
    assert!(
        e.contains("only legacy xiao-nrf54l15 backups may lack it"),
        "{e}"
    );
    // The XIAO's board.txt is for another board.
    with_board_file(&bk, &board_text(xl()));
    let e = err(restore(lr, &rig.probe, &bk, 0));
    assert!(e.contains("not ablabs-xiao-nrf54l15-lr2021"), "{e}");
    // Its own is accepted, and the XIAO then refuses it.
    with_board_file(&bk, &board_text(lr));
    restore(lr, &rig.probe, &bk, 0).unwrap();
    let e = err(restore(xl(), &rig.probe, &bk, 0));
    assert!(e.contains("not xiao-nrf54l15"), "{e}");
    // The carrier's windows are the XIAO's: restore writes full.bin at 0.
    let log = fs::read_to_string(rig.dir.join("calls.log")).unwrap();
    assert!(
        log.contains("--binary-format bin --base-address 0"),
        "{log}"
    );
}

/// A 32-bit ARM ELF with one load segment of four bytes at `at`.
fn elf(at: u32) -> Vec<u8> {
    let mut e = Vec::new();
    e.extend_from_slice(b"\x7fELF\x01\x01\x01\0\0\0\0\0\0\0\0\0");
    for v in [2u16, 40] {
        e.extend_from_slice(&v.to_le_bytes());
    }
    for v in [1u32, at | 1, 52, 0, 0] {
        e.extend_from_slice(&v.to_le_bytes());
    }
    for v in [52u16, 32, 1, 40, 0, 0] {
        e.extend_from_slice(&v.to_le_bytes());
    }
    // p_type LOAD, offset 84, vaddr, paddr, filesz 4, memsz 4, flags RX, align 4
    for v in [1u32, 84, at, at, 4, 4, 5, 4] {
        e.extend_from_slice(&v.to_le_bytes());
    }
    e.extend_from_slice(&[1, 2, 3, 4]);
    e
}

#[test]
fn flash_guards_downloads_clears_the_marker_and_checks_attach() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let rig = Rig::new("flash");
    let img = rig.dir.join("app.elf");
    fs::write(&img, elf(0x1000)).unwrap();
    flash(&rig.probe, root, &img, 0).unwrap();
    assert_eq!(
        rig.kinds(),
        [
            "list", "download", "write", "write", "write", "write", "reset", "read"
        ]
    );
    let c = rig.calls();
    assert!(!c[1].iter().any(|a| a == "--binary-format"));
    assert!(c[1].contains(&"--verify".to_owned()));
    assert_eq!(rig.downloaded("image.elf"), fs::read(&img).unwrap());
    assert!(c.iter().all(|c| c[0] != "erase"));
    assert_eq!(c[2][6..], ["b32", "0x5010E504", "0"]);
    assert_eq!(c[3][6..], ["b32", "0x20039FEC", "0"]);
    assert_eq!(c[4][6..], ["b32", "0x20039BEC", "0"]);
    assert_eq!(c[5][6..], ["b32", "0x200393EC", "0"]);
}

#[test]
fn flash_refuses_an_elf_outside_the_app_window_before_any_probe_command() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let rig = Rig::new("flash-bad");
    for at in [0x14A000, 0x00FF_D000] {
        let img = rig.dir.join("bad.elf");
        fs::write(&img, elf(at)).unwrap();
        let e = err(flash(&rig.probe, root, &img, 0));
        assert!(e.contains("elf-guard refused"), "{e}");
    }
    let missing = rig.dir.join("none.elf");
    assert!(err(flash(&rig.probe, root, missing.as_path(), 0)).contains("no such file"));
    assert!(rig.calls().is_empty());
}

// ---------------------------------------------------------------------------------------------
// flash --foreign

/// A verified backup whose bond store and `/lfs` are what the stub reads (`node_bond`: else the
/// bond store differs from the node's).
fn foreign_backup(rig: &Rig, node_bond: bool, node_lfs: bool) -> PathBuf {
    let d = rig.dir.join("fbk");
    fs::create_dir_all(&d).unwrap();
    let pick = |ok: bool, size: u32| {
        if ok {
            pattern(size / 4)
        } else {
            vec![9; size as usize]
        }
    };
    write_private(&d.join("lfs.bin"), &pick(node_lfs, LFS_SIZE)).unwrap();
    write_private(&d.join("bond.bin"), &pick(node_bond, BOND_SIZE)).unwrap();
    let full: Vec<u8> = (0..FULL_SIZE).map(|i| (i % 251) as u8).collect();
    write_private(&d.join("full.bin"), &full).unwrap();
    make_manifest(&d, xl(), &["lfs.bin", "bond.bin", "full.bin"]).unwrap();
    d
}

/// A raw Cortex-M image from 0: stack pointer at the top of RAM, reset vector in the app area.
fn raw_image() -> Vec<u8> {
    let mut v = vec![0u8; 0x400];
    v[..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
    v[4..8].copy_from_slice(&0x0000_0101u32.to_le_bytes());
    v
}

fn run_foreign(
    rig: &Rig,
    bk: &Path,
    bytes: &[u8],
    format: em_flashrules::Format,
) -> (Result<()>, usize) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let image = super::ForeignImage { bytes, format };
    let mut announced = 0;
    let r = super::nrf54::flash_foreign(xl(), &rig.probe, root, &image, bk, 0, &mut || {
        // Nothing has been downloaded or written when the warning is printed.
        assert!(
            rig.kinds().iter().all(|k| k == "list" || k == "read"),
            "{:?}",
            rig.kinds()
        );
        announced += 1;
        Ok(())
    });
    (r, announced)
}

#[test]
fn foreign_nrf54_image_is_downloaded_after_the_data_checks() {
    let rig = Rig::new("foreign-ok");
    let bk = foreign_backup(&rig, true, true);
    let img = raw_image();
    let (r, announced) = run_foreign(&rig, &bk, &img, em_flashrules::Format::RawBin);
    r.unwrap();
    assert_eq!(announced, 1);
    assert_eq!(
        rig.kinds(),
        [
            "list", "read", "read", "download", "write", "write", "write", "write", "reset", "read"
        ]
    );
    let calls = rig.calls();
    let dl = calls[3].join(" ");
    assert!(
        dl.contains("--binary-format bin --base-address 0x0 --verify "),
        "{dl}"
    );
    assert_eq!(rig.downloaded("foreign.bin"), img);
    assert!(calls.iter().all(|c| c[0] != "erase"));

    // HEX goes through elf-guard and downloads as HEX.
    let hex = Rig::new("foreign-hex");
    let bk = foreign_backup(&hex, true, true);
    let text = b":0400000001020304F2\n:00000001FF\n";
    let (r, _) = run_foreign(&hex, &bk, text, em_flashrules::Format::IntelHex);
    r.unwrap();
    assert!(
        hex.calls()[3]
            .join(" ")
            .contains("--binary-format hex --verify")
    );
    assert_eq!(hex.downloaded("foreign.hex"), text);
}

#[test]
fn foreign_nrf54_refuses_when_bond_or_lfs_differ_from_the_backup() {
    for (tag, bond, lfs, want) in [
        ("foreign-bond", false, true, "bond.bin"),
        ("foreign-lfs", true, false, "lfs.bin"),
    ] {
        let rig = Rig::new(tag);
        let bk = foreign_backup(&rig, bond, lfs);
        let (r, announced) = run_foreign(&rig, &bk, &raw_image(), em_flashrules::Format::RawBin);
        let e = err(r);
        assert!(
            e.contains(want)
                && e.contains("differs from the backup")
                && e.contains("Nothing was written"),
            "{e}"
        );
        assert_eq!(announced, 0);
        assert!(
            rig.kinds().iter().all(|k| k == "list" || k == "read"),
            "{:?}",
            rig.kinds()
        );
    }
}

#[test]
fn foreign_nrf54_checks_the_backup_and_image_before_the_probe() {
    let rig = Rig::new("foreign-gate");
    let no_probe_call = |what: &str| assert!(rig.calls().is_empty(), "{what}: {:?}", rig.calls());
    // No backup, a backup without bond.bin, and a HEX that elf-guard refuses (data in UICR).
    let raw = em_flashrules::Format::RawBin;
    let (r, _) = run_foreign(&rig, &rig.dir.join("none"), &raw_image(), raw);
    assert!(err(r).contains("not a directory"));
    no_probe_call("no backup");
    let d = rig.backup_dir(true, false);
    fs::remove_file(d.join("bond.bin")).unwrap();
    make_manifest(&d, xl(), &["lfs.bin", "full.bin"]).unwrap();
    let (r, _) = run_foreign(&rig, &d, &raw_image(), raw);
    assert!(err(r).contains("bond.bin is not in the manifest"));
    no_probe_call("no bond.bin");
    let ok = foreign_backup(&rig, true, true);
    let bad = b":0200000400FFFB\n:04D000000102030422\n:00000001FF\n";
    let (r, _) = run_foreign(&rig, &ok, bad, em_flashrules::Format::IntelHex);
    assert!(err(r).contains("elf-guard refused"));
    no_probe_call("elf-guard");
    // Neither UF2 nor ESP formats are for this chip.
    let (r, _) = run_foreign(&rig, &ok, b"x", em_flashrules::Format::Uf2);
    assert!(err(r).contains("not a format the nRF54L15 takes"));
    no_probe_call("UF2");
}

#[test]
fn foreign_nrf54_failures_from_the_download_on_name_the_restore() {
    let restore = "cargo xtask restore xiao-nrf54l15 --serial 2886:0066:0123ABCD";
    for (tag, fail, want) in [
        ("foreign-dl", "download", "the download failed"),
        ("foreign-reset", "reset", "the reset failed"),
        ("foreign-marker", "write", "the reset failed"),
    ] {
        let rig = Rig::new(tag);
        let bk = foreign_backup(&rig, true, true);
        fs::write(rig.dir.join(format!("calls.log.fail.{fail}")), "").unwrap();
        let (r, announced) = run_foreign(&rig, &bk, &raw_image(), em_flashrules::Format::RawBin);
        let e = err(r);
        assert!(e.contains(want) && e.contains(restore), "{tag}: {e}");
        assert_eq!(announced, 1);
    }
    // A verified download whose target cannot be attached afterwards (the foreign firmware may
    // keep SWD off) is a warning, not a failure.
    let rig = Rig::new("foreign-attach");
    let bk = foreign_backup(&rig, true, true);
    fs::write(rig.dir.join("calls.log.fail.attach"), "").unwrap();
    let (r, _) = run_foreign(&rig, &bk, &raw_image(), em_flashrules::Format::RawBin);
    r.unwrap();
    assert_eq!(
        rig.kinds(),
        [
            "list", "read", "read", "download", "write", "write", "write", "write", "reset", "read"
        ]
    );
}
