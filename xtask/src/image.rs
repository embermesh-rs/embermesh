//! Building one image: cargo, the load-range and size gates, and the output files.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::elf;
use crate::table::{Chip, Image, Role};
use crate::{Error, Result, run};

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
}

/// A command that runs in `fw-nrf` under the toolchain that directory pins, whatever toolchain
/// started this program.
pub fn fw_command(program: &str, fw: &Path) -> Command {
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
    c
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
            let p = bin.join(name);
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
}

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

/// Cargo features of one build, in the order they are passed.
pub fn features(img: &Image, dev: bool, verbose: bool) -> Vec<&'static str> {
    let mut f = vec![img.chip.feature()];
    f.extend(img.features.iter().map(|f| f.name()));
    // Companions compile out the records below WARN; the other roles keep INFO for the console.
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
    } else {
        f.extend(["stack-logs", "info-logs"]);
    }
    if dev_image {
        f.extend(["uart-companion", "debug-awake", "rtt", "hang-test"]);
    }
    f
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
    let stem = img.stem(dev);
    let feats = features(img, dev, opts.verbose).join(",");
    match chip {
        Chip::Nrf52840 => println!("==> {} (base {:#x})", stem, img.base),
        Chip::Nrf54l15 => println!("==> {stem} (nRF54L15, RRAM 0)"),
    }
    let mut cargo = fw_command("cargo", &tools.fw);
    cargo.args(["build", "--release"]);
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
        None => chip.fail_bytes(),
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

    std::fs::create_dir_all(&tools.out)?;
    let out = |ext: &str| tools.out.join(format!("{stem}.{ext}"));
    std::fs::copy(&elf_path, out("elf"))?;
    match chip {
        Chip::Nrf52840 => {
            run(Command::new(&tools.objcopy)
                .args(["-O", "binary"])
                .arg(&elf_path)
                .arg(out("bin")))?;
            // The vendored uf2conv.py runs in place, isolated (-I).
            run(Command::new("python3")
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
                .arg(out("uf2"))
                .arg(out("bin")))?;
            run(Command::new("python3")
                .arg("-I")
                .arg(&tools.check_uf2)
                .arg(out("uf2"))
                .arg(format!("{:#x}", img.base)))?;
            Ok(Built { warned, row: None })
        }
        Chip::Nrf54l15 => {
            run(Command::new(&tools.objcopy)
                .args(["-O", "ihex"])
                .arg(&elf_path)
                .arg(out("hex")))?;
            let guard = |extra: &[&str], file: PathBuf| {
                Command::new("python3")
                    .arg("-I")
                    .arg(&tools.guard)
                    .args(extra)
                    .arg(file)
                    .status()
                    .map(|s| s.success())
            };
            if !guard(&[], out("elf"))? || !guard(&["--hex"], out("hex"))? {
                return Err(Error::from(format!(
                    "FAIL: elf-guard refused {stem} (its files stay in {} for inspection; do not flash them)",
                    tools.out.display()
                )));
            }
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{self, Board};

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
            "nrf52840,qspi,stack-logs,info-logs"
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
}
