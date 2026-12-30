//! Building one image: cargo, the load-range and size gates, and the output files.
//!
//! The nRF images are built in `fw-nrf` ([`build`]); the ESP32-S3 images in `fw-esp`, a separate
//! workspace on the Espressif Xtensa toolchain ([`build_esp`]).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::elf;
use crate::platform;
use crate::table::{Board, Chip, Feature, Image, Role};
use crate::{Error, Result, run};

use crate::platform::ESP_HELP;

const KIB: u32 = 1024;

/// Paths and external tools the build needs.
#[derive(Debug)]
pub struct Tools {
    /// `fw-nrf`: its toolchain file selects the pinned nightly.
    pub fw: PathBuf,
    /// `fw-nrf/out`.
    pub out: PathBuf,
    objcopy: PathBuf,
    nm: PathBuf,
    uf2conv: PathBuf,
    check_uf2: PathBuf,
    guard: PathBuf,
    /// Selects the C compiler, where `fw-nrf/.cargo/config.toml` cannot (Windows).
    c_env: Vec<(String, std::ffi::OsString)>,
}

/// A command that runs in `fw-nrf` under the toolchain that directory pins, whatever toolchain
/// started this program. The Espressif environment (`LIBCLANG_PATH`, the Xtensa compilers on
/// `PATH`, from `export-esp.sh`) is removed: its `libclang` breaks the bindgen builds of the nRF
/// radio crates.
pub fn fw_command(program: &str, fw: &Path) -> Command {
    let mut c = fw_command_with_env(program, fw);
    c.env_remove("LIBCLANG_PATH").env_remove("CLANG_PATH");
    // The OTA public key is for the fw-esp build only.
    c.env_remove(crate::ota::PUBKEY_ENV);
    if let Some(path) = platform::build_path().or_else(|| std::env::var_os("PATH")) {
        c.env("PATH", without_esp_path(&path));
    }
    c
}

/// Like [`fw_command`], but the environment is left as it is (for `fw-esp`).
fn fw_command_with_env(program: &str, fw: &Path) -> Command {
    let mut c = Command::new(program);
    c.current_dir(fw);
    // `cargo run` (stable) exports these; they would override fw-nrf/rust-toolchain.toml.
    for v in [
        "RUSTUP_TOOLCHAIN",
        "CARGO",
        "RUSTC",
        "RUSTDOC",
        "RUSTC_WRAPPER",
    ] {
        c.env_remove(v);
    }
    // No build ever needs the OTA signing key; build scripts must not see it.
    c.env_remove(crate::ota::SIGNING_KEY_ENV);
    if let Some(path) = platform::build_path() {
        c.env("PATH", path);
    }
    c
}

/// `path` without the directories of the Espressif toolchain that `export-esp.sh` adds
/// (`.../toolchains/esp/...`, `.../xtensa-esp-elf/...`).
pub fn without_esp_path(path: &std::ffi::OsStr) -> std::ffi::OsString {
    let keep: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|d| {
            let s = platform::path_key(d);
            !(s.contains("xtensa-esp") || s.contains("/toolchains/esp/"))
        })
        .collect();
    std::env::join_paths(keep).unwrap_or_else(|_| path.to_owned())
}

fn capture(cmd: &mut Command) -> Result<String> {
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

impl Tools {
    /// Locates the tools of the toolchain pinned in `fw-nrf`.
    pub fn locate(root: &Path, uf2conv: Option<PathBuf>) -> Result<Tools> {
        let fw = root.join("fw-nrf");
        let vv = capture(fw_command("rustc", &fw).arg("-vV"))?;
        let host = vv
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .ok_or("rustc -vV printed no host line")?
            .to_string();
        let sysroot = capture(fw_command("rustc", &fw).args(["--print", "sysroot"]))?;
        let bin = Path::new(sysroot.trim())
            .join("lib/rustlib")
            .join(host)
            .join("bin");
        let tool = |name: &str| -> Result<PathBuf> {
            let p = bin.join(platform::exe_name(name));
            if p.is_file() {
                Ok(p)
            } else {
                Err(Error::from(format!(
                    "missing {} (rustup component add llvm-tools)",
                    p.display()
                )))
            }
        };
        let uf2conv = uf2conv.unwrap_or_else(|| root.join("vendor/meshcore/uf2conv.py"));
        if !uf2conv.is_file() {
            return Err(Error::from(format!(
                "missing {} (set UF2CONV)",
                uf2conv.display()
            )));
        }
        Ok(Tools {
            objcopy: tool("llvm-objcopy")?,
            nm: tool("llvm-nm")?,
            uf2conv,
            check_uf2: fw.join("tools/check_uf2.py"),
            guard: fw.join("tools/elf-guard.py"),
            c_env: platform::c_compiler_env(root, &bin)?,
            out: fw.join("out"),
            fw,
        })
    }
}

/// Options that shape a build.
#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Release images with every log record (feature `verbose-logs`).
    pub verbose: bool,
    /// Replaces the warn target (KiB).
    pub target_kib: Option<u32>,
    /// Replaces the fail gate (KiB).
    pub fail_kib: Option<u32>,
    /// Bench only: add the radio's `dmg-test` feature and write `<stem>-dmg-test` files. Set
    /// only for one nRF52840 companion (see `cli`); [`features`] never adds it.
    pub dmg_test: bool,
    /// Experimental: add the `crypto-v2` feature and write `<stem>-cryptov2` files. Set only for
    /// one nRF52840 companion (see `cli`); [`features`] never adds it.
    pub crypto_v2: bool,
    /// Bench only: add the `settings-probe` feature and write `<stem>-settings-probe` files.
    /// Set only for the T-Deck companion (see `cli`); [`features`] never adds it.
    pub settings_probe: bool,
    /// Bench only: add the `ota-bench` feature and write `<stem>-ota-bench` files. Set only for
    /// the T-Deck companion (see `cli`); [`features`] never adds it.
    pub ota_bench: bool,
    /// Bench only: add the `lua-bench` feature and write `<stem>-lua-bench` files. Set only for
    /// the T-Deck companion (see `cli`); [`features`] never adds it.
    pub lua_bench: bool,
    /// Bench only: add the `ext-probe` feature and write `<stem>-ext-probe` files. Set only for
    /// the images of [`has_ext_probe`]; [`features`] never adds it.
    pub ext_probe: bool,
    /// Bench only: add the `rx-fix-8b5` feature and write `<stem>-rx-fix-8b5` files. Set only for
    /// the images of [`has_rx_fix_8b5`]; [`features`] never adds it.
    pub rx_fix_8b5: bool,
}

/// The file-name suffix of a companion that corrupts received frames.
pub const DMG_TEST_SUFFIX: &str = "-dmg-test";
/// Printed when such an image is flashed.
pub const DMG_TEST_WARNING: &str = "BENCH IMAGE (dmg-test): it corrupts received frames; never \
     flash it to a node in use";

/// The warning for a file that has the name of a bench or experimental image, wherever it lies:
/// for `flash --image`, which takes any file.
pub fn bench_warning(file: &std::path::Path) -> Option<&'static str> {
    let stem = file.file_stem()?.to_str()?;
    [
        (EXT_PROBE_SUFFIX, EXT_PROBE_WARNING),
        (RX_FIX_8B5_SUFFIX, RX_FIX_8B5_WARNING),
        (LUA_BENCH_SUFFIX, LUA_BENCH_WARNING),
        (OTA_BENCH_SUFFIX, OTA_BENCH_WARNING),
        (SETTINGS_PROBE_SUFFIX, SETTINGS_PROBE_WARNING),
        (DMG_TEST_SUFFIX, DMG_TEST_WARNING),
        (CRYPTO_V2_SUFFIX, CRYPTO_V2_WARNING),
    ]
    .into_iter()
    .find_map(|(suffix, warning)| stem.ends_with(suffix).then_some(warning))
}

/// The file-name suffix of an image with the SX1262's earlier strong-signal receive fix.
pub const RX_FIX_8B5_SUFFIX: &str = "-rx-fix-8b5";
/// Printed whenever such an image is built or flashed.
pub const RX_FIX_8B5_WARNING: &str = "BENCH IMAGE (rx-fix-8b5): it has the SX1262's earlier \
     strong-signal receive fix, for a comparison; never flash it to a node in use";

/// Whether `img` exists with the earlier receive fix: the nRF52840 companions and repeaters with
/// an SX1262.
pub fn has_rx_fix_8b5(img: &Image) -> bool {
    img.chip == Chip::Nrf52840
        && matches!(img.role, Role::Companion | Role::Repeater)
        && !features(img, false, false).contains(&"lr1110")
}

/// The file-name suffix of a repeater with the test extension.
pub const EXT_PROBE_SUFFIX: &str = "-ext-probe";
/// Printed whenever an ext-probe image is built or flashed.
pub const EXT_PROBE_WARNING: &str = "BENCH IMAGE (ext-probe): its test extension crashes the node \
     on command; never flash it to a node in use";

/// What the test extension may add to the warn target of the ESP32-S3 repeater, KiB. It takes about
/// 42 KiB there and the target of the stock image leaves 2 KiB: without an allowance every build
/// of this bench image would warn, and the target must stay tight for the image that ships. The
/// fail limit is the same for both.
const EXT_PROBE_ALLOWANCE_KIB: u32 = 48;

/// The warn target of an ESP32-S3 image, KiB; 0 for none.
fn esp_target_kib(img: &Image, opts: &Options) -> u32 {
    match opts.target_kib {
        Some(kib) => kib,
        None if opts.ext_probe && img.target_kib > 0 => img.target_kib + EXT_PROBE_ALLOWANCE_KIB,
        None => img.target_kib,
    }
}

/// Whether the binary of `img` has the test extension of the feature `ext-probe`: one repeater per
/// chip. The feature changes nothing in the other binaries, so an `-ext-probe` image of one would
/// be a plain repeater under a false name.
pub fn has_ext_probe(img: &Image) -> bool {
    img.role == Role::Repeater
        && matches!(img.board, Board::Xiao | Board::Xiao54 | Board::XiaoEsp32s3)
}

/// Adds the test extension to the image's name, and prints what it is.
///
/// # Errors
///
/// `img` has no such image.
fn name_ext_probe(img: &Image, stem: &mut String) -> Result<()> {
    if !has_ext_probe(img) {
        return Err(Error::from(format!(
            "--ext-probe only exists for the XIAO nRF52840, XIAO nRF54L15 and XIAO ESP32-S3 \
             repeater images, not {}",
            img.bin
        )));
    }
    stem.push_str(EXT_PROBE_SUFFIX);
    println!("    {EXT_PROBE_WARNING}");
    Ok(())
}

/// The file-name suffix of the T-Deck Lua bench image.
pub const LUA_BENCH_SUFFIX: &str = "-lua-bench";
/// Printed whenever the Lua bench image is built or flashed.
pub const LUA_BENCH_WARNING: &str = "BENCH IMAGE (lua-bench): its USB console opens hostile \
     test apps; \
     never flash it to a node in use";

/// Set to `true` for an image that runs Lua apps, and only there, since it changes the image: esp-rtos
/// then also looks at the guard word at the end of a thread's stack each time it switches threads.
const STACK_CHECK_ENV: &str = "ESP_RTOS_CONFIG_SW_TASK_OVERFLOW_DETECTION";

