//! Flashing one image to a board.
//!
//! nRF52840 boards take a UF2 file on the bootloader's mass-storage drive; the drive is found by
//! the board serial under `/dev/disk/by-id`, never by a `/dev/sdX` or `/dev/ttyACMn` name. The
//! nRF54L15 is flashed over SWD and the ESP32-S3 with `espflash`, both by `backup::flash_elf`. Nothing but the image is written.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::backup::esp32s3::FlashOpts;
use crate::backup::safety::Tracked;
use crate::cli::FlashArgs;
use crate::table::Chip;
use crate::{Error, Result, run};

pub(crate) const SERIAL_DIR: &str = "/dev/serial/by-id";
const DISK_DIR: &str = "/dev/disk/by-id";
/// Prefix of the USB CDC port names of EmberMesh firmware.
const CDC_PREFIX: &str = "usb-EmberMesh_";
/// Prefix of the Adafruit UF2 bootloader drive names.
const DRIVE_PREFIX: &str = "usb-Adafruit_nRF_UF2_";

/// The serial in a `/dev/serial/by-id` name such as `usb-EmberMesh_EmberMesh_Companion_<S>-if00`.
pub fn cdc_serial(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(CDC_PREFIX)?;
    let (head, _interface) = rest.rsplit_once("-if")?;
    let (_, serial) = head.rsplit_once('_')?;
    valid_serial(serial).then_some(serial)
}

/// The serial in a `/dev/disk/by-id` name such as `usb-Adafruit_nRF_UF2_<S>-0:0`.
pub fn drive_serial(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(DRIVE_PREFIX)?;
    let (serial, lun) = rest.rsplit_once('-')?;
    (lun == "0:0" && valid_serial(serial)).then_some(serial)
}

