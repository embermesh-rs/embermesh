//! Flashing one image to a board.
//!
//! nRF52840 boards take a UF2 file on the bootloader's mass-storage drive; the drive is found by
//! the board serial under `/dev/disk/by-id`, never by a `/dev/sdX` or `/dev/ttyACMn` name (on
//! Windows by the same names, see [`crate::platform`], never by a drive letter or `COMn`). The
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
use crate::platform::{self, DriveTools};
use crate::table::{Chip, Role};
use crate::{Error, Result, run};

/// Seconds for the UF2 drive to go after the copy. The system can still be writing the file when
/// the copy returns, and the bootloader programs flash as the blocks arrive. A Heltec T1 flash
/// has gone past 30 s before the board restarted.
pub(crate) const LEAVE_WAIT_S: u64 = 120;
/// Seconds for the board's USB port to appear after the new image starts.
pub(crate) const APP_WAIT_S: u64 = 60;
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

fn attached() -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for n in platform::disk_names() {
        if let Some(serial) = drive_serial(&n) {
            found.insert(
                serial.to_owned(),
                format!("UF2 drive {}", platform::disk_label(&n)),
            );
        }
    }
    for n in platform::serial_names() {
        if let Some(serial) = cdc_serial(&n) {
            found.insert(serial.to_owned(), platform::serial_label(&n));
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
    touch_name(platform::serial_names(), serial).map(|n| platform::serial_path(&n))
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
    platform::disk_path(&format!("{DRIVE_PREFIX}{serial}-0:0"))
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

/// The built file `flash` writes for `args`: the UF2 (nRF52840) or the ELF.
pub(crate) fn image_path(root: &Path, args: &FlashArgs) -> PathBuf {
    let mut name = args.image.stem(args.dev);
    for (on, suffix) in [
        (args.settings_probe, crate::image::SETTINGS_PROBE_SUFFIX),
        (args.ota_bench, crate::image::OTA_BENCH_SUFFIX),
        (args.lua_bench, crate::image::LUA_BENCH_SUFFIX),
        (args.dmg_test, crate::image::DMG_TEST_SUFFIX),
        (args.crypto_v2, crate::image::CRYPTO_V2_SUFFIX),
        (args.ext_probe, crate::image::EXT_PROBE_SUFFIX),
    ] {
        if on {
            name.push_str(suffix);
        }
    }
    let (out, ext) = match args.image.chip {
        Chip::Esp32s3 => ("fw-esp/out", "elf"),
        Chip::Nrf54l15 => ("fw-nrf/out", "elf"),
        Chip::Nrf52840 => ("fw-nrf/out", "uf2"),
    };
    root.join(out).join(format!("{name}.{ext}"))
}

/// The refusals of [`flash`] that need neither the image nor the board.
///
/// # Errors
///
/// The wipe image, an option of another chip, or a missing or malformed `--serial`.
pub(crate) fn precheck(args: &FlashArgs) -> Result<()> {
    let img = args.image;
    esp_opts(args).check_board(img.board)?;
    if img.role == Role::Wipe {
        // The wipe image erases the node's identity, contacts and bonds the moment it boots, with
        // no backup and no question. It is for the web flasher, which takes a backup first.
        return Err(Error::from(format!(
            "{} erases the node's identity, contacts and bonds when it boots; xtask does not flash it. \
             Take a `cargo xtask backup` first and use the web flasher's wipe",
            img.bin
        )));
    }
    crate::backup::require_probe_serial(img.board, args.serial.as_deref())?;
    let Some(serial) = args.serial.as_deref() else {
        return match img.chip {
            // Only the boards with a default probe go without one.
            Chip::Nrf54l15 => Ok(()),
            Chip::Nrf52840 => choose(&attached(), None).map(|_| ()),
            Chip::Esp32s3 => crate::backup::esp32s3::serial_mac(None).map(|_| ()),
        };
    };
    match img.chip {
        Chip::Esp32s3 => crate::backup::esp32s3::mac_arg(serial).map(|_| ()),
        Chip::Nrf54l15 if !valid_probe(serial) => Err(Error::from(format!(
            "`{serial}` is not a probe selector; want VID:PID:SERIAL (hex:hex:alphanumeric)"
        ))),
        Chip::Nrf52840 if !valid_serial(serial) => {
            Err(Error::from(format!("`{serial}` is not a board serial")))
        }
        _ => Ok(()),
    }
}

/// The options only the ESP32-S3 has.
fn esp_opts(args: &FlashArgs) -> FlashOpts<'_> {
    FlashOpts {
        erase_data: args.erase_data,
        backup: args.backup.as_deref(),
        port: args.port.as_deref(),
    }
}

/// Flashes the built file of `args.image`.
pub fn flash(root: &Path, args: &FlashArgs) -> Result<()> {
    precheck(args)?;
    let img = args.image;
    let file = image_path(root, args);
    if args.ext_probe {
        println!("    {}", crate::image::EXT_PROBE_WARNING);
    }
    match img.chip {
        Chip::Esp32s3 => {
            if args.settings_probe {
                println!("    {}", crate::image::SETTINGS_PROBE_WARNING);
            }
            if args.ota_bench {
                println!("    {}", crate::image::OTA_BENCH_WARNING);
            }
            if args.lua_bench {
                println!("    {}", crate::image::LUA_BENCH_WARNING);
            }
            let elf = file;
            if !elf.is_file() {
                return Err(Error::from(format!(
                    "{} not found; run `cargo xtask build {} {}{}` first",
                    elf.display(),
                    img.board,
                    img.role,
                    if args.settings_probe {
                        " --settings-probe"
                    } else if args.ota_bench {
                        " --ota-bench"
                    } else if args.lua_bench {
                        " --lua-bench"
                    } else if args.ext_probe {
                        " --ext-probe"
                    } else {
                        ""
                    }
                )));
            }
            crate::backup::flash_elf(
                root,
                img.board,
                &elf,
                args.serial.as_deref(),
                &esp_opts(args),
            )
        }
        Chip::Nrf54l15 => {
            let elf = file;
            if !elf.is_file() {
                return Err(Error::from(format!(
                    "{} not found; run `cargo xtask build {} {}{}{}` first",
                    elf.display(),
                    img.board,
                    img.role,
                    if args.dev { " --dev" } else { "" },
                    if args.ext_probe { " --ext-probe" } else { "" }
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
            if args.dmg_test {
                println!("    {}", crate::image::DMG_TEST_WARNING);
            }
            if args.crypto_v2 {
                println!("    {}", crate::image::CRYPTO_V2_WARNING);
            }
            flash_uf2(root, &file, img.base, args)
        }
    }
}

fn flash_uf2(root: &Path, uf2: &Path, base: u32, args: &FlashArgs) -> Result<()> {
    if !uf2.is_file() {
        return Err(Error::from(format!(
            "{} not found; run `cargo xtask build {} {}{}{}` first",
            uf2.display(),
            args.image.board,
            args.image.role,
            if args.ext_probe { " --ext-probe" } else { "" },
            match (args.dmg_test, args.crypto_v2) {
                (false, false) => "",
                (true, false) => " --dmg-test",
                (false, true) => " --crypto-v2",
                (true, true) => " --dmg-test --crypto-v2",
            }
        )));
    }
    // The same check the build ran: right family, right base, nothing at or above the bond store.
    run(platform::python()?
        .arg("-I")
        .arg(root.join("fw-nrf/tools/check_uf2.py"))
        .arg(uf2)
        .arg(format!("{base:#x}")))?;

    let serial = choose(&attached(), args.serial.as_deref())?;
    let drive = drive_path(&serial);
    if !platform::present(&drive) {
        let port = cdc_path(&serial).ok_or_else(|| {
            Error::from(format!(
                "board {serial} has neither a CDC port nor a UF2 drive"
            ))
        })?;
        println!("1200-baud touch on {}", port.display());
        platform::touch_1200(&port).map_err(|e| {
            Error::from(format!(
                "1200-baud touch of board {serial} on {} failed: {e}",
                port.display()
            ))
        })?;
        wait_for("the UF2 drive after the 1200-baud touch", 30, || {
            platform::present(&drive)
        })
        .map_err(|e| {
            Error::from(format!(
                "board {serial}: {e} (touched {}); is it a debug image whose first port is not the companion?",
                port.display()
            ))
        })?;
    }
    let dev = platform::Drive::open(&drive, DriveTools::Plain)?;
    let drive_serial = dev.serial()?;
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
    let mount = dev.mount()?;
    // The same bootloader check backup and restore run: a drive that says it belongs to another
    // board is refused, and an unknown one needs --allow-unknown-bootloader.
    let info_path = mount.join(INFO_FILE);
    let info = read_info(&dev.shown(&info_path), dev.open_file(&info_path, &mount))?;
    let boot = vet_boot_info(&info, args.image.board, args.allow_unknown_bootloader)?;
    if let Some(w) = em_backup::drive::shared_bootloader_warning(args.image.board.name(), &boot) {
        eprintln!("warning: {w}");
    }
    let name = uf2.file_name().ok_or("the UF2 path has no file name")?;
    let dest = mount.join(name);
    println!("copying {} to {}", uf2.display(), dev.shown(&dest));
    let copy = dev.start_copy(uf2, &mount, &dest)?;
    if let Err(e) = copy.finish() {
        // The bootloader resets when the last block lands, so the drive can vanish under the copy.
        if !dev.left_after_error() {
            return Err(e.into());
        }
        eprintln!("note: the drive went away during the copy ({e}); checking the board restarts");
    }
    wait_for("the UF2 drive to leave", LEAVE_WAIT_S, || dev.left())?;
    // The new image may enumerate under another name or not at all (bring-up and test images),
    // so a missing port is a warning: the bootloader already took the image.
    match wait_for("the board to reappear", APP_WAIT_S, || {
        cdc_path(&serial).is_some()
    }) {
        Ok(()) => println!("flashed {serial}: the board restarted"),
        Err(_) => {
            eprintln!(
                "warning: flashed {serial}, but no EmberMesh USB port reappeared within {APP_WAIT_S} s"
            )
        }
    }
    Ok(())
}

/// The bootloader's description of itself on the UF2 drive.
const INFO_FILE: &str = "INFO_UF2.TXT";

/// Reads `INFO_UF2.TXT`, opened on the mounted drive, at most one byte over what
/// [`em_backup::drive::parse_boot_info`] accepts (so an oversized file is refused there). `shown`
/// is its path for messages.
fn read_info(shown: &str, file: Result<fs::File>) -> Result<String> {
    use std::io::Read;
    let max = em_backup::drive::MAX_INFO as u64 + 1;
    let mut raw = Vec::new();
    file.and_then(|f| Ok(f.take(max).read_to_end(&mut raw)?))
        .map_err(|e| Error::from(format!("cannot read {shown}: {e}; nothing was written")))?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// Checks the drive's `INFO_UF2.TXT` against `board`, as backup and restore do: a Model or
/// Board-ID of another board is refused, and one this tool does not know is refused unless
/// `allow_unknown` (then it is a warning). Prints what the bootloader says.
fn vet_boot_info(
    text: &str,
    board: crate::table::Board,
    allow_unknown: bool,
) -> Result<em_backup::drive::BootInfo> {
    let info = em_backup::drive::parse_boot_info(text)
        .map_err(|e| Error::from(format!("{e}; nothing was written")))?;
    let known = em_backup::drive::check_boot_info(&info, board.name())
        .map_err(|e| Error::from(e.to_string()))?;
    println!(
        "bootloader: {}, Model `{}`, Board-ID `{}`",
        info.version, info.model, info.board_id
    );
    if !known {
        if !allow_unknown {
            return Err(Error::from(format!(
                "Board-ID `{}` is not one this tool knows for a {board}; nothing was written. If \
                 this really is a {board}, run again with --allow-unknown-bootloader",
                info.board_id
            )));
        }
        eprintln!(
            "warning: Board-ID `{}` is not one this tool knows for a {board}",
            info.board_id
        );
    }
    Ok(info)
}

/// The rules of `board` in `em-flashrules`.
fn foreign_spec(board: crate::table::Board) -> Result<&'static em_flashrules::BoardSpec> {
    em_flashrules::board(board.name())
        .ok_or_else(|| Error::from(format!("flash --foreign does not know {board}")))
}

/// The refusals of [`flash_foreign`] that need neither the file nor the board.
///
/// # Errors
///
/// A board without rules, or an `--image-for` that names another board.
pub(crate) fn precheck_foreign(args: &crate::cli::FlashForeignArgs) -> Result<()> {
    foreign_spec(args.board)?;
    given_confirms(args).map(|_| ())
}

/// The confirmations the command line gives for `flash --foreign`: `--replace-bootloader` gives
/// [`em_flashrules::Confirm::ReplaceBootloader`], and `--image-for` naming the board that is
/// flashed gives [`em_flashrules::Confirm::BoardUnverified`]. No image says which board it was
/// built for, and an image for another board can drive pins against another radio's outputs.
///
/// # Errors
///
/// `--image-for` names another board than the one flashed.
fn given_confirms(args: &crate::cli::FlashForeignArgs) -> Result<Vec<em_flashrules::Confirm>> {
    if args.image_for != args.board {
        return Err(Error::from(format!(
            "the image is for {} but you are flashing {}; nothing was written",
            args.image_for, args.board
        )));
    }
    let mut given = vec![em_flashrules::Confirm::BoardUnverified];
    if args.replace_bootloader {
        given.push(em_flashrules::Confirm::ReplaceBootloader);
    }
    Ok(given)
}

/// What a missing confirmation needs from the user.
fn confirm_hint(c: em_flashrules::Confirm) -> &'static str {
    match c {
        em_flashrules::Confirm::ReplaceBootloader => {
            "this image replaces the bootloader and the partition table (a merged image from \
             0x0): run again with --replace-bootloader to allow that"
        }
        em_flashrules::Confirm::BoardUnverified => {
            "xtask cannot tell from the file which board it was built for: state it with \
             --image-for <board>"
        }
    }
}

/// Refuses a verdict that must not run: any refusal, a confirmation that was not `given`, or
/// (`final_`) no plan to run. Before the node is read, an ESP32-S3 app image may still wait for
/// the node's partition table.
fn foreign_gate(
    v: &em_flashrules::Verdict,
    given: &[em_flashrules::Confirm],
    final_: bool,
) -> Result<()> {
    if !v.refusals.is_empty() {
        let lines: Vec<String> = v.refusals.iter().map(|f| format!("  {f}")).collect();
        return Err(Error::from(format!(
            "flash --foreign refused this image; nothing was written:\n{}",
            lines.join("\n")
        )));
    }
    if let Some(c) = v.confirm.iter().find(|c| !given.contains(c)) {
        return Err(Error::from(format!(
            "{}; nothing was written",
            confirm_hint(*c)
        )));
    }
    let pending = !final_ && v.needs_node_table && v.plan.is_none();
    if !(v.is_allowed(given) || pending) {
        return Err(Error::from(
            "flash --foreign has no write plan for this image; nothing was written",
        ));
    }
    Ok(())
}

/// What the warning names, besides the verdict.
struct ForeignReport<'a> {
    file: &'a Path,
    image: &'a [u8],
    spec: &'static em_flashrules::BoardSpec,
    /// The node as the user named it, normalised (MAC, board serial or probe).
    node: String,
    /// The `--serial` value for the restore command (with `--port` where the board needs one).
    serial: &'a str,
    backup: &'a Path,
}

impl ForeignReport<'_> {
    /// The warning printed after the checks pass and before any write.
    fn render(&self, v: &em_flashrules::Verdict) -> String {
        use em_flashrules::{Format, Region, Step};
        use std::fmt::Write as _;
        let sha = crate::backup::hash::sha256_hex(self.image);
        let format = v.format.map_or("unknown format", Format::as_str);
        let mut s = String::new();
        let _ = writeln!(
            s,
            "FOREIGN IMAGE {} ({format}, {} bytes, sha256 {})",
            self.file.display(),
            self.image.len(),
            &sha[..16]
        );
        let _ = writeln!(
            s,
            "  board {} ({}), {}",
            self.spec.name, self.spec.chip, self.node
        );
        for step in v.plan.iter().flat_map(|p| &p.steps) {
            match step {
                Step::WriteBytes { addr, len, .. } => {
                    let what = if v.format == Some(Format::EspMerged) {
                        "the merged image: bootloader, partition table and app"
                    } else {
                        "the app, in the node's app slot"
                    };
                    let _ = writeln!(s, "  writes {} {what}", Region::new(*addr, *len));
                }
                Step::EraseOtadata { addr, len } => {
                    let _ = writeln!(
                        s,
                        "  writes {} otadata, erased so the bootloader starts the new app",
                        Region::new(*addr, *len)
                    );
                }
                Step::Program { format, spans } => {
                    for r in spans {
                        let _ = writeln!(s, "  writes {r} {format} data");
                    }
                }
            }
        }
        let _ = writeln!(
            s,
            "  This replaces EmberMesh. The other firmware may erase, reformat or misread the \
             node's\n  identity, settings, contacts and BLE bonds. They are in the backup {}.",
            self.backup.display()
        );
        if self.spec.chip == em_flashrules::Chip::Nrf52840 {
            // The nRF52840 has no way to read its bond store and /lfs without the maint image,
            // so only the app was compared with the backup.
            let _ = writeln!(
                s,
                "  Only the app was compared with the backup, not the bond store and /lfs: take \
                 the backup\n  right before flashing."
            );
        }
        for w in &v.warnings {
            let _ = writeln!(s, "  {w}");
        }
        let _ = write!(
            s,
            "  To go back: cargo xtask restore {} --serial {} {}",
            self.spec.name,
            self.serial,
            self.backup.display()
        );
        s
    }
}

/// Flashes firmware that was not built here (`flash <board> --foreign <file>`), after checking
/// it against the board.
///
/// The file is read once (a regular file, at most [`em_flashrules::MAX_IMAGE_LEN`] bytes) and
/// judged by `em-flashrules`. An `--image-for` that is not the board, any refusal, or a
/// confirmation not given (a merged ESP32-S3 image without `--replace-bootloader`) stops here, before the board is looked for. The chip backend then
/// checks the backup against the node; the warning (board, node, what is written, the warnings,
/// how to go back) is printed after those checks and before the first write.
///
/// # Errors
///
/// The file cannot be read, the image is refused, or the backend refuses or fails.
pub fn flash_foreign(root: &Path, args: &crate::cli::FlashForeignArgs) -> Result<()> {
    let spec = foreign_spec(args.board)?;
    let given = given_confirms(args)?;
    let image =
        crate::backup::safety::read_regular_max(&args.file, em_flashrules::MAX_IMAGE_LEN as u64)?;
    let first = em_flashrules::check(spec, &image, &em_flashrules::NodeFacts::default());
    // The final gate runs here, before the board is touched, unless the plan still needs the
    // node's partition table (an ESP32-S3 app alone); it runs again on the final verdict.
    foreign_gate(&first, &given, !first.needs_node_table)?;
    let format = first
        .format
        .ok_or("flash --foreign: no format detected; nothing was written")?;
    let node = match spec.chip {
        em_flashrules::Chip::Esp32s3 => {
            let mac = crate::backup::esp32s3::mac_arg(&args.serial)?;
            format!("node {}", crate::backup::esp32s3::mac_colon(&mac))
        }
        em_flashrules::Chip::Nrf52840 => format!("node {}", args.serial.to_ascii_uppercase()),
        em_flashrules::Chip::Nrf54l15 => format!("probe {}", args.serial),
    };
    // The restore command names the bridge port too (the Heltec V3).
    let restore_target = match &args.port {
        Some(p) => format!("{} --port {}", args.serial, p.display()),
        None => args.serial.clone(),
    };
    let report = ForeignReport {
        file: &args.file,
        image: &image,
        spec,
        node,
        serial: &restore_target,
        backup: &args.backup,
    };
    let f = crate::backup::Foreign {
        board: args.board,
        serial: &args.serial,
        port: args.port.as_deref(),
        spec,
        image: crate::backup::ForeignImage {
            bytes: &image,
            format,
        },
        backup: &args.backup,
        given: &given,
    };
    crate::backup::flash_foreign(root, &f, &first, &mut |v| {
        foreign_gate(v, &given, true)?;
        eprintln!("{}", report.render(v));
        Ok(())
    })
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
    fn the_wipe_image_is_never_flashed_by_xtask() {
        for board in [Board::Xiao, Board::HeltecT1, Board::Rak3401, Board::Techo] {
            let args = FlashArgs {
                image: crate::table::find(board, crate::table::Role::Wipe).unwrap(),
                dev: false,
                serial: Some("ABC".into()),
                port: None,
                erase_data: false,
                backup: None,
                dmg_test: false,
                crypto_v2: false,
                settings_probe: false,
                ota_bench: false,
                lua_bench: false,
                ext_probe: false,
                allow_unknown_bootloader: false,
                build: false,
            };
            // Refused before the (missing) image or the serial is looked at.
            let e = flash(Path::new("/nonexistent-root"), &args)
                .unwrap_err()
                .to_string();
            assert!(e.contains("erases the node's identity"), "{e}");
        }
    }

    #[test]
    fn the_lr2021_carrier_is_not_flashed_without_a_serial() {
        let args = |board, serial: Option<&str>| FlashArgs {
            image: crate::table::find(board, crate::table::Role::Repeater).unwrap(),
            dev: false,
            serial: serial.map(String::from),
            port: None,
            erase_data: false,
            backup: None,
            dmg_test: false,
            crypto_v2: false,
            settings_probe: false,
            ota_bench: false,
            lua_bench: false,
            ext_probe: false,
            allow_unknown_bootloader: false,
            build: false,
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

    fn info_text(model: &str, id: &str) -> String {
        format!("UF2 Bootloader 0.9.0 lib/nrfx (v2.0.0)\r\nModel: {model}\r\nBoard-ID: {id}\r\n")
    }

    #[test]
    fn the_drive_must_belong_to_the_board_before_a_copy() {
        // Each board's own bootloader id is accepted.
        for (board, model, id) in [
            (Board::HeltecT114, "HT-n5262", "HT-n5262"),
            (Board::HeltecT096, "", "HT-n5262G"),
            (
                Board::Xiao,
                "Seeed XIAO nRF52840",
                "Seeed_XIAO_nRF52840_Sense",
            ),
            (Board::Rak4631, "WisBlock RAK4631", "WisBlock-RAK4631-Board"),
            (Board::SeeedWioTrackerL1, "Seeed TRACKER L1", "TRACKER L1"),
            (Board::RakWismeshTag, "WisMesh Tag", "WisMesh-Tag"),
            (
                Board::ElecrowThinkNodeM3,
                "ELECROW ThinkNode-M3",
                "nRF52840-ThinkNode-M3-v1",
            ),
            (
                Board::ElecrowThinkNodeM1,
                "ELECROW ThinkNodeM1",
                "nRF52840-ThinkNodeM1-v1",
            ),
            (Board::LilygoTechoLite, "Lilygo", "T-Echo-Lite-nRF52840"),
            (Board::Techo, "LilyGo T-Echo", "nRF52840-TEcho-v1"),
            // A factory Tag has the RAK4631's bootloader.
            (
                Board::RakWismeshTag,
                "WisBlock RAK4631",
                "WisBlock-RAK4631-Board",
            ),
            (
                Board::SeeedT1000e,
                "Seeed T1000-E for Meshtastic",
                "nRF52840-T1000-E-v1",
            ),
        ] {
            let info = vet_boot_info(&info_text(model, id), board, false)
                .unwrap_or_else(|e| panic!("{board}: {e}"));
            assert_eq!(info.board_id, id);
        }
        // The XIAO's id is accepted for the Solar Node: they share it (flash warns).
        vet_boot_info(
            &info_text("Seeed XIAO nRF52840", "Seeed_XIAO_nRF52840_Sense"),
            Board::SeeedSensecapSolar,
            false,
        )
        .unwrap();
        // Another board's id is refused, even with --allow-unknown-bootloader, and even when the
        // other field names the board flashed.
        for (board, model, id) in [
            (Board::HeltecT114, "HT-n5262", "HT-n5262G"),
            (Board::HeltecT096, "HT-n5262", "HT-n5262"),
            (
                Board::Xiao,
                "Seeed T1000-E for Meshtastic",
                "nRF52840-T1000-E-v1",
            ),
            (Board::Rak4631, "", "HT-n5262"),
            // The two new ids, neither for a board with a family word in them (`Seeed`, the
            // Tag's `RAK4631` drive) nor the reverse.
            (Board::Xiao, "Seeed TRACKER L1", "TRACKER L1"),
            (Board::SeeedSensecapSolar, "Seeed TRACKER L1", "TRACKER L1"),
            (Board::Rak4631, "WisMesh Tag", "WisMesh-Tag"),
            (Board::Rak3401, "WisMesh Tag", "WisMesh-Tag"),
            (
                Board::Rak4631,
                "ELECROW ThinkNode-M3",
                "nRF52840-ThinkNode-M3-v1",
            ),
            (
                Board::ElecrowThinkNodeM3,
                "ELECROW ThinkNodeM1",
                "nRF52840-ThinkNodeM1-v1",
            ),
            (
                Board::ElecrowThinkNodeM3,
                "ELECROW ThinkNodeM6",
                "nRF52840-ThinkNodeM6-v1",
            ),
            (
                Board::ElecrowThinkNodeM1,
                "ELECROW ThinkNode-M3",
                "nRF52840-ThinkNode-M3-v1",
            ),
            (
                Board::ElecrowThinkNodeM1,
                "LilyGo T-Echo",
                "nRF52840-TEcho-v1",
            ),
            // The T-Echo and the T-Echo Lite, both ways.
            (Board::Techo, "Lilygo", "T-Echo-Lite-nRF52840"),
            (Board::LilygoTechoLite, "LilyGo T-Echo", "nRF52840-TEcho-v1"),
            (Board::LilygoTechoLite, "LilyGo T-Echo", "LilyGo-T-Echo-v1"),
            (
                Board::SeeedWioTrackerL1,
                "Seeed TRACKER L1",
                "TRACKER L1 1W",
            ),
            (
                Board::SeeedWioTrackerL1,
                "Seeed XIAO nRF52840",
                "Seeed_XIAO_nRF52840_Sense",
            ),
        ] {
            for allow in [false, true] {
                let e = vet_boot_info(&info_text(model, id), board, allow)
                    .unwrap_err()
                    .to_string();
                assert!(e.contains("nothing was written"), "{board}: {e}");
            }
        }
        // An unknown id needs --allow-unknown-bootloader.
        let unknown = info_text("Tracker", "Some-Board");
        let e = vet_boot_info(&unknown, Board::HeltecT114, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("--allow-unknown-bootloader"), "{e}");
        vet_boot_info(&unknown, Board::HeltecT114, true).unwrap();
        // Not a bootloader's description at all, or too long.
        assert!(vet_boot_info("hello", Board::Xiao, true).is_err());
        let long = "x".repeat(em_backup::drive::MAX_INFO + 1);
        assert!(vet_boot_info(&long, Board::Xiao, true).is_err());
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

    #[cfg(unix)]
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

    // -----------------------------------------------------------------------------------------
    // flash --foreign

    use crate::cli::FlashForeignArgs;

    fn foreign_args(board: Board, image_for: Board, file: &Path, rb: bool) -> FlashForeignArgs {
        FlashForeignArgs {
            board,
            file: file.to_path_buf(),
            serial: "AA:BB:CC:DD:EE:FF".into(),
            port: None,
            backup: PathBuf::from("/nonexistent-backup"),
            replace_bootloader: rb,
            image_for,
        }
    }

    /// A merged ESP32-S3 image with Arduino's `default_8MB` table and an app.
    fn merged() -> Vec<u8> {
        crate::backup::esp32s3::fixtures::merged_image()
    }

    fn tmp_file(tag: &str, data: &[u8]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-ff-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let p = d.join("image.bin");
        fs::write(&p, data).unwrap();
        p
    }

    #[test]
    fn an_image_for_another_board_is_refused_before_the_file_is_read() {
        let e = flash_foreign(
            Path::new("/nonexistent-root"),
            &foreign_args(
                Board::Xiao54Lr2021,
                Board::Xiao54,
                Path::new("/nonexistent/image.hex"),
                false,
            ),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            e,
            "the image is for xiao-nrf54l15 but you are flashing ablabs-xiao-nrf54l15-lr2021; \
             nothing was written"
        );
        let a = foreign_args(Board::XiaoEsp32s3, Board::XiaoEsp32s3, Path::new("x"), true);
        assert_eq!(
            given_confirms(&a).unwrap(),
            [
                em_flashrules::Confirm::BoardUnverified,
                em_flashrules::Confirm::ReplaceBootloader
            ]
        );
    }

    #[test]
    fn an_unconfirmed_merged_image_is_refused_before_the_board_is_looked_for() {
        let file = tmp_file("merged", &merged());
        let a = foreign_args(Board::XiaoEsp32s3, Board::XiaoEsp32s3, &file, false);
        let e = flash_foreign(Path::new("/nonexistent-root"), &a)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("--replace-bootloader") && e.contains("nothing was written"),
            "{e}"
        );
        // Confirmed, it gets as far as looking for the board's port, which no test machine has
        // for a placeholder MAC.
        let a = foreign_args(Board::XiaoEsp32s3, Board::XiaoEsp32s3, &file, true);
        let e = flash_foreign(Path::new("/nonexistent-root"), &a)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no USB-Serial-JTAG port"), "{e}");
        // The wrong chip is refused with its code.
        let a = foreign_args(Board::Xiao, Board::Xiao, &file, true);
        let e = flash_foreign(Path::new("/nonexistent-root"), &a)
            .unwrap_err()
            .to_string();
        assert!(e.contains("E_WRONG_CHIP"), "{e}");
        let _ = fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn the_gate_refuses_codes_missing_confirmations_and_no_plan() {
        let spec = foreign_spec(Board::XiaoEsp32s3).unwrap();
        let v = em_flashrules::check(spec, &merged(), &em_flashrules::NodeFacts::default());
        use em_flashrules::Confirm::{BoardUnverified, ReplaceBootloader};
        let e = foreign_gate(&v, &[BoardUnverified], true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("--replace-bootloader"), "{e}");
        let e = foreign_gate(&v, &[ReplaceBootloader], true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("--image-for"), "{e}");
        foreign_gate(&v, &[BoardUnverified, ReplaceBootloader], true).unwrap();
        // An app alone waits for the node's table before the node is read, never after.
        let app = crate::backup::esp32s3::fixtures::esp_image(3, 0x2000, true);
        let v = em_flashrules::check(spec, &app, &em_flashrules::NodeFacts::default());
        assert!(v.needs_node_table);
        foreign_gate(&v, &[BoardUnverified], false).unwrap();
        assert!(foreign_gate(&v, &[BoardUnverified], true).is_err());
        // A refusal lists its code.
        let v = em_flashrules::check(spec, b"PK\x03\x04zip", &em_flashrules::NodeFacts::default());
        let e = foreign_gate(&v, &[BoardUnverified], false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("E_DFU_ZIP"), "{e}");
    }

    #[test]
    fn the_warning_names_the_image_board_node_writes_and_the_way_back() {
        let spec = foreign_spec(Board::XiaoEsp32s3).unwrap();
        let image = merged();
        let v = em_flashrules::check(spec, &image, &em_flashrules::NodeFacts::default());
        let report = ForeignReport {
            file: Path::new("Xiao_S3_companion-merged.bin"),
            image: &image,
            spec,
            node: "node AA:BB:CC:DD:EE:FF".into(),
            serial: "AA:BB:CC:DD:EE:FF",
            backup: Path::new("bk"),
        };
        let text = report.render(&v);
        println!("{text}");
        let sha = crate::backup::hash::sha256_hex(&image);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "FOREIGN IMAGE Xiao_S3_companion-merged.bin (ESP-IDF merged image, {} bytes, \
                 sha256 {})",
                image.len(),
                &sha[..16]
            )
        );
        assert_eq!(
            lines[1],
            "  board xiao-esp32s3 (ESP32-S3), node AA:BB:CC:DD:EE:FF"
        );
        assert_eq!(
            lines[2],
            format!(
                "  writes 0x0..{:#x} the merged image: bootloader, partition table and app",
                image.len()
            )
        );
        assert!(text.contains("This replaces EmberMesh."));
        assert!(text.contains("They are in the backup bk."));
        for w in &v.warnings {
            assert!(text.contains(&format!("  {}: ", w.code)), "{w}");
        }
        assert!(text.contains("W_REPLACES_BOOTLOADER") && text.contains("W_IDENTITY_AT_RISK"));
        assert_eq!(
            lines.last().unwrap(),
            &"  To go back: cargo xtask restore xiao-esp32s3 --serial AA:BB:CC:DD:EE:FF bk"
        );
    }

    #[test]
    fn flashrules_boards_agree_with_the_table_and_the_layouts() {
        use crate::backup::layout::{Space, layout};
        assert_eq!(em_flashrules::BOARDS.len(), Board::ALL.len());
        for b in Board::ALL {
            let spec = foreign_spec(b).unwrap();
            let l = layout(b);
            assert_eq!(spec.name, b.name());
            assert_eq!(Board::parse(spec.alias), Some(b), "{b}");
            assert_eq!(em_flashrules::board(spec.alias), Some(spec));
            assert_eq!(spec.chip.as_str(), l.chip, "{b}");
            // The data windows are the layout's bond store, then /lfs.
            let win = |name: &str| {
                let f = l.file(name).unwrap();
                em_flashrules::Region::new(f.addr, f.size.unwrap())
            };
            assert_eq!(spec.data, [win("bond.bin"), win("lfs.bin")], "{b}");
            match spec.chip {
                em_flashrules::Chip::Nrf52840 => {
                    // The app area is the layout's app.bin, and every image of the board links
                    // at its base.
                    assert_eq!(spec.app, win("app.bin"), "{b}");
                    assert_eq!(spec.app.end(), u64::from(spec.data[0].addr));
                    for i in crate::table::IMAGES.iter().filter(|i| i.board == b) {
                        assert_eq!(i.base, spec.app.addr, "{b} {}", i.bin);
                    }
                    assert_eq!(l.file("app.bin").unwrap().space, Space::Flash);
                }
                em_flashrules::Chip::Nrf54l15 => {
                    // Below the bond store, inside full.bin, which ends with /lfs.
                    assert_eq!(spec.app.addr, 0);
                    assert_eq!(spec.app.end(), u64::from(spec.data[0].addr), "{b}");
                    assert_eq!(win("full.bin").end(), spec.data[1].end(), "{b}");
                    assert!(u64::from(spec.flash_size) >= win("full.bin").end());
                }
                em_flashrules::Chip::Esp32s3 => {
                    assert_eq!(spec.app, win("full.bin"), "{b}");
                    assert_eq!(spec.flash_size, win("full.bin").len, "{b}");
                }
            }
        }
    }

    /// A one-block nRF52840 UF2 at `addr`.
    fn uf2_block(addr: u32) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        let words = [
            0x0A32_4655,
            0x9E5D_5157,
            0x2000,
            addr,
            256,
            0,
            1,
            0xADA5_2840u32,
        ];
        for (i, w) in words.iter().enumerate() {
            b[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        b[508..].copy_from_slice(&0x0AB1_6F30u32.to_le_bytes());
        b
    }

    #[test]
    fn nrf52_verdicts_pass_the_final_gate_before_the_board_and_say_what_was_compared() {
        use em_flashrules::Confirm::BoardUnverified;
        let spec = foreign_spec(Board::Xiao).unwrap();
        let image = uf2_block(0x27000);
        let v = em_flashrules::check(spec, &image, &em_flashrules::NodeFacts::default());
        assert!(!v.needs_node_table);
        // The dispatcher's early gate is the final one here: the missing board confirmation
        // stops it before the board is looked for.
        let e = foreign_gate(&v, &[], !v.needs_node_table)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("cannot tell from the file") && e.contains("--image-for"),
            "{e}"
        );
        foreign_gate(&v, &[BoardUnverified], true).unwrap();
        let report = ForeignReport {
            file: Path::new("f.uf2"),
            image: &image,
            spec,
            node: "node 0123456789ABCDEF".into(),
            serial: "0123456789ABCDEF",
            backup: Path::new("bk"),
        };
        let text = report.render(&v);
        assert!(
            text.contains(
                "  Only the app was compared with the backup, not the bond store and /lfs"
            ),
            "{text}"
        );
        assert!(
            text.contains("  writes 0x27000..0x27100 UF2 data"),
            "{text}"
        );
        // The other chips compare their data windows, so they do not say so.
        let esp = foreign_spec(Board::XiaoEsp32s3).unwrap();
        let m = merged();
        let v = em_flashrules::check(esp, &m, &em_flashrules::NodeFacts::default());
        let report = ForeignReport {
            spec: esp,
            image: &m,
            ..report
        };
        assert!(!report.render(&v).contains("Only the app was compared"));
    }
}