/// The file-name suffix of the T-Deck update bench image.
pub const OTA_BENCH_SUFFIX: &str = "-ota-bench";
/// Printed whenever the update bench image is built or flashed.
pub const OTA_BENCH_WARNING: &str = "BENCH IMAGE (ota-bench): its USB console drives the update \
     flow and prints the web upload window's code; never flash it to a node in use";

/// The file-name suffix of the T-Deck settings-probe bench image.
pub const SETTINGS_PROBE_SUFFIX: &str = "-settings-probe";
/// Printed whenever the settings-probe image is built or flashed.
pub const SETTINGS_PROBE_WARNING: &str = "BENCH IMAGE (settings-probe): it changes the node's \
     settings on a fixed script; never flash it to a node in use";

/// The file-name suffix of an experimental `crypto-v2` image.
pub const CRYPTO_V2_SUFFIX: &str = "-cryptov2";
/// Printed whenever a `crypto-v2` image is built or flashed.
pub const CRYPTO_V2_WARNING: &str = "EXPERIMENTAL IMAGE (crypto-v2): FluxCore-compatible v2 crypto, not reviewed for release; never flash it to a node in use";

/// Outcome of the flash size check.
#[derive(Debug, PartialEq, Eq)]
pub enum Gate {
    /// Within the target.
    Ok,
    /// Over the target.
    Warn,
    /// Over the fail limit.
    Fail,
}

/// Compares the flash an image occupies with its warn target (0 for none) and the fail limit.
pub fn flash_gate(used: u32, target: u32, fail: u32) -> Gate {
    if used > fail {
        Gate::Fail
    } else if target > 0 && used > target {
        Gate::Warn
    } else {
        Gate::Ok
    }
}

/// Whether the RAM left before the stack is under what the role wants.
pub fn ram_short(free: u32, min_free: u32) -> bool {
    min_free > 0 && free < min_free
}

/// Whether an image's main stack of `stack` bytes is what the table wants (`want` bytes,
/// [`Image::stack_kib`]). On the ESP32-S3 the stack is what the statics leave, so `want` is the
/// minimum. On the nRF chips it is a fixed block and must be `want`: the nRF54L15 tools clear the
/// boot marker, which sits right below it, by address (`backup::nrf54`).
pub fn stack_ok(chip: Chip, stack: u32, want: u32) -> bool {
    match chip {
        Chip::Esp32s3 => stack >= want,
        Chip::Nrf52840 | Chip::Nrf54l15 => stack == want,
    }
}

/// Prints an image's main stack, `stack` bytes, and checks it with [`stack_ok`].
///
/// # Errors
///
/// The stack has the wrong size, or is `None`: the ELF does not say how large it is.
fn check_stack(img: &Image, dev: bool, stack: Option<u32>) -> Result<()> {
    let stem = img.stem(dev);
    let stack = stack.ok_or_else(|| {
        Error::from(format!(
            "FAIL: {stem}: the ELF does not show the main stack's size"
        ))
    })?;
    let want = img.stack_kib(dev) * KIB;
    println!("    main stack: {stack} bytes ({} KiB)", kib(stack));
    if stack_ok(img.chip, stack, want) {
        return Ok(());
    }
    Err(Error::from(match img.chip {
        Chip::Esp32s3 => format!(
            "FAIL: {stem}: the main stack is {stack} bytes, under the {want} it needs; the statics \
             (the heap sizes of `firmware!` in fw-esp/src/lib.rs among them) take too much RAM"
        ),
        Chip::Nrf52840 | Chip::Nrf54l15 => format!(
            "FAIL: {stem}: the main stack is {stack} bytes, not the {want} of xtask/src/table.rs; \
             keep fw-nrf/memory_x.rs and the table equal"
        ),
    }))
}

/// [`check_stack`] on the ELF of an ESP32-S3 image: esp-hal's linker script gives the rest of the
/// RAM after the statics to the section `.stack`, `_stack_end_cpu0` to `_stack_start_cpu0`.
fn check_esp_stack(img: &Image, elf: &[u8]) -> Result<()> {
    check_stack(
        img,
        false,
        elf::section(elf, ".stack").map(|(_, size)| size),
    )
}

/// Cargo features of one build, in the order they are passed.
pub fn features(img: &Image, dev: bool, verbose: bool) -> Vec<&'static str> {
    let mut f = vec![img.chip.feature()];
    f.extend(img.features.iter().map(|f| f.name()));
    f.extend(low_battery_feature(img));
    // Companions compile out every record; the other roles keep INFO for the console, except
    // the ESP32-S3 server, observer and KISS images, which keep WARN ([`esp_warn_logs`]).
    // The nRF54L15  images read their log over RTT and the UART, so a companion keeps the
    // records and the DEBUG level there, as with VERBOSE=1.
    let dev_image = dev || img.dev_only();
    if img.role.is_tool() {
        // A tool image has no logger; the records are compiled out.
        f.push("quiet-logs");
    } else if verbose || (dev_image && img.role == Role::Companion) {
        f.extend(["verbose-logs", "stack-logs"]);
    } else if img.role == Role::Companion {
        f.push("quiet-logs");
    } else if img.role.is_dev() {
        f.push("stack-logs");
    } else if esp_warn_logs(img) {
        f.extend(["stack-logs", "warn-logs"]);
    } else {
        f.extend(["stack-logs", "info-logs"]);
    }
    if dev_image {
        f.extend(["uart-companion", "debug-awake", "rtt", "hang-test"]);
    }
    f
}

/// The feature for the low-battery mode of a server image: the whole mode on a board that reads its
/// battery, else eco by hand and the commands only. The other roles have none of it, and their
/// images do not carry the code.
fn low_battery_feature(img: &Image) -> Option<&'static str> {
    if !img.role.is_server() {
        None
    } else if img.board.reads_battery() {
        Some("low-battery")
    } else {
        Some("eco")
    }
}

/// Whether a release image keeps only WARN and ERROR records (`fw-esp` feature `warn-logs`):
/// the ESP32-S3 repeater, room server, their uplink and bridge images, the observer and the KISS
/// modem.
/// Their flash is the tightest, and a node in the field is read through its CLI, not its log. The
/// KISS modem filters its log at WARN at run time anyway, so it shows nothing new or less. The
/// sensor keeps INFO; the companion compiles every record out.
fn esp_warn_logs(img: &Image) -> bool {
    img.chip == crate::table::Chip::Esp32s3
        && matches!(
            img.role,
            Role::Repeater
                | Role::RoomServer
                | Role::RepeaterUplink
                | Role::RoomServerUplink
                | Role::RepeaterBridgeRs232
                | Role::RepeaterBridgeEspnow
                | Role::Observer
                | Role::Kiss
        )
}

/// One row of the nRF54L15 summary table.
#[derive(Debug)]
pub struct Row54 {
    /// Output stem.
    pub name: String,
    /// Flash used, KiB.
    pub used_kib: u32,
    /// Flash left, KiB.
    pub free_kib: u32,
    /// RAM left before the stack, KiB.
    pub ram_free_kib: u32,
}

/// Result of building one image.
#[derive(Debug, Default)]
pub struct Built {
    /// A size gate warned.
    pub warned: bool,
    /// Summary row (nRF54L15 only).
    pub row: Option<Row54>,
}

/// The file name the wipe image's UF2 is also published under, `<board>_WIPE-identity-and-contacts.uf2`
/// (`<board>` is the bin name without `_wipe`); `None` for any other image.
pub fn wipe_uf2_name(img: &Image) -> Option<String> {
    if img.role != Role::Wipe {
        return None;
    }
    let board = img.bin.strip_suffix("_wipe")?;
    Some(format!("{board}_WIPE-identity-and-contacts.uf2"))
}

/// KiB to bytes; an error when the size does not fit in 32 bits.
pub fn kib_bytes(flag: &str, k: u32) -> Result<u32> {
    k.checked_mul(KIB).ok_or_else(|| {
        Error::from(format!(
            "{flag} {k} is too large (at most {} KiB)",
            u32::MAX / KIB
        ))
    })
}

fn kib(n: u32) -> u32 {
    n / KIB
}