/// A serial is plain alphanumerics, so it is safe inside a path.
pub fn valid_serial(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Picks the board to flash among the attached ones (`serial` -> where it is attached).
///
/// A serial is always required: the attached boards cannot be told apart by type, and several
/// board types share one flash base, so an image for the wrong board would pass every check.
pub fn choose(attached: &BTreeMap<String, String>, wanted: Option<&str>) -> Result<String> {
    let Some(w) = wanted else {
        return Err(Error::from(format!(
            "--serial is required; attached boards: {}",
            list(attached)
        )));
    };
    if !valid_serial(w) {
        return Err(Error::from(format!("`{w}` is not a board serial")));
    }
    attached
        .keys()
        .find(|s| s.eq_ignore_ascii_case(w))
        .cloned()
        .ok_or_else(|| {
            Error::from(format!(
                "no board with serial {w} is attached (found: {})",
                list(attached)
            ))
        })
}

fn list(set: &BTreeMap<String, String>) -> String {
    if set.is_empty() {
        "none".into()
    } else {
        set.iter()
            .map(|(serial, port)| format!("{serial} ({port})"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub(crate) fn names(dir: &str) -> Vec<String> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn attached() -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for n in names(DISK_DIR) {
        if let Some(serial) = drive_serial(&n) {
            found.insert(serial.to_owned(), format!("UF2 drive {DISK_DIR}/{n}"));
        }
    }
    for n in names(SERIAL_DIR) {
        if let Some(serial) = cdc_serial(&n) {
            found.insert(serial.to_owned(), format!("{SERIAL_DIR}/{n}"));
        }
    }
    found
}

/// The by-id name to touch for `serial`: the companion interface `-if00`, never the trace port
/// (`-if02`, `usb-trace` builds). Without an `-if00`, the lowest name, so the choice is stable
/// whatever order the directory lists in.
pub fn touch_name<I: IntoIterator<Item = String>>(names: I, serial: &str) -> Option<String> {
    let mut same: Vec<String> = names
        .into_iter()
        .filter(|n| cdc_serial(n) == Some(serial))
        .collect();
    same.sort();
    let i = same.iter().position(|n| n.ends_with("-if00")).unwrap_or(0);
    (i < same.len()).then(|| same.swap_remove(i))
}

pub(crate) fn cdc_path(serial: &str) -> Option<PathBuf> {
    touch_name(names(SERIAL_DIR), serial).map(|n| Path::new(SERIAL_DIR).join(n))
}

/// Runs `cmd`, killing it if it has not exited within `secs` (or when this process is
/// interrupted).
pub(crate) fn run_bounded(cmd: &mut Command, secs: u64) -> Result<()> {
    let child = Tracked::new(cmd.spawn()?);
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(Error::from(format!(
                    "{:?} failed: {status}",
                    cmd.get_program()
                )))
            };
        }
        if Instant::now() >= end {
            child.kill();
            return Err(Error::from(format!(
                "{:?} did not finish within {secs} s",
                cmd.get_program()
            )));
        }
        sleep(Duration::from_millis(50));
    }
}

pub(crate) fn drive_path(serial: &str) -> PathBuf {
    Path::new(DISK_DIR).join(format!("{DRIVE_PREFIX}{serial}-0:0"))
}

pub(crate) fn wait_for(what: &str, secs: u64, mut ready: impl FnMut() -> bool) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(secs);
    while !ready() {
        if Instant::now() >= end {
            return Err(Error::from(format!("timed out waiting for {what}")));
        }
        sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(Error::from(format!(
            "{:?} failed: {}",
            cmd.get_program(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Undoes the escapes of `lsblk -r`: `\xHH` (a space is `\x20`); `\NNN` octal is accepted too.
pub fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let decoded = if b[i] == b'\\' {
            let hex = (b.get(i + 1) == Some(&b'x'))
                .then(|| s.get(i + 2..i + 4))
                .flatten()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            let oct = s
                .get(i + 1..i + 4)
                .filter(|o| o.bytes().all(|c| (b'0'..=b'7').contains(&c)))
                .and_then(|o| u8::from_str_radix(o, 8).ok());
            hex.map(|v| (v, 4)).or(oct.map(|v| (v, 4)))
        } else {
            None
        };
        if let Some((v, len)) = decoded {
            out.push(v);
            i += len;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mount_point(dev: &Path) -> Result<Option<String>> {
    let out = output(Command::new("lsblk").args(["-rno", "MOUNTPOINT"]).arg(dev))?;
    Ok(out
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(unescape))
}

/// A probe selector as `nrf54-common.sh` accepts it: `VID:PID:SERIAL` (4 hex, 4 hex, alphanumeric).
pub fn valid_probe(s: &str) -> bool {
    let mut p = s.split(':');
    match (p.next(), p.next(), p.next(), p.next()) {
        (Some(v), Some(d), Some(n), None) => {
            let hex4 = |x: &str| x.len() == 4 && x.bytes().all(|c| c.is_ascii_hexdigit());
            hex4(v) && hex4(d) && !n.is_empty() && n.bytes().all(|c| c.is_ascii_alphanumeric())
        }
        _ => false,
    }
}

/// Flashes `args.image` from `out_dir`.
pub fn flash(root: &Path, args: &FlashArgs) -> Result<()> {
    let out_dir = root.join("fw-nrf/out");
    let img = args.image;
    let stem = img.stem(args.dev);
    let esp = FlashOpts {
        erase_data: args.erase_data,
        backup: args.backup.as_deref(),
    };
    esp.check_board(img.board)?;
    match img.chip {
        Chip::Esp32s3 => {
            let elf = root.join("fw-esp/out").join(format!("{stem}.elf"));
            if !elf.is_file() {
                return Err(Error::from(format!(
                    "{} not found; run `cargo xtask build {} {}` first",
                    elf.display(),
                    img.board,
                    img.role
                )));
            }
            crate::backup::flash_elf(root, img.board, &elf, args.serial.as_deref(), &esp)
        }
        Chip::Nrf54l15 => {
            crate::backup::require_probe_serial(img.board, args.serial.as_deref())?;
            let elf = out_dir.join(format!("{stem}.elf"));
            if !elf.is_file() {
                return Err(Error::from(format!(
                    "{} not found; run `cargo xtask build {} {}{}` first",
                    elf.display(),
                    img.board,
                    img.role,
                    if args.dev { " --dev" } else { "" }
                )));
            }
            if let Some(probe) = &args.serial
                && !valid_probe(probe)
            {
                return Err(Error::from(format!(
                    "`{probe}` is not a probe selector; want VID:PID:SERIAL (hex:hex:alphanumeric)"
                )));
            }
            crate::backup::flash_elf(
                root,
                img.board,
                &elf,
                args.serial.as_deref(),
                &FlashOpts::default(),
            )
        }
        Chip::Nrf52840 => {
            let mut name = stem.clone();
            if args.dmg_test {
                println!(
                    "    BENCH IMAGE (dmg-test): it corrupts received frames; never flash it to a node in use"
                );
                name.push_str("-dmg-test");
            }
            if args.crypto_v2 {
                println!("    {}", crate::image::CRYPTO_V2_WARNING);
                name.push_str(crate::image::CRYPTO_V2_SUFFIX);
            }
            name.push_str(".uf2");
            flash_uf2(root, &out_dir.join(name), img.base, args)
        }
    }
}

fn flash_uf2(root: &Path, uf2: &Path, base: u32, args: &FlashArgs) -> Result<()> {
    if !uf2.is_file() {
        return Err(Error::from(format!(
            "{} not found; run `cargo xtask build {} {}{}` first",
            uf2.display(),
            args.image.board,
            args.image.role,
            match (args.dmg_test, args.crypto_v2) {
                (false, false) => "",
                (true, false) => " --dmg-test",
                (false, true) => " --crypto-v2",
                (true, true) => " --dmg-test --crypto-v2",
            }
        )));
    }
    // The same check the build ran: right family, right base, nothing at or above the bond store.
    run(Command::new("python3")
        .arg("-I")
        .arg(root.join("fw-nrf/tools/check_uf2.py"))
        .arg(uf2)
        .arg(format!("{base:#x}")))?;

    let serial = choose(&attached(), args.serial.as_deref())?;
    let drive = drive_path(&serial);
    if !drive.exists() {
        let port = cdc_path(&serial).ok_or_else(|| {
            Error::from(format!(
                "board {serial} has neither a CDC port nor a UF2 drive"
            ))
        })?;
        println!("1200-baud touch on {}", port.display());
        run_bounded(Command::new("stty").arg("-F").arg(&port).arg("1200"), 5).map_err(|e| {
            Error::from(format!(
                "1200-baud touch of board {serial} on {} failed: {e}",
                port.display()
            ))
        })?;
        wait_for("the UF2 drive after the 1200-baud touch", 30, || {
            drive.exists()
        })
        .map_err(|e| {
            Error::from(format!(
                "board {serial}: {e} (touched {}); is it a debug image whose first port is not the companion?",
                port.display()
            ))
        })?;
    }
    let dev = fs::canonicalize(&drive)?;
    let drive_serial = output(Command::new("lsblk").args(["-rno", "SERIAL"]).arg(&dev))?;
    if !drive_serial
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case(&serial))
    {
        return Err(Error::from(format!(
            "the drive {} reports serial `{}`, not {serial}; nothing was written",
            drive.display(),
            drive_serial.trim()
        )));
    }
    let mount = match mount_point(&dev)? {
        Some(m) => m,
        None => {
            output(
                Command::new("udisksctl")
                    .args(["mount", "--no-user-interaction", "-b"])
                    .arg(&dev),
            )?;
            mount_point(&dev)?.ok_or("the drive is not mounted after udisksctl mount")?
        }
    };
    let name = uf2.file_name().ok_or("the UF2 path has no file name")?;
    let dest = Path::new(&mount).join(name);
    println!("copying {} to {}", uf2.display(), dest.display());
    if let Err(e) = fs::copy(uf2, &dest) {
        // The bootloader resets when the last block lands, so the drive can vanish under the copy.
        if drive.exists() {
            return Err(e.into());
        }
        eprintln!("note: the drive went away during the copy ({e}); checking the board restarts");
    }
    wait_for("the UF2 drive to leave", 30, || !drive.exists())?;
    // The new image may enumerate under another name or not at all (bring-up and test images),
    // so a missing port is a warning: the bootloader already took the image.
    match wait_for("the board to reappear", 30, || cdc_path(&serial).is_some()) {
        Ok(()) => println!("flashed {serial}: the board restarted"),
        Err(_) => {
            eprintln!("warning: flashed {serial}, but no EmberMesh USB port reappeared within 30 s")
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::Board;

    fn set(items: &[&str]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|s| (s.to_string(), format!("/dev/serial/by-id/x_{s}-if00")))
            .collect()
    }

    #[test]
    fn the_lr2021_carrier_is_not_flashed_without_a_serial() {
        let args = |board, serial: Option<&str>| FlashArgs {
            image: crate::table::find(board, crate::table::Role::Repeater).unwrap(),
            dev: false,
            serial: serial.map(String::from),
            erase_data: false,
            backup: None,
            dmg_test: false,
            crypto_v2: false,
        };
        // Refused before the (missing) image is even looked for.
        let e = flash(
            Path::new("/nonexistent-root"),
            &args(Board::Xiao54Lr2021, None),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("--serial") && e.contains("is required"), "{e}");
        // With a serial it gets as far as the image; xiao54 never needed one.
        for (board, serial) in [
            (Board::Xiao54Lr2021, Some("2886:0066:0123ABCD")),
            (Board::Xiao54, None),
        ] {
            let e = flash(Path::new("/nonexistent-root"), &args(board, serial))
                .unwrap_err()
                .to_string();
            assert!(
                e.contains("not found; run `cargo xtask build"),
                "{board}: {e}"
            );
        }
    }

    #[test]
    fn cdc_names() {
        assert_eq!(
            cdc_serial("usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if00"),
            Some("0123456789ABCDEF")
        );
        assert_eq!(
            cdc_serial("usb-EmberMesh_EmberMesh_Room_Server_FEDCBA9876543210-if00"),
            Some("FEDCBA9876543210")
        );
        assert_eq!(
            cdc_serial("usb-Seeed_Studio_XIAO_nrf54_CMSIS-DAP_0123ABCD-if02"),
            None
        );
        assert_eq!(cdc_serial("usb-EmberMesh_NoInterface_ABC"), None);
        assert_eq!(cdc_serial("usb-EmberMesh_Bad_../x-if00"), None);
    }

    #[test]
    fn drive_names() {
        assert_eq!(
            drive_serial("usb-Adafruit_nRF_UF2_0123456789ABCDEF-0:0"),
            Some("0123456789ABCDEF")
        );
        assert_eq!(
            drive_serial("usb-Adafruit_nRF_UF2_0123456789ABCDEF-0:0-part1"),
            None
        );
        assert_eq!(drive_serial("usb-Other_X-0:0"), None);
        assert_eq!(drive_serial("usb-Adafruit_nRF_UF2_-0:0"), None);
    }

    #[test]
    fn touch_prefers_if00_in_any_order() {
        let a = "usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if00";
        let b = "usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if02";
        let other = "usb-EmberMesh_EmberMesh_Companion_FEDCBA9876543210-if00";
        for order in [[a, b, other], [b, a, other], [other, b, a]] {
            let got = touch_name(order.iter().map(|s| s.to_string()), "0123456789ABCDEF");
            assert_eq!(got.as_deref(), Some(a));
        }
        let only = touch_name([b.to_string()], "0123456789ABCDEF");
        assert_eq!(only.as_deref(), Some(b));
        assert_eq!(touch_name([a.to_string()], "FEDCBA9876543210"), None);
        assert_eq!(touch_name(Vec::new(), "0123456789ABCDEF"), None);
    }

    #[test]
    fn touch_fallback_without_if00_is_stable() {
        let p = "usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if04";
        let q = "usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if02";
        for order in [[p, q], [q, p]] {
            let got = touch_name(order.iter().map(|s| s.to_string()), "0123456789ABCDEF");
            assert_eq!(got.as_deref(), Some(q));
        }
    }

    #[test]
    fn run_bounded_kills_a_stuck_command() {
        let t = Instant::now();
        let err = run_bounded(Command::new("sleep").arg("5"), 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not finish within 1 s"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(4));
        assert!(run_bounded(&mut Command::new("true"), 5).is_ok());
        assert!(run_bounded(&mut Command::new("false"), 5).is_err());
    }

    #[test]
    fn wait_times_out_with_a_clear_error() {
        let err = wait_for("the UF2 drive", 0, || false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out waiting for the UF2 drive"), "{err}");
    }

    #[test]
    fn serials() {
        assert!(valid_serial("0123456789ABCDEF"));
        assert!(!valid_serial(""));
        assert!(!valid_serial("a/b"));
        assert!(!valid_serial(".."));
    }

    #[test]
    fn choose_requires_a_serial() {
        for attached in [set(&["AAA", "BBB"]), set(&["AAA"]), set(&[])] {
            let err = choose(&attached, None).unwrap_err().to_string();
            assert!(err.contains("--serial is required"), "{err}");
            for serial in attached.keys() {
                assert!(
                    err.contains(serial) && err.contains("/dev/serial/by-id"),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn choose_matches_the_serial() {
        let two = set(&["AAA", "BBB"]);
        assert_eq!(choose(&two, Some("bbb")).unwrap(), "BBB");
        let err = choose(&two, Some("CCC")).unwrap_err().to_string();
        assert!(err.contains("AAA"), "{err}");
        assert!(choose(&two, Some("../x")).is_err());
        assert!(choose(&set(&[]), Some("AAA")).is_err());
    }

    #[test]
    fn mount_escapes() {
        assert_eq!(unescape("/run/media/me/UF2BOOT"), "/run/media/me/UF2BOOT");
        assert_eq!(unescape(r"/run/media/a\x20b"), "/run/media/a b");
        assert_eq!(unescape(r"/m/a\040b"), "/m/a b");
        assert_eq!(unescape(r"/m/caf\xc3\xa9"), "/m/caf\u{e9}");
        assert_eq!(unescape(r"trail\"), r"trail\");
        assert_eq!(unescape(r"\xZZ\x2"), r"\xZZ\x2");
        assert_eq!(unescape(r"\089"), r"\089");
    }

    #[test]
    fn probe_selectors() {
        assert!(valid_probe("2886:0066:0123ABCD"));
        assert!(!valid_probe("0123ABCD"));
        assert!(!valid_probe("2886:0066:"));
        assert!(!valid_probe("2886:0066:69C4 03A1"));
        assert!(!valid_probe("2886:0066:ab:cd"));
        assert!(!valid_probe("zz86:0066:AB"));
        assert!(!valid_probe("-r:0066:AB"));
        assert!(!valid_probe("288:00660:AB"));
    }
}