/// Builds one image and writes its files to `out`. A failed gate is an `Err`.
pub fn build(tools: &Tools, img: &Image, dev: bool, opts: &Options) -> Result<Built> {
    let chip = img.chip;
    let mut stem = img.stem(dev);
    let mut feats = features(img, dev, opts.verbose).join(",");
    if opts.dmg_test {
        if chip != Chip::Nrf52840 || img.role != Role::Companion {
            return Err(Error::from(format!(
                "--dmg-test only exists for nRF52840 companion images, not {}",
                img.bin
            )));
        }
        feats.push_str(",dmg-test");
        stem.push_str("-dmg-test");
        println!(
            "    BENCH IMAGE (dmg-test): it corrupts received frames; never flash it to a node in use"
        );
    }
    if opts.crypto_v2 {
        if chip != Chip::Nrf52840 || img.role != Role::Companion {
            return Err(Error::from(format!(
                "--crypto-v2 only exists for nRF52840 companion images, not {}",
                img.bin
            )));
        }
        feats.push_str(",crypto-v2");
        stem.push_str(CRYPTO_V2_SUFFIX);
        println!("    {CRYPTO_V2_WARNING}");
    }
    if opts.ext_probe {
        name_ext_probe(img, &mut stem)?;
        feats.push_str(",ext-probe");
    }
    if opts.rx_fix_8b5 {
        if !has_rx_fix_8b5(img) {
            return Err(Error::from(format!(
                "--rx-fix-8b5 only exists for nRF52840 companion and repeater images with an \
                 SX1262, not {}",
                img.bin
            )));
        }
        feats.push_str(",rx-fix-8b5");
        stem.push_str(RX_FIX_8B5_SUFFIX);
        println!("    {RX_FIX_8B5_WARNING}");
    }
    match chip {
        Chip::Nrf52840 => println!("==> {} (base {:#x})", stem, img.base),
        Chip::Nrf54l15 => println!("==> {stem} (nRF54L15, RRAM 0)"),
        Chip::Esp32s3 => unreachable!("ESP32-S3 images are built by build_esp"),
    }
    let mut cargo = fw_command("cargo", &tools.fw);
    cargo.envs(tools.c_env.iter().map(|(k, v)| (k, v)));
    cargo.args(["build", "--locked", "--release"]);
    if let Some(t) = chip.cargo_target() {
        cargo.args(["--target", t]);
    }
    cargo.args([
        "--bin",
        img.bin,
        "--no-default-features",
        "--features",
        &feats,
    ]);
    run(&mut cargo)?;

    let elf_path = tools
        .fw
        .join("target")
        .join(chip.target_dir())
        .join("release")
        .join(img.bin);
    let elf_bytes = std::fs::read(&elf_path)?;
    let (lo, hi) = elf::load_range(&elf_bytes)
        .map_err(|e| Error::from(format!("{}: {e}", elf_path.display())))?;
    let limit = chip.limit();
    if lo != img.base || hi > limit {
        return Err(Error::from(format!(
            "ELF load range {lo:#07x}..{hi:#07x} is outside {:#x}..{limit:#X}",
            img.base
        )));
    }
    // Digits after `0x`: 5 for the nRF52 window, 6 for the nRF54.
    let w = if chip == Chip::Nrf52840 { 7 } else { 8 };
    println!("    ELF loads {lo:#0w$x}..{hi:#0w$x}");

    let used = hi - lo;
    let region = limit - img.base;
    let target = kib_bytes("--target-kib", opts.target_kib.unwrap_or(img.target_kib))?;
    let fail = match opts.fail_kib {
        Some(k) => kib_bytes("--fail-kib", k)?,
        None => img.fail_bytes(),
    };
    let mut warned = false;
    print!(
        "    flash: {used} bytes ({} KiB) of {region} ({} KiB free)",
        kib(used),
        kib(region.saturating_sub(used))
    );
    if target > 0 {
        print!(", target {} KiB", kib(target));
    }
    println!();
    match flash_gate(used, target, fail) {
        Gate::Fail => {
            return Err(Error::from(format!(
                "FAIL: image is larger than {} KiB",
                kib(fail)
            )));
        }
        Gate::Warn => {
            eprintln!("    WARN: image is over its {} KiB target", kib(target));
            warned = true;
        }
        Gate::Ok => {}
    }
    let nm_out = capture(Command::new(&tools.nm).arg(&elf_path))?;
    let ram = elf::nm_symbol(&nm_out, "__euninit").zip(elf::nm_symbol(&nm_out, "_stack_end"));
    let min_free = img.role.min_free_kib() * KIB;
    if let Some((euninit, stack_end)) = ram {
        let statics = euninit.saturating_sub(chip.ram_start());
        let free = stack_end.saturating_sub(euninit);
        println!(
            "    RAM: statics {statics} bytes ({} KiB), free before the stack {free} bytes ({} KiB)",
            kib(statics),
            kib(free)
        );
        if ram_short(free, min_free) {
            eprintln!("    WARN: under {} KiB of free RAM", kib(min_free));
            warned = true;
        }
    }
    let stack = elf::nm_symbol(&nm_out, "_stack_start")
        .zip(elf::nm_symbol(&nm_out, "_stack_end"))
        .map(|(start, end)| start.saturating_sub(end));
    check_stack(img, dev, stack)?;

    std::fs::create_dir_all(&tools.out)?;
    let out = |ext: &str| tools.out.join(format!("{stem}.{ext}"));
    // The file `flash` takes (the UF2, or the ELF on the nRF54L15) gets its name last.
    match chip {
        Chip::Nrf52840 => {
            std::fs::copy(&elf_path, out("elf"))?;
            let unchecked = out("unchecked.uf2");
            run(Command::new(&tools.objcopy)
                .args(["-O", "binary"])
                .arg(&elf_path)
                .arg(out("bin")))?;
            // The vendored uf2conv.py runs in place, isolated (-I).
            run(platform::python()?
                .arg("-I")
                .arg(&tools.uf2conv)
                .args([
                    "-c",
                    "-f",
                    "0xADA52840",
                    "-b",
                    &format!("{:#x}", img.base),
                    "-o",
                ])
                .arg(&unchecked)
                .arg(out("bin")))?;
            run(platform::python()?
                .arg("-I")
                .arg(&tools.check_uf2)
                .arg(&unchecked)
                .arg(format!("{:#x}", img.base)))?;
            crate::dfu_pkg::write_for_image(img, &stem, &tools.out)?;
            std::fs::rename(&unchecked, out("uf2"))?;
            println!("    UF2: {}", out("uf2").display());
            if let Some(name) = wipe_uf2_name(img) {
                // The file a person drags onto the bootloader drive: the name says what it does.
                std::fs::copy(out("uf2"), tools.out.join(&name))?;
                println!("    wipe UF2: {}", tools.out.join(&name).display());
            }
            Ok(Built { warned, row: None })
        }
        Chip::Nrf54l15 => {
            run(Command::new(&tools.objcopy)
                .args(["-O", "ihex"])
                .arg(&elf_path)
                .arg(out("hex")))?;
            let guard = |extra: &[&str], file: PathBuf| -> Result<bool> {
                let mut c = platform::python()?;
                c.arg("-I").arg(&tools.guard).args(extra).arg(file);
                Ok(c.status()?.success())
            };
            if !guard(&[], elf_path.clone())? || !guard(&["--hex"], out("hex"))? {
                return Err(Error::from(format!(
                    "FAIL: elf-guard refused {stem} ({} and {} stay for inspection; do not flash them)",
                    elf_path.display(),
                    out("hex").display()
                )));
            }
            publish(&elf_path, &out("elf"))?;
            let (euninit, stack_end) = ram.unwrap_or((0, 0));
            Ok(Built {
                warned,
                row: Some(Row54 {
                    name: stem,
                    used_kib: kib(used),
                    free_kib: kib(limit - used),
                    ram_free_kib: kib(stack_end.saturating_sub(euninit)),
                }),
            })
        }
        Chip::Esp32s3 => unreachable!("ESP32-S3 images are built by build_esp"),
    }
}

/// Copies `src` to `dest` so that `dest` is either the old file or the whole new one, also when
/// the build is interrupted.
fn publish(src: &Path, dest: &Path) -> Result<()> {
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    std::fs::copy(src, &part)?;
    std::fs::rename(&part, dest)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// ESP32-S3

/// The Rust release the Espressif toolchain must report in `fw-esp`.
const ESP_RUSTC_RELEASE: &str = "1.97.";
/// The Xtensa C compiler the esp crates need on `PATH`.
const ESP_GCC: &str = "xtensa-esp-elf-gcc";
/// The most bytes of `export-esp.sh` that are read.
const EXPORT_MAX: u64 = 64 * 1024;

/// Paths and environment of the `fw-esp` build.
#[derive(Debug)]
pub struct EspTools {
    /// `fw-esp`: its toolchain file selects the `esp` toolchain.
    pub fw: PathBuf,
    /// `fw-esp/out`.
    pub out: PathBuf,
    /// Variables to set on every command (`LIBCLANG_PATH`, `PATH`).
    env: Vec<(String, String)>,
    /// The checked `EM_OTA_PUBKEY` (lowercase hex); `None` builds dev images.
    ota_pubkey: Option<String>,
}

/// Whether `release` (the `release:` line of `rustc -vV`) is the pinned Xtensa Rust.
pub fn esp_rustc_ok(vv: &str) -> bool {
    vv.lines()
        .find_map(|l| l.strip_prefix("release: "))
        .is_some_and(|r| r.trim().starts_with(ESP_RUSTC_RELEASE))
}

/// Expands `$PATH`, `${PATH}`, `$HOME` and `${HOME}` in `v`, and nothing else: any other `$`,
/// and a backtick or backslash, make the value unacceptable.
fn expand(v: &str, path: &str, home: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = v;
    while let Some(i) = rest.find(['$', '`', '\\']) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if !tail.starts_with('$') {
            return None;
        }
        let (name, len) = if let Some(t) = tail.strip_prefix("${") {
            let end = t.find('}')?;
            (&t[..end], end + 3)
        } else {
            let t = &tail[1..];
            let end = t
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(t.len());
            (&t[..end], end + 1)
        };
        out.push_str(match name {
            "PATH" => path,
            "HOME" => home,
            _ => return None,
        });
        rest = &tail[len..];
    }
    out.push_str(rest);
    Some(out)
}

/// The value of one `export NAME=VALUE` line of an `export-esp.sh`. The value is one fully
/// quoted string (`"..."`, no inner quote) or a bare word without whitespace, quotes, `#` or
/// shell metacharacters; `$PATH` and `$HOME` are expanded, any other `$` is refused. Nothing is
/// run. The last assignment wins, as in a shell.
fn export_value(text: &str, name: &str, path: &str, home: &str) -> Option<String> {
    text.lines().rev().find_map(|l| {
        let rest = l.trim().strip_prefix("export ")?.strip_prefix(name)?;
        let v = rest.strip_prefix('=')?;
        let v = match v.strip_prefix('"') {
            Some(q) => {
                let (inner, after) = q.split_once('"')?;
                if !after.trim().is_empty() {
                    return None;
                }
                inner
            }
            None => {
                let bare = v.trim_end();
                let bad = |c: char| c.is_whitespace() || "'\"#;&|<>()*?[]!~".contains(c);
                if bare.is_empty() || bare.contains(bad) {
                    return None;
                }
                bare
            }
        };
        expand(v, path, home)
    })
}

/// Whether the PowerShell line `line` assigns to the environment variable `name` anywhere, in any
/// way: `$Env:NAME = `, `$Env:NAME += `, `${Env:NAME} = `, after another command, or continued on the
/// next line. A comment does not.
fn assigns_env_ps1(line: &str, name: &str) -> bool {
    if line.starts_with('#') {
        return false;
    }
    // ASCII only, so every index is also one of `line`.
    let lower = line.to_ascii_lowercase();
    let var = format!("env:{}", name.to_ascii_lowercase());
    lower.match_indices(&var).any(|(i, _)| {
        let rest = &line[i + var.len()..];
        // Another variable whose name only starts the same.
        if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            return false;
        }
        let rest = rest.strip_prefix('}').unwrap_or(rest).trim_start();
        let op = ["+", "-", "*", "/", "%", "??"]
            .iter()
            .find_map(|o| rest.strip_prefix(o))
            .unwrap_or(rest);
        op.starts_with('=') || rest.starts_with('`')
    })
}

/// The value of a variable that an `export-esp.ps1` sets, where each line that `espup` writes is
/// `$Env:NAME = "value"` or `$Env:PATH = "dirs;" + $Env:PATH`. The lines run in order, so several
/// can put directories in front of `path`. A line that sets `name` in any other form, or whose
/// string has a `$` or a backtick in it, makes the value unacceptable. Nothing is run.
fn export_value_ps1(text: &str, name: &str, path: &str) -> Option<String> {
    let after = |s: &'_ str, prefix: &str| -> Option<usize> {
        s.get(..prefix.len())?
            .eq_ignore_ascii_case(prefix)
            .then_some(prefix.len())
    };
    let is_path = name.eq_ignore_ascii_case("PATH");
    let mut value: Option<String> = None;
    for line in text.lines().map(str::trim) {
        let Some(rest) = after(line, "$Env:")
            .and_then(|n| after(&line[n..], name).map(|m| line[n + m..].trim_start()))
            .and_then(|r| r.strip_prefix('='))
        else {
            // Another line, unless it sets the variable in a form that is not understood: the value
            // found so far would not be the one PowerShell ends with.
            if assigns_env_ps1(line, name) {
                return None;
            }
            continue;
        };
        let (inner, tail) = rest.trim_start().strip_prefix('"')?.split_once('"')?;
        if inner.contains(['$', '`']) || inner.contains(char::is_control) {
            return None;
        }
        let tail = tail.trim();
        if tail.is_empty() {
            value = Some(inner.to_owned());
        } else {
            let added = tail.strip_prefix('+')?.trim();
            if !is_path || !added.eq_ignore_ascii_case("$Env:PATH") || !inner.ends_with(';') {
                return None;
            }
            let old = value.as_deref().unwrap_or(path);
            value = Some(format!("{inner}{old}"));
        }
    }
    value.filter(|v| !v.is_empty())
}

/// The language of the file `espup` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Each system uses one of them; both are tested everywhere.
pub enum ExportFormat {
    /// `export-esp.sh`.
    Sh,
    /// `export-esp.ps1`, on Windows.
    Ps1,
}

impl ExportFormat {
    /// The value `text` gives the variable `name`, read strictly and without running anything.
    fn value(self, text: &str, name: &str, path: &str, home: &str) -> Option<String> {
        match self {
            ExportFormat::Sh => export_value(text, name, path, home),
            ExportFormat::Ps1 => export_value_ps1(text, name, path),
        }
    }
}

/// A `PATH` without its empty and relative entries, which would make the current directory a
/// place to look for tools.
fn clean_path(path: &str) -> String {
    let dirs: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|p| p.is_absolute())
        .collect();
    std::env::join_paths(dirs)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether some directory of `path` holds the file `name`.
fn on_path(path: &str, name: &str) -> bool {
    std::env::split_paths(path).any(|d| d.join(name).is_file())
}

/// The environment `fw-esp` builds with: the caller's, if it already finds the Xtensa compiler
/// and has `LIBCLANG_PATH` (after `source ~/export-esp.sh`), else what `export-esp.sh` sets.
///
/// # Errors
///
/// Neither has the toolchain: the message says to install espup.
pub fn esp_env(
    path: &str,
    libclang: Option<&str>,
    home: &str,
    export: Option<&str>,
) -> Result<Vec<(String, String)>> {
    if on_path(path, &platform::exe_name(ESP_GCC)) && libclang.is_some_and(|l| !l.is_empty()) {
        return Ok(Vec::new());
    }
    let path = clean_path(path);
    let from_file = |name| export.and_then(|t| platform::EXPORT_FORMAT.value(t, name, &path, home));
    let (Some(new_path), Some(lib)) = (from_file("PATH"), from_file("LIBCLANG_PATH")) else {
        return Err(Error::from(format!(
            "the Espressif toolchain is not set up: {ESP_HELP}"
        )));
    };
    let new_path = clean_path(&new_path);
    if !Path::new(&lib).is_absolute() || !on_path(&new_path, &platform::exe_name(ESP_GCC)) {
        return Err(Error::from(format!(
            "{ESP_GCC} is not in the PATH that {} sets: {ESP_HELP}",
            platform::EXPORT_FILE
        )));
    }
    Ok(vec![
        ("PATH".to_owned(), new_path),
        ("LIBCLANG_PATH".to_owned(), lib),
    ])
}

/// Reads `~/export-esp.sh` (on Windows `export-esp.ps1`). `None` if there is none. The file must
/// be a regular file (not a symlink) of the current user that group and others cannot write: a
/// script that sets the `PATH` of the build is as good as running it.
fn read_export(home: &str) -> Result<Option<String>> {
    use std::io::Read;
    let path = Path::new(home).join(platform::EXPORT_FILE);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::from(format!("{}: {e}", path.display()))),
    };
    let mut text = String::new();
    platform::open_export_file(&path, &meta)?
        .take(EXPORT_MAX)
        .read_to_string(&mut text)
        .map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
    Ok(Some(text))
}

impl EspTools {
    /// Checks the toolchain of `fw-esp` and `espflash`, and finds the environment.
    ///
    /// # Errors
    ///
    /// The Espressif toolchain is missing or not Rust 1.97, or `espflash` is missing.
    pub fn locate(root: &Path) -> Result<EspTools> {
        let fw = root.join("fw-esp");
        if !fw.is_dir() {
            return Err(Error::from(format!("{} not found", fw.display())));
        }
        let home = platform::home_dir()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_default();
        let export = read_export(&home)?;
        let env = esp_env(
            &platform::build_path()
                .or_else(|| std::env::var_os("PATH"))
                .and_then(|p| p.into_string().ok())
                .unwrap_or_default(),
            std::env::var("LIBCLANG_PATH").ok().as_deref(),
            &home,
            export.as_deref(),
        )?;
        let tools = EspTools {
            out: fw.join("out"),
            fw,
            env,
            ota_pubkey: crate::ota::pubkey_from_env()?,
        };
        let vv = capture(tools.command("rustc").arg("-vV")).map_err(|e| {
            Error::from(format!(
                "no `esp` Rust toolchain in fw-esp ({e}): {ESP_HELP}"
            ))
        })?;
        if !esp_rustc_ok(&vv) {
            return Err(Error::from(format!(
                "fw-esp needs the Espressif Rust {ESP_RUSTC_RELEASE}x toolchain, rustc there says:\n{}\n{ESP_HELP}",
                vv.lines().take(3).collect::<Vec<_>>().join("\n")
            )));
        }
        capture(Command::new("espflash").arg("--version"))
            .map_err(|e| Error::from(format!("{e}; install it with `cargo install espflash`")))?;
        Ok(tools)
    }

    /// The checked OTA public key the images are built with; `None` for dev images.
    pub fn ota_pubkey(&self) -> Option<&str> {
        self.ota_pubkey.as_deref()
    }

    /// A command that runs in `fw-esp` under its toolchain, with the Espressif environment and
    /// the checked OTA public key (an empty `EM_OTA_PUBKEY` is removed, not passed on).
    fn command(&self, program: &str) -> Command {
        let mut c = fw_command_with_env(program, &self.fw);
        c.envs(self.env.iter().map(|(k, v)| (k, v)));
        match &self.ota_pubkey {
            Some(k) => c.env(crate::ota::PUBKEY_ENV, k),
            None => c.env_remove(crate::ota::PUBKEY_ENV),
        };
        c
    }
}

/// Whether the ELF holds the text of the `fault-test` bench feature of `fw-esp`.
pub fn elf_has_fault_test(elf: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"fault test";
    elf.windows(NEEDLE.len()).any(|w| w == NEEDLE)
}

/// The partition table CSV of an ESP32-S3 board in `fw-esp`.
pub fn partition_csv(fw: &Path, board: Board) -> Result<PathBuf> {
    let name = match board {
        Board::XiaoEsp32s3 => "xiao_esp32s3.csv",
        Board::Rak3112 | Board::HeltecV4 | Board::HeltecV4R8 => "rak3112.csv",
        // ZephCore's V3 map: the bond store and /lfs at the top of its 8 MB flash.
        Board::HeltecV3 => "heltec_v3.csv",
        Board::LilygoTdeck => "lilygo_tdeck.csv",
        // The RAK3112's 16 MB map.
        Board::LilygoTbeam1w | Board::StationG2 => "rak3112.csv",
        // The Heltec V3's 8 MB map.
        Board::LilygoTbeamSupreme => "heltec_v3.csv",
        b => return Err(Error::from(format!("{b} is not an ESP32-S3 board"))),
    };
    let p = fw.join("partitions").join(name);
    if p.is_file() {
        Ok(p)
    } else {
        Err(Error::from(format!("{} not found", p.display())))
    }
}

/// The ELF `cargo` builds for `img` in `fw-esp`.
pub fn esp_elf_path(fw: &Path, img: &Image) -> PathBuf {
    fw.join("target")
        .join(img.chip.target_dir())
        .join("release")
        .join(img.bin)
}

/// The Cargo features of an ESP32-S3 build: those of the table, and the bench feature asked for.
fn esp_features(img: &Image, opts: &Options) -> Vec<&'static str> {
    // The update bench reads its log on the console: it keeps every record, as with VERBOSE=1
    // (a plain companion compiles them out with `quiet-logs`).
    let mut feats = features(img, false, opts.verbose || opts.ota_bench || opts.lua_bench);
    if opts.settings_probe {
        feats.push("settings-probe");
    }
    if opts.ota_bench {
        // Its console presses keys, which must not answer an app that asks to send a message:
        // `fw-esp` refuses to build the two together.
        feats.retain(|f| *f != Feature::LuaApps.name());
        feats.push("ota-bench");
    }
    if opts.lua_bench {
        feats.push("lua-bench");
    }
    if opts.ext_probe {
        feats.push("ext-probe");
    }
    feats
}

/// Builds one ESP32-S3 image: cargo in `fw-esp`, the main stack gate, then `espflash save-image`
/// for the app image (size gate) and the merged image. The ELF load range and free RAM gates of
/// the nRF images do not apply: the heap is sized in the firmware and logged at boot.
pub fn build_esp(tools: &EspTools, img: &Image, opts: &Options) -> Result<Built> {
    let chip = img.chip;
    let mut stem = img.stem(false);
    if opts.settings_probe {
        if img.board != Board::LilygoTdeck || img.role != Role::Companion {
            return Err(Error::from(format!(
                "--settings-probe only exists for the LilyGo T-Deck companion image, not {}",
                img.bin
            )));
        }
        stem.push_str(SETTINGS_PROBE_SUFFIX);
        println!("    {SETTINGS_PROBE_WARNING}");
    }
    if opts.ota_bench {
        if img.board != Board::LilygoTdeck || img.role != Role::Companion || opts.settings_probe {
            return Err(Error::from(format!(
                "--ota-bench only exists for the LilyGo T-Deck companion image, alone, not {}",
                img.bin
            )));
        }
        stem.push_str(OTA_BENCH_SUFFIX);
        println!("    {OTA_BENCH_WARNING}");
    }
    if opts.lua_bench {
        if img.board != Board::LilygoTdeck
            || img.role != Role::Companion
            || opts.settings_probe
            || opts.ota_bench
        {
            return Err(Error::from(format!(
                "--lua-bench only exists for the LilyGo T-Deck companion image, alone, not {}",
                img.bin
            )));
        }
        stem.push_str(LUA_BENCH_SUFFIX);
        println!("    {LUA_BENCH_WARNING}");
    }
    if opts.ext_probe {
        name_ext_probe(img, &mut stem)?;
    }
    println!("==> {stem} (ESP32-S3, base {:#x})", img.base);
    let feats = esp_features(img, opts);
    let mut cargo = tools.command("cargo");
    cargo.args([
        "build",
        "--locked",
        "--release",
        "--bin",
        img.bin,
        "--no-default-features",
        "--features",
        &feats.join(","),
    ]);
    if feats.contains(&Feature::LuaApps.name()) {
        cargo.env(STACK_CHECK_ENV, "true");
    }
    run(&mut cargo)?;

    let elf_path = esp_elf_path(&tools.fw, img);
    if !elf_path.is_file() {
        return Err(Error::from(format!("{} was not built", elf_path.display())));
    }
    let elf_bytes = std::fs::read(&elf_path)?;
    if elf_has_fault_test(&elf_bytes) {
        return Err(Error::from(format!(
            "FAIL: {} contains the string \"fault test\": a bench-only image (feature \
             fault-test makes every boot panic); no files were produced",
            elf_path.display()
        )));
    }
    check_esp_stack(img, &elf_bytes)?;
    let csv = partition_csv(&tools.fw, img.board)?;
    let size =
        crate::backup::esp32s3::espflash::flash_size_arg(crate::backup::layout::layout(img.board))?;
    std::fs::create_dir_all(&tools.out)?;
    let out = |name: String| tools.out.join(name);
    let save = |dest: PathBuf, merge: bool| -> Result<()> {
        let mut c = Command::new("espflash");
        c.env_remove(crate::ota::SIGNING_KEY_ENV);
        c.args(["save-image", "--chip", "esp32s3", "--flash-size", size])
            .arg("--partition-table")
            .arg(&csv);
        if merge {
            c.arg("--merge");
        }
        c.arg(&elf_path).arg(dest);
        run(&mut c)
    };
    let bin = out(format!("{stem}.bin"));
    save(bin.clone(), false)?;
    crate::appdesc::check(&std::fs::read(&bin)?, img.board, img.role)?;
    let used = u32::try_from(std::fs::metadata(&bin)?.len())
        .map_err(|_| Error::from(format!("{} is too large", bin.display())))?;
    let target = kib_bytes("--target-kib", esp_target_kib(img, opts))?;
    let fail = match opts.fail_kib {
        Some(k) => kib_bytes("--fail-kib", k)?,
        None => img.fail_bytes(),
    };
    // The image's slot: the chip's window, or the board's own larger limit (the T-Deck).
    let region = img.fail_bytes().max(chip.limit() - img.base);
    let mut warned = false;
    print!(
        "    flash: {used} bytes ({} KiB) of {region} ({} KiB free)",
        kib(used),
        kib(region.saturating_sub(used))
    );
    if target > 0 {
        print!(", target {} KiB", kib(target));
    }
    println!();
    match flash_gate(used, target, fail) {
        Gate::Fail => {
            return Err(Error::from(format!(
                "FAIL: image is larger than {} KiB",
                kib(fail)
            )));
        }
        Gate::Warn => {
            eprintln!("    WARN: image is over its {} KiB target", kib(target));
            warned = true;
        }
        Gate::Ok => {}
    }
    save(out(format!("{stem}-merged.bin")), true)?;
    crate::ota::write_for_image(img, &stem, &tools.out)?;
    // Last: `flash` takes the ELF, so it must not be there before the checks have passed.
    publish(&elf_path, &out(format!("{stem}.elf")))?;
    Ok(Built { warned, row: None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{self, Board};

    #[test]
    fn publish_replaces_the_file_and_leaves_no_part() {
        let d = std::env::temp_dir().join(format!("xtask-publish-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (src, dest) = (d.join("a"), d.join("b.elf"));
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dest, b"older").unwrap();
        publish(&src, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2);
        // A failed copy leaves the old file.
        assert!(publish(&d.join("missing"), &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_wipe_uf2_is_published_under_a_telling_name() {
        let names: Vec<_> = table::IMAGES.iter().filter_map(wipe_uf2_name).collect();
        assert_eq!(
            names,
            [
                "xiao_nrf52840_WIPE-identity-and-contacts.uf2",
                "heltec_t1_WIPE-identity-and-contacts.uf2",
                "rak3401_1w_WIPE-identity-and-contacts.uf2",
                "rak4631_WIPE-identity-and-contacts.uf2",
                "heltec_t096_WIPE-identity-and-contacts.uf2",
                "seeed_t1000e_WIPE-identity-and-contacts.uf2",
                "seeed_sensecap_solar_WIPE-identity-and-contacts.uf2",
                "heltec_t114_WIPE-identity-and-contacts.uf2",
                "seeed_wio_tracker_l1_WIPE-identity-and-contacts.uf2",
                "rak_wismesh_tag_WIPE-identity-and-contacts.uf2",
                "elecrow_thinknode_m3_WIPE-identity-and-contacts.uf2",
                "elecrow_thinknode_m1_WIPE-identity-and-contacts.uf2",
                "lilygo_techo_lite_WIPE-identity-and-contacts.uf2",
                "lilygo_techo_WIPE-identity-and-contacts.uf2",
            ]
        );
        let maint = table::find(Board::Xiao, Role::Maint).unwrap();
        assert_eq!(wipe_uf2_name(maint), None);
    }

    #[test]
    fn flash_gate_thresholds() {
        assert_eq!(flash_gate(100, 100, 200), Gate::Ok);
        assert_eq!(flash_gate(101, 100, 200), Gate::Warn);
        assert_eq!(flash_gate(200, 100, 200), Gate::Warn);
        assert_eq!(flash_gate(201, 100, 200), Gate::Fail);
        assert_eq!(flash_gate(201, 0, 200), Gate::Fail);
        assert_eq!(flash_gate(150, 0, 200), Gate::Ok);
        assert_eq!(flash_gate(1, 0, 0), Gate::Fail);
    }

    #[test]
    fn size_flags_must_fit_in_32_bits() {
        assert_eq!(kib_bytes("--fail-kib", 640).unwrap(), 640 * 1024);
        assert_eq!(
            kib_bytes("--fail-kib", u32::MAX / KIB).unwrap(),
            u32::MAX - 1023
        );
        let err = kib_bytes("--target-kib", u32::MAX / KIB + 1)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--target-kib") && err.contains("too large"),
            "{err}"
        );
    }

    #[test]
    fn ram_gate() {
        assert!(ram_short(15 * KIB, 16 * KIB));
        assert!(!ram_short(16 * KIB, 16 * KIB));
        assert!(!ram_short(0, 0));
    }

    #[test]
    fn an_esp_image_with_too_little_main_stack_fails() {
        let check = |board, role, stack: u32| {
            let elf = elf::with_sections(&[
                (".bss", 0x3FC9_DA40, 0x36CCE),
                (".stack", 0x3FCD_B700 - stack, stack),
            ]);
            check_esp_stack(table::find(board, role).unwrap(), &elf).map_err(|e| e.to_string())
        };
        for board in [
            Board::HeltecV3,
            Board::HeltecV4,
            Board::LilygoTbeamSupreme,
            Board::XiaoEsp32s3,
        ] {
            check(board, Role::Companion, 40 * KIB).unwrap();
            let e = check(board, Role::Companion, 40 * KIB - 4).unwrap_err();
            assert!(e.contains("FAIL") && e.contains("40956"), "{e}");
        }
        // The Heltec V3 companion as it was, with 16 KiB more heap.
        assert!(check(Board::HeltecV3, Role::Companion, 28_656).is_err());
        // The smallest stack of the other roles, and just below their limit.
        check(Board::LilygoTbeam1w, Role::RoomServerUplink, 35_776).unwrap();
        check(Board::HeltecV3, Role::Observer, 32 * KIB).unwrap();
        assert!(check(Board::HeltecV3, Role::Observer, 32 * KIB - 4).is_err());
    }

    #[test]
    fn an_elf_that_does_not_show_its_stack_fails() {
        let v3 = table::find(Board::HeltecV3, Role::Companion).unwrap();
        let elf = elf::with_sections(&[(".bss", 0x3FC9_DA40, 4)]);
        for e in [elf.as_slice(), b""] {
            let e = check_esp_stack(v3, e).unwrap_err().to_string();
            assert!(e.contains("does not show"), "{e}");
        }
        let xiao = table::find(Board::Xiao, Role::Companion).unwrap();
        assert!(check_stack(xiao, false, None).is_err());
    }

    #[test]
    fn an_nrf_main_stack_must_be_the_table_s() {
        let check = |board, role, dev, stack| {
            check_stack(table::find(board, role).unwrap(), dev, Some(stack)).is_ok()
        };
        assert!(check(Board::Xiao, Role::Companion, false, 32 * KIB));
        assert!(!check(Board::Xiao, Role::Companion, false, 24 * KIB));
        assert!(!check(Board::Xiao, Role::Companion, false, 33 * KIB));
        assert!(check(Board::Xiao, Role::Repeater, false, 24 * KIB));
        assert!(check(Board::Xiao54, Role::Companion, false, 27 * KIB));
        assert!(check(Board::Xiao54, Role::Companion, true, 25 * KIB));
        assert!(!check(Board::Xiao54, Role::Companion, true, 27 * KIB));
    }

    fn feats(board: Board, role: Role, dev: bool, verbose: bool) -> String {
        features(table::find(board, role).unwrap(), dev, verbose).join(",")
    }

    #[test]
    fn feature_sets_per_role() {
        assert_eq!(
            feats(Board::Rak3401, Role::Companion, false, false),
            "nrf52840,quiet-logs"
        );
        assert_eq!(
            feats(Board::Xiao, Role::Repeater, false, false),
            "nrf52840,qspi,low-battery,stack-logs,info-logs"
        );
        assert_eq!(
            feats(Board::Rak3401, Role::RepeaterBridgeRs232, false, false),
            "nrf52840,rs232-bridge,low-battery,stack-logs,info-logs"
        );
        assert_eq!(
            feats(Board::HeltecT1, Role::Companion, false, false),
            "nrf52840,display,gps,quiet-logs"
        );
        assert_eq!(
            feats(Board::Xiao, Role::Bringup, false, false),
            "nrf52840,qspi,stack-logs"
        );
        assert_eq!(
            feats(Board::HeltecT1, Role::P256Selftest, false, false),
            "nrf52840,p256-selftest,stack-logs"
        );
        assert_eq!(
            feats(Board::Rak3401, Role::Companion, false, true),
            "nrf52840,verbose-logs,stack-logs"
        );
    }

    #[test]
    fn seeed_t1000e_images_carry_the_lr1110_driver_and_gps() {
        assert_eq!(
            feats(Board::SeeedT1000e, Role::Companion, false, false),
            "nrf52840,lr1110,gps,quiet-logs"
        );
        assert_eq!(
            feats(Board::SeeedT1000e, Role::Repeater, false, false),
            "nrf52840,lr1110,gps,low-battery,stack-logs,info-logs"
        );
        // The tool images take no extra feature.
        assert_eq!(
            feats(Board::SeeedT1000e, Role::Maint, false, false),
            "nrf52840,quiet-logs"
        );
        assert_eq!(
            feats(Board::SeeedT1000e, Role::Wipe, false, false),
            "nrf52840,quiet-logs"
        );
    }

    #[test]
    fn seeed_sensecap_solar_images_carry_the_external_flash_and_gps() {
        assert_eq!(
            feats(Board::SeeedSensecapSolar, Role::Companion, false, false),
            "nrf52840,qspi,gps,quiet-logs"
        );
        assert_eq!(
            feats(Board::SeeedSensecapSolar, Role::Repeater, false, false),
            "nrf52840,qspi,gps,low-battery,stack-logs,info-logs"
        );
        // KISS and the tool images: the external flash only, as on the XIAO.
        for role in [Role::Kiss, Role::Maint, Role::Wipe] {
            assert_eq!(
                feats(Board::SeeedSensecapSolar, role, false, false),
                feats(Board::Xiao, role, false, false),
                "{role}"
            );
        }
    }

    #[test]
    fn heltec_t114_images_carry_gps_and_no_display() {
        assert_eq!(
            feats(Board::HeltecT114, Role::Companion, false, false),
            "nrf52840,gps,quiet-logs"
        );
        assert_eq!(
            feats(Board::HeltecT114, Role::Sensor, false, false),
            feats(Board::HeltecT1, Role::Sensor, false, false)
        );
        // KISS and the tool images take no extra feature, as on the T1.
        for role in [Role::Kiss, Role::Maint, Role::Wipe] {
            assert_eq!(
                feats(Board::HeltecT114, role, false, false),
                feats(Board::HeltecT1, role, false, false),
                "{role}"
            );
        }
    }

    #[test]
    fn wio_tracker_l1_images_carry_the_flash_env_sensors_and_gps() {
        assert_eq!(
            feats(Board::SeeedWioTrackerL1, Role::Companion, false, false),
            "nrf52840,qspi,gps,env-sensors,quiet-logs"
        );
        assert_eq!(
            feats(Board::SeeedWioTrackerL1, Role::Sensor, false, false),
            "nrf52840,qspi,gps,env-sensors,low-battery,stack-logs,info-logs"
        );
        // KISS has no GPS.
        assert_eq!(
            feats(Board::SeeedWioTrackerL1, Role::Kiss, false, false),
            "nrf52840,qspi,env-sensors,stack-logs,info-logs"
        );
        for role in [Role::Maint, Role::Wipe] {
            assert_eq!(
                feats(Board::SeeedWioTrackerL1, role, false, false),
                feats(Board::Xiao, role, false, false),
                "{role}"
            );
        }
    }

    #[test]
    fn thinknode_m3_images_carry_the_lr1110_driver_and_gps() {
        for role in [Role::Companion, Role::Repeater, Role::Maint, Role::Wipe] {
            assert_eq!(
                feats(Board::ElecrowThinkNodeM3, role, false, false),
                feats(Board::SeeedT1000e, role, false, false),
                "{role}"
            );
        }
        for role in [Role::RoomServer, Role::Sensor] {
            assert_eq!(
                feats(Board::ElecrowThinkNodeM3, role, false, false),
                "nrf52840,lr1110,gps,low-battery,stack-logs,info-logs",
                "{role}"
            );
        }
        // KISS has no GPS.
        assert_eq!(
            feats(Board::ElecrowThinkNodeM3, Role::Kiss, false, false),
            "nrf52840,lr1110,stack-logs,info-logs"
        );
    }

    #[test]
    fn thinknode_m1_and_techo_lite_images_carry_their_own_screen() {
        for role in [
            Role::Companion,
            Role::Repeater,
            Role::RoomServer,
            Role::Kiss,
            Role::Wipe,
        ] {
            assert_eq!(
                feats(Board::ElecrowThinkNodeM1, role, false, false),
                feats(Board::Techo, role, false, false),
                "{role}"
            );
        }
        let lite = feats(Board::LilygoTechoLite, Role::Companion, false, false);
        for f in ["display", "epd", "epd-192x176", "gps"] {
            assert!(lite.split(',').any(|g| g == f), "{f}: {lite}");
        }
        assert!(!lite.contains("qspi"), "{lite}");
        assert_eq!(
            feats(Board::LilygoTechoLite, Role::Sensor, false, false),
            "nrf52840,gps,low-battery,stack-logs,info-logs"
        );
        assert_eq!(
            feats(Board::LilygoTechoLite, Role::Kiss, false, false),
            "nrf52840,stack-logs,info-logs"
        );
    }

    #[test]
    fn wismesh_tag_images_carry_gps_only() {
        for role in [
            Role::Companion,
            Role::Repeater,
            Role::RoomServer,
            Role::Sensor,
            Role::Kiss,
            Role::Maint,
            Role::Wipe,
        ] {
            assert_eq!(
                feats(Board::RakWismeshTag, role, false, false),
                feats(Board::HeltecT114, role, false, false),
                "{role}"
            );
        }
    }

    #[test]
    fn rak4631_images_carry_env_sensors() {
        assert_eq!(
            feats(Board::Rak4631, Role::Companion, false, false),
            "nrf52840,env-sensors,quiet-logs"
        );
        assert_eq!(
            feats(Board::Rak4631, Role::Repeater, false, false),
            "nrf52840,env-sensors,low-battery,stack-logs,info-logs"
        );
        // The tool images take no extra feature.
        assert_eq!(
            feats(Board::Rak4631, Role::Maint, false, false),
            feats(Board::Rak3401, Role::Maint, false, false)
        );
        assert_eq!(
            feats(Board::Rak4631, Role::Wipe, false, false),
            feats(Board::Rak3401, Role::Wipe, false, false)
        );
    }

    #[test]
    fn nrf54_dev_features() {
        assert_eq!(
            feats(Board::Xiao54, Role::Kiss, false, false),
            "nrf54l15,stack-logs,info-logs"
        );
        assert_eq!(
            feats(Board::Xiao54, Role::Companion, true, false),
            "nrf54l15,verbose-logs,stack-logs,uart-companion,debug-awake,rtt,hang-test"
        );
        assert_eq!(
            feats(Board::Xiao54, Role::Bringup, false, false),
            "nrf54l15,stack-logs,uart-companion,debug-awake,rtt,hang-test"
        );
    }

    #[test]
    fn the_lr2021_carrier_adds_its_driver_feature() {
        assert_eq!(
            feats(Board::Xiao54Lr2021, Role::Repeater, false, false),
            "nrf54l15,lr2021,low-battery,stack-logs,info-logs"
        );
        let dev = feats(Board::Xiao54Lr2021, Role::Companion, true, false);
        assert!(dev.starts_with("nrf54l15,lr2021,"), "{dev}");
    }

    const EXPORT: &str = "# espup\n\
        export LIBCLANG_PATH=\"/h/.rustup/toolchains/esp/clang/lib\"\n\
        export PATH=\"/h/.rustup/toolchains/esp/xtensa-esp-elf/bin:$PATH\"\n";

    fn gcc_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-esp-env-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(platform::exe_name(ESP_GCC)), b"").unwrap();
        d
    }

    #[test]
    fn the_esp_rustc_must_be_1_97() {
        assert!(esp_rustc_ok(
            "rustc 1.97.0-nightly\nhost: x\nrelease: 1.97.0-nightly\n"
        ));
        assert!(esp_rustc_ok("release: 1.97.1\n"));
        assert!(!esp_rustc_ok("release: 1.98.0-nightly\n"));
        assert!(!esp_rustc_ok("release: 1.9.0\n"));
        assert!(!esp_rustc_ok(
            "release: 1.9.0
"
        ));
        assert!(!esp_rustc_ok("host: x86_64\n"));
        assert!(!esp_rustc_ok(""));
    }

    #[test]
    fn export_files_are_read_without_running_anything() {
        let v = |n| export_value(EXPORT, n, "/usr/bin", "/h");
        assert_eq!(
            v("LIBCLANG_PATH").as_deref(),
            Some("/h/.rustup/toolchains/esp/clang/lib")
        );
        assert_eq!(
            v("PATH").as_deref(),
            Some("/h/.rustup/toolchains/esp/xtensa-esp-elf/bin:/usr/bin")
        );
        assert_eq!(v("OTHER"), None);
        // A name that only starts like the one asked for is not it.
        assert_eq!(export_value("export PATHS=\"x\"\n", "PATH", "", ""), None);
        assert_eq!(
            export_value("export PATH=\"$HOME/bin:${PATH}\"", "PATH", "/p", "/h").as_deref(),
            Some("/h/bin:/p")
        );
        // No command substitution.
        assert_eq!(
            export_value("export PATH=\"$(rm -rf x):$PATH\"", "PATH", "", ""),
            None
        );
        assert_eq!(export_value("export PATH=`id`", "PATH", "", ""), None);
        // The last assignment wins, as in a shell.
        assert_eq!(
            export_value("export A=\"1\"\nexport A=\"2\"\n", "A", "", "").as_deref(),
            Some("2")
        );
    }

    #[test]
    fn powershell_export_files_are_read_without_running_anything() {
        // What `espup` writes: each PATH line puts its directory in front of the ones before.
        let text = "$Env:LIBCLANG_PATH = \"C:\\esp\\bin\\libclang.dll\"\r\n\
             $Env:PATH = \"C:\\esp\\bin;\" + $Env:PATH\r\n\
             $Env:PATH = \"C:\\gcc\\bin;\" + $Env:PATH\r\n";
        let v = |text: &str, n: &str| export_value_ps1(text, n, r"C:\Windows");
        assert_eq!(
            v(text, "LIBCLANG_PATH").as_deref(),
            Some(r"C:\esp\bin\libclang.dll")
        );
        assert_eq!(
            v(text, "PATH").as_deref(),
            Some(r"C:\gcc\bin;C:\esp\bin;C:\Windows")
        );
        assert_eq!(v(text, "CLANG_PATH"), None);
        // Names have no letter case here, and one that only starts like the one asked for is not
        // it.
        assert_eq!(v("$env:path = \"C:\\x\"", "PATH").as_deref(), Some(r"C:\x"));
        assert_eq!(v("$Env:PATHS = \"C:\\x\"", "PATH"), None);
        for bad in [
            "",
            "PATH = \"C:\\x\"",
            "$Env:PATH = C:\\x",
            "$Env:PATH = 'C:\\x'",
            "$Env:PATH = \"\"",
            "$Env:PATH = \"C:\\x",
            "$Env:PATH = \"C:\\x\"; calc",
            "$Env:PATH = \"C:\\x;\" + $Env:PATH; calc",
            "$Env:PATH = \"C:\\x;\" + $Env:OTHER",
            "$Env:PATH = \"C:\\x\" + $Env:PATH",
            "$Env:PATH = \"$(calc);\" + $Env:PATH",
            "$Env:PATH = \"$Env:TEMP;\" + $Env:PATH",
            "$Env:PATH = \"C:\\x`n;\" + $Env:PATH",
            "$Env:PATH += \";C:\\x\"",
            // One bad line spoils the good one before it.
            "$Env:PATH = \"C:\\x\"\n$Env:PATH = \"$x\"",
        ] {
            assert_eq!(v(bad, "PATH"), None, "{bad}");
        }
        // Nor does one keep its value when a later line sets it in a way that is not understood.
        let good = "$Env:PATH = \"C:\\x;\" + $Env:PATH";
        for bad in [
            "$Env:PATH += \";C:\\y\"",
            "$env:path+=\";C:\\y\"",
            "$Env:PATH ??= \"C:\\y\"",
            "${Env:PATH} = \"C:\\y\"",
            "$x = 1; $Env:PATH = \"C:\\y\"",
            "if ($x) { $Env:PATH = \"C:\\y\" }",
            "$Env:PATH `\n= \"C:\\y\"",
        ] {
            for text in [format!("{good}\n{bad}"), format!("{bad}\n{good}")] {
                assert_eq!(v(&text, "PATH"), None, "{text}");
            }
        }
        // Lines that do not set it are ignored.
        for other in [
            "# $Env:PATH += \"C:\\y\"",
            "$Env:PATHEXT += \";.PY\"",
            "$Env:LIBCLANG_PATH += \"x\"",
            "Write-Host $Env:PATH",
            "$old = $Env:PATH",
            "$Env:OTHER = $Env:PATH",
            "\u{e9} $Env:PATH",
        ] {
            assert_eq!(
                v(&format!("{good}\n{other}"), "PATH").as_deref(),
                Some(r"C:\x;C:\Windows"),
                "{other}"
            );
        }
        // Only PATH is added to.
        assert_eq!(v("$Env:A = \"x;\" + $Env:PATH", "A"), None);
    }

    #[cfg(windows)]
    #[test]
    fn the_powershell_export_file_stands_in_for_a_caller_that_did_not_run_it() {
        let d = gcc_dir("ps1");
        let text = format!(
            "$Env:LIBCLANG_PATH = \"C:\\c\\libclang.dll\"\r\n\
             $Env:PATH = \"rel;{};\" + $Env:PATH\r\n",
            d.display()
        );
        let path = r".;C:\Windows;";
        let env = esp_env(path, None, "", Some(&text)).unwrap();
        // Relative and empty entries are dropped.
        let want = format!(r"{};C:\Windows", d.display());
        assert_eq!(env[0], ("PATH".to_owned(), want));
        assert_eq!(env[1].1, r"C:\c\libclang.dll");
        // No file, one without the compiler, and a relative libclang are clear failures.
        for bad in [
            None,
            Some("$Env:PATH = \"C:\\none\"\n$Env:LIBCLANG_PATH = \"C:\\c\"".to_owned()),
            Some(text.replace(r"C:\c\", "")),
        ] {
            let e = esp_env(path, None, "", bad.as_deref()).unwrap_err();
            assert!(e.to_string().contains("espup install"), "{e}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_caller_environment_is_used_when_it_has_the_toolchain() {
        let d = gcc_dir("have");
        let path = d.to_str().unwrap();
        assert_eq!(esp_env(path, Some("/clang"), "/h", None).unwrap(), []);
        // Without LIBCLANG_PATH the export file is needed.
        let e = esp_env(path, None, "/h", None).unwrap_err().to_string();
        assert!(
            e.contains("espup install") && e.contains(platform::EXPORT_FILE),
            "{e}"
        );
        let e = esp_env(path, Some(""), "/h", None).unwrap_err().to_string();
        assert!(e.contains("espup install"), "{e}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn the_export_file_stands_in_for_a_caller_that_did_not_source_it() {
        let d = gcc_dir("file");
        let text = format!(
            "export LIBCLANG_PATH=\"/clang\"\nexport PATH=\"{}:$PATH\"\n",
            d.display()
        );
        let env = esp_env("/usr/bin", None, "/h", Some(&text)).unwrap();
        assert_eq!(env[0].0, "PATH");
        assert!(env[0].1.starts_with(d.to_str().unwrap()) && env[0].1.ends_with(":/usr/bin"));
        assert_eq!(env[1], ("LIBCLANG_PATH".to_owned(), "/clang".to_owned()));
        // A file whose PATH has no Xtensa compiler, or no file at all, is a clear failure.
        let e = esp_env("/usr/bin", None, "/h", Some(EXPORT))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("xtensa-esp-elf-gcc") && e.contains("espup"),
            "{e}"
        );
        let e = esp_env("/usr/bin", None, "/h", None)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("not set up") && e.contains("espup install"),
            "{e}"
        );
        let e = esp_env("/usr/bin", None, "/h", Some("# nothing\n"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("not set up"), "{e}");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn no_image_gets_dmg_test_from_the_table() {
        for i in table::IMAGES {
            for dev in [false, true] {
                for verbose in [false, true] {
                    assert!(
                        !features(&i, dev, verbose).contains(&"dmg-test"),
                        "{}",
                        i.bin
                    );
                }
            }
        }
    }

    #[test]
    fn no_image_gets_ext_probe_from_the_table() {
        for i in table::IMAGES {
            for dev in [false, true] {
                for verbose in [false, true] {
                    assert!(
                        !features(&i, dev, verbose).contains(&"ext-probe"),
                        "{}",
                        i.bin
                    );
                }
            }
            assert!(!i.bin.contains("ext-probe") && !i.bin.contains("ext_probe"));
        }
    }

    #[test]
    fn no_image_gets_the_earlier_receive_fix_from_the_table() {
        for i in table::IMAGES {
            for dev in [false, true] {
                for verbose in [false, true] {
                    assert!(
                        !features(&i, dev, verbose).contains(&"rx-fix-8b5"),
                        "{}",
                        i.bin
                    );
                }
            }
        }
        let has = |b, r| has_rx_fix_8b5(table::find(b, r).unwrap());
        assert!(has(Board::Rak4631, Role::Repeater) && has(Board::Techo, Role::Companion));
        assert!(!has(Board::Rak4631, Role::RoomServer));
        assert!(!has(Board::SeeedT1000e, Role::Repeater));
        assert!(!has(Board::XiaoEsp32s3, Role::Repeater));
    }

    #[test]
    fn the_test_extension_is_in_three_repeaters_under_their_own_name() {
        let with: Vec<_> = table::IMAGES.iter().filter(|i| has_ext_probe(i)).collect();
        assert_eq!(
            with.iter().map(|i| i.bin).collect::<Vec<_>>(),
            [
                "xiao_nrf52840_repeater",
                "xiao_nrf54l15_repeater",
                "xiao_esp32s3_repeater"
            ]
        );
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for i in table::IMAGES {
            let mut stem = i.stem(false);
            assert_eq!(name_ext_probe(&i, &mut stem).is_ok(), has_ext_probe(&i));
            assert_eq!(stem.ends_with(EXT_PROBE_SUFFIX), has_ext_probe(&i));
            // The binaries say the same.
            let fw = match i.chip {
                Chip::Esp32s3 => "fw-esp",
                Chip::Nrf52840 | Chip::Nrf54l15 => "fw-nrf",
            };
            let src = root.join(fw).join(format!("src/bin/{}.rs", i.bin));
            let src = std::fs::read_to_string(&src).unwrap();
            assert_eq!(src.contains("ext-probe"), has_ext_probe(&i), "{}", i.bin);
        }
        let esp = table::find(Board::XiaoEsp32s3, Role::Repeater).unwrap();
        let opts = Options {
            ext_probe: true,
            ..Options::default()
        };
        assert_eq!(
            esp_features(esp, &opts).join(","),
            "esp32s3,ota-ap,light-sleep,eco,stack-logs,warn-logs,ext-probe"
        );
        // Its larger target is its own: the stock image keeps the one of the table.
        assert_eq!(
            esp_target_kib(esp, &opts),
            esp.target_kib + EXT_PROBE_ALLOWANCE_KIB
        );
        assert_eq!(esp_target_kib(esp, &Options::default()), esp.target_kib);
    }

    #[test]
    fn a_bench_file_is_known_by_its_name() {
        for (file, word) in [
            ("a/xiao_esp32s3_repeater-ext-probe.elf", "(ext-probe)"),
            ("rak4631_repeater-rx-fix-8b5.uf2", "(rx-fix-8b5)"),
            ("lilygo_tdeck_companion-lua-bench.elf", "(lua-bench)"),
            ("lilygo_tdeck_companion-ota-bench.elf", "(ota-bench)"),
            (
                "lilygo_tdeck_companion-settings-probe.elf",
                "(settings-probe)",
            ),
            ("xiao_nrf52840_companion-dmg-test.elf", "(dmg-test)"),
            (
                "xiao_nrf52840_companion-dmg-test-cryptov2.elf",
                "(crypto-v2)",
            ),
        ] {
            let warning = bench_warning(std::path::Path::new(file)).unwrap();
            assert!(warning.contains(word), "{file}");
        }
        for file in [
            "x-ext-probe/xiao_esp32s3_repeater.elf",
            "a-dev.elf",
            "",
            "/",
        ] {
            assert_eq!(bench_warning(std::path::Path::new(file)), None, "{file}");
        }
    }

    /// `cargo xtask sign` goes by the flavour byte the build script of `fw-esp` puts into an image.
    #[test]
    fn the_esp_build_marks_every_bench_option_as_a_bench_image() {
        let build = include_str!("../../fw-esp/build.rs");
        let from = build.find("const BENCH_FEATURES").unwrap();
        let list = &build[from..from + build[from..].find("];").unwrap()];
        for feature in ["SETTINGS_PROBE", "OTA_BENCH", "LUA_BENCH", "EXT_PROBE"] {
            assert!(list.contains(&format!("\"{feature}\"")), "{feature}");
        }
    }

    #[test]
    fn no_image_gets_crypto_v2_from_the_table() {
        for i in table::IMAGES {
            for dev in [false, true] {
                for verbose in [false, true] {
                    assert!(
                        !features(&i, dev, verbose).contains(&"crypto-v2"),
                        "{}",
                        i.bin
                    );
                }
            }
        }
    }

    #[test]
    fn no_esp_image_gets_a_bench_only_feature() {
        for i in table::IMAGES
            .iter()
            .filter(|i| i.chip == crate::table::Chip::Esp32s3)
        {
            for dev in [false, true] {
                for verbose in [false, true] {
                    let f = features(i, dev, verbose);
                    for bad in [
                        "fault-test",
                        "dev-stats",
                        "dmg-test",
                        "settings-probe",
                        "ota-bench",
                        "lua-bench",
                        "ext-probe",
                    ] {
                        assert!(
                            !f.contains(&bad),
                            "{} (dev {dev}, verbose {verbose}): {f:?}",
                            i.bin
                        );
                    }
                }
            }
        }
        assert!(elf_has_fault_test(b"\x7fELF..fault test: panic..."));
        assert!(!elf_has_fault_test(b"\x7fELF..fault-test.."));
        assert!(!elf_has_fault_test(b""));
    }

    /// Card apps are in the T-Deck's companion, with and without the test console of the Lua bench,
    /// and not in the update bench image, whose console presses keys.
    #[test]
    fn lua_apps_are_in_the_tdeck_companion_but_not_in_its_update_bench() {
        let img = table::find(Board::LilygoTdeck, Role::Companion).unwrap();
        let plain = Options::default();
        assert_eq!(
            esp_features(img, &plain).join(","),
            "esp32s3,tdeck-ui,handheld-hotspot,lua-apps,quiet-logs"
        );
        let lua = Options {
            lua_bench: true,
            ..Options::default()
        };
        assert_eq!(
            esp_features(img, &lua).join(","),
            "esp32s3,tdeck-ui,handheld-hotspot,lua-apps,verbose-logs,stack-logs,lua-bench"
        );
        let ota = Options {
            ota_bench: true,
            ..Options::default()
        };
        assert_eq!(
            esp_features(img, &ota).join(","),
            "esp32s3,tdeck-ui,handheld-hotspot,verbose-logs,stack-logs,ota-bench"
        );
        let probe = Options {
            settings_probe: true,
            ..Options::default()
        };
        assert_eq!(
            esp_features(img, &probe).join(","),
            "esp32s3,tdeck-ui,handheld-hotspot,lua-apps,quiet-logs,settings-probe"
        );
    }

    #[test]
    fn the_low_battery_mode_is_in_the_server_images_only() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for i in table::IMAGES.iter() {
            let f = features(i, false, false);
            let has = |name| f.contains(&name);
            let server = matches!(
                i.role,
                Role::Repeater
                    | Role::RoomServer
                    | Role::RepeaterUplink
                    | Role::RoomServerUplink
                    | Role::RepeaterBridgeRs232
                    | Role::RepeaterBridgeEspnow
                    | Role::Sensor
            );
            assert_eq!(has("low-battery") || has("eco"), server, "{}", i.bin);
            if !server {
                continue;
            }
            // The board's source says whether it reads its battery: a divider, or the power chip.
            let fw = match i.chip {
                Chip::Esp32s3 => "fw-esp",
                Chip::Nrf52840 | Chip::Nrf54l15 => "fw-nrf",
            };
            let dir = root.join(fw).join("src/boards");
            // The board module is the longest one whose name starts the bin's.
            let module = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| {
                    let name = e.unwrap().file_name().into_string().unwrap();
                    Some(name.strip_suffix(".rs")?.to_string())
                })
                .filter(|m| i.bin.starts_with(&format!("{m}_")))
                .max_by_key(String::len)
                .unwrap_or_else(|| panic!("{}: no board module", i.bin));
            let src = std::fs::read_to_string(dir.join(format!("{module}.rs"))).unwrap();
            let reads = src.contains("battery: Some(") || has("axp2101");
            assert_eq!(has("low-battery"), reads, "{}", i.bin);
            assert_eq!(has("eco"), !reads, "{}", i.bin);
        }
    }

    #[test]
    fn esp_features_and_partition_tables() {
        assert_eq!(
            feats(Board::XiaoEsp32s3, Role::Companion, false, false),
            "esp32s3,ota-ap,companion-wifi,quiet-logs"
        );
        assert_eq!(
            feats(Board::XiaoEsp32s3, Role::Repeater, false, false),
            "esp32s3,ota-ap,light-sleep,eco,stack-logs,warn-logs"
        );
        assert_eq!(
            feats(Board::Rak3112, Role::RoomServer, false, false),
            "esp32s3,ota-ap,light-sleep,eco,stack-logs,warn-logs"
        );
        // The uplink images are the plain ones with `wifi` (station and TLS) in place of the
        // hotspot: they update over the station.
        assert_eq!(
            feats(Board::XiaoEsp32s3, Role::RepeaterUplink, false, false),
            "esp32s3,wifi,eco,stack-logs,warn-logs"
        );
        assert_eq!(
            feats(Board::Rak3112, Role::RoomServerUplink, false, false),
            "esp32s3,wifi,eco,stack-logs,warn-logs"
        );
        assert_eq!(
            feats(Board::XiaoEsp32s3, Role::Sensor, false, false),
            "esp32s3,light-sleep,eco,stack-logs,info-logs"
        );
        assert_eq!(
            feats(Board::Rak3112, Role::Sensor, false, false),
            "esp32s3,light-sleep,eco,stack-logs,info-logs"
        );
        // The bridge images are the repeater with a bridge feature (`espnow-bridge` implies
        // `ota-ap`), with the repeater's log set.
        assert_eq!(
            feats(Board::Rak3112, Role::RepeaterBridgeRs232, false, false),
            "esp32s3,ota-ap,rs232-bridge,eco,stack-logs,warn-logs"
        );
        assert_eq!(
            feats(Board::XiaoEsp32s3, Role::RepeaterBridgeEspnow, false, false),
            "esp32s3,espnow-bridge,eco,stack-logs,warn-logs"
        );
        // The KISS modem filters at WARN at run time; the records below are compiled out.
        assert_eq!(
            feats(Board::XiaoEsp32s3, Role::Kiss, false, false),
            "esp32s3,stack-logs,warn-logs"
        );
        assert_eq!(
            feats(Board::Rak3112, Role::Kiss, false, true),
            "esp32s3,verbose-logs,stack-logs"
        );
        // The observer keeps the server log set and adds the network side.
        for b in [Board::XiaoEsp32s3, Board::Rak3112] {
            assert_eq!(
                feats(b, Role::Observer, false, false),
                "esp32s3,wifi,stack-logs,warn-logs"
            );
        }
        // No image takes two log levels, and `warn-logs` never reaches an nRF build.
        for i in table::IMAGES.iter() {
            for verbose in [false, true] {
                let f = features(i, false, verbose);
                let levels = ["quiet-logs", "info-logs", "warn-logs", "verbose-logs"];
                let n = f.iter().filter(|x| levels.contains(x)).count();
                assert!(n <= 1, "{}: {f:?}", i.bin);
                if i.chip != crate::table::Chip::Esp32s3 {
                    assert!(!f.contains(&"warn-logs"), "{}", i.bin);
                }
            }
        }
        let fw = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp");
        if fw.join("partitions").is_dir() {
            for b in [Board::XiaoEsp32s3, Board::Rak3112] {
                assert!(partition_csv(&fw, b).unwrap().is_file());
            }
        }
        assert!(partition_csv(&fw, Board::Xiao).is_err());
        // The Heltec V3 has its own 8 MB table (ZephCore's V3 map), the V4 and V4-R8 the
        // RAK3112's 16 MB table; the six node images of each take the same features as the other
        // boards'.
        if fw.join("partitions").is_dir() {
            for (b, csv) in [
                (Board::HeltecV3, "heltec_v3.csv"),
                (Board::HeltecV4, "rak3112.csv"),
                (Board::HeltecV4R8, "rak3112.csv"),
                (Board::LilygoTbeam1w, "rak3112.csv"),
                (Board::StationG2, "rak3112.csv"),
                (Board::LilygoTbeamSupreme, "heltec_v3.csv"),
            ] {
                let p = partition_csv(&fw, b).unwrap();
                assert_eq!(p.file_name().unwrap(), csv, "{b}");
            }
        }
        assert_eq!(
            feats(Board::HeltecV3, Role::Companion, false, false),
            "esp32s3,ota-ap,quiet-logs"
        );
        assert_eq!(
            feats(Board::HeltecV4R8, Role::Companion, false, false),
            "esp32s3,ota-ap,companion-wifi,quiet-logs"
        );
        // The T-Beam 1W's images carry the PA fan control.
        assert_eq!(
            feats(Board::LilygoTbeam1w, Role::Companion, false, false),
            "esp32s3,pa-fan,ota-ap,companion-wifi,quiet-logs"
        );
        assert_eq!(
            feats(Board::LilygoTbeam1w, Role::Sensor, false, false),
            "esp32s3,pa-fan,light-sleep,low-battery,stack-logs,info-logs"
        );
        assert_eq!(
            feats(Board::HeltecV4, Role::Repeater, false, false),
            "esp32s3,ota-ap,low-battery,stack-logs,warn-logs"
        );
        assert_eq!(
            feats(Board::HeltecV4, Role::Observer, false, false),
            "esp32s3,wifi,stack-logs,warn-logs"
        );
        assert_eq!(
            feats(Board::StationG2, Role::Companion, false, false),
            "esp32s3,external-pa,ota-ap,companion-wifi,quiet-logs"
        );
        assert_eq!(
            feats(Board::LilygoTbeamSupreme, Role::Companion, false, false),
            "esp32s3,axp2101,ota-ap,quiet-logs"
        );
        assert_eq!(
            feats(Board::LilygoTbeamSupreme, Role::Sensor, false, false),
            "esp32s3,axp2101,light-sleep,low-battery,stack-logs,info-logs"
        );
        let i = table::find(Board::Rak3112, Role::Repeater).unwrap();
        assert!(
            esp_elf_path(&fw, i)
                .ends_with("target/xtensa-esp32s3-none-elf/release/rak3112_repeater")
        );
    }

    #[test]
    fn the_export_parser_takes_only_simple_values() {
        let v = |line: &str| export_value(line, "X", "/p", "/h");
        // One fully quoted value, or one bare word.
        assert_eq!(v("export X=\"/a/b\"").as_deref(), Some("/a/b"));
        assert_eq!(v("export X=\"/a/b\"  ").as_deref(), Some("/a/b"));
        assert_eq!(v("export X=/a/b").as_deref(), Some("/a/b"));
        assert_eq!(
            v("export X=\"${HOME}/b:${PATH}\"").as_deref(),
            Some("/h/b:/p")
        );
        assert_eq!(v("export X=$HOME/b").as_deref(), Some("/h/b"));
        for bad in [
            "export X=\"/a\" ; rm -rf /",
            "export X=\"/a\"\"/b\"",
            "export X=\"/a/b",
            "export X=/a b",
            "export X='/a'",
            "export X=/a#c",
            "export X=/a;id",
            "export X=",
            "export X=\"\\\"",
            "export X=\"$OTHER/b\"",
            "export X=\"$PATHS\"",
            "export X=\"${PATH\"",
            "export X=\"$(id)\"",
            "export X=\"`id`\"",
            "export X=\"$HOMEX\"",
            "X=/a",
        ] {
            assert_eq!(v(bad), None, "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_and_empty_path_entries_are_dropped() {
        assert_eq!(clean_path("/a::b:/c:."), "/a:/c");
        assert_eq!(clean_path(""), "");
        let d = gcc_dir("clean");
        let text = format!(
            "export LIBCLANG_PATH=\"/clang\"\nexport PATH=\":rel:{}\"\n",
            d.display()
        );
        let env = esp_env("/usr/bin", None, "/h", Some(&text)).unwrap();
        assert_eq!(env[0].1, d.to_str().unwrap());
        let text = "export LIBCLANG_PATH=\"clang/rel\"\nexport PATH=\"/x\"\n";
        assert!(esp_env("/usr/bin", None, "/h", Some(text)).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn the_export_file_must_be_the_users_and_not_writable_by_others() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = std::env::temp_dir().join(format!("xtask-esp-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let h = home.to_str().unwrap();
        assert_eq!(read_export(h).unwrap(), None);
        let f = home.join("export-esp.sh");
        std::fs::write(&f, "export A=1\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_export(h).unwrap().as_deref(), Some("export A=1\n"));
        for mode in [0o664, 0o646, 0o666] {
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            let e = read_export(h).unwrap_err().to_string();
            assert!(e.contains("only you can write"), "{mode:o}: {e}");
        }
        std::fs::remove_file(&f).unwrap();
        let target = home.join("real.sh");
        std::fs::write(&target, "export A=1\n").unwrap();
        symlink(&target, &f).unwrap();
        assert!(read_export(h).is_err(), "a symlink is refused");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn the_nrf_build_does_not_see_the_espressif_environment() {
        use std::ffi::OsStr;
        let join = |dirs: &[&str]| std::env::join_paths(dirs).unwrap();
        let esp = "/h/.rustup/toolchains/esp/xtensa-esp-elf/esp-16/xtensa-esp-elf/bin";
        assert_eq!(
            without_esp_path(&join(&["/usr/bin", esp, "/bin"])),
            join(&["/usr/bin", "/bin"])
        );
        assert_eq!(
            without_esp_path(OsStr::new("/usr/bin")),
            OsStr::new("/usr/bin")
        );
        // Windows does not tell directories apart by letter case, Linux does.
        let odd = "/h/.rustup/ToolChains/ESP/XTENSA-ESP-elf/bin";
        let kept = without_esp_path(&join(&["/usr/bin", odd]));
        let want: &[&str] = if cfg!(windows) {
            &["/usr/bin"]
        } else {
            &["/usr/bin", odd]
        };
        assert_eq!(kept, join(want));
        let c = fw_command("cargo", Path::new("/x"));
        let env: std::collections::HashMap<_, _> = c.get_envs().collect();
        assert_eq!(env.get(OsStr::new("LIBCLANG_PATH")), Some(&None));
        assert_eq!(env.get(OsStr::new("CLANG_PATH")), Some(&None));
        // The OTA public key goes to fw-esp only; the signing key to no build.
        assert_eq!(env.get(OsStr::new("EM_OTA_PUBKEY")), Some(&None));
        assert_eq!(env.get(OsStr::new("EM_OTA_SIGNING_KEY")), Some(&None));
    }

    #[test]
    fn the_esp_build_gets_only_the_checked_public_key() {
        use std::ffi::OsStr;
        let env_of = |ota_pubkey: Option<&str>| {
            let t = EspTools {
                fw: PathBuf::from("/x"),
                out: PathBuf::from("/x/out"),
                env: Vec::new(),
                ota_pubkey: ota_pubkey.map(str::to_owned),
            };
            let c = t.command("cargo");
            c.get_envs()
                .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
                .collect::<std::collections::HashMap<_, _>>()
        };
        let key = "ab".repeat(32);
        let env = env_of(Some(&key));
        assert_eq!(
            env.get(OsStr::new("EM_OTA_PUBKEY")),
            Some(&Some(key.clone().into()))
        );
        assert_eq!(env.get(OsStr::new("EM_OTA_SIGNING_KEY")), Some(&None));
        let env = env_of(None);
        assert_eq!(env.get(OsStr::new("EM_OTA_PUBKEY")), Some(&None));
    }
}
