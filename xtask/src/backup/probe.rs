//! The pinned probe and bounded `probe-rs` runs. Port of `nrf54-common.sh`.
//!
//! Every `probe-rs` command is pinned to one probe and the nRF54L15, never chosen
//! interactively, and every external command is bounded in time.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use super::safety::Tracked;
use crate::flash::valid_probe;
use crate::{Error, Result};

/// The maintainers' test probe (as in `nrf54-common.sh`); override with `NRF54_PROBE`.
pub const DEFAULT_PROBE: &str = "2886:0066:69C403A1";

/// Time limits, in seconds, for the external commands.
pub mod limit {
    /// `probe-rs list`, `read --help`, `reset`, a register write.
    pub const SHORT: u64 = 60;
    /// One region dump.
    pub const READ: u64 = 900;
    /// A download with verify.
    pub const DOWNLOAD: u64 = 900;
    /// Whole-chip erase.
    pub const ERASE: u64 = 300;
    /// The ELF or hex guard, git.
    pub const CHECK: u64 = 60;
}

/// The probe selector: `NRF54_PROBE` if set (it must be valid), else the default.
pub fn selector_from(env: Option<&str>) -> Result<String> {
    let s = env.unwrap_or(DEFAULT_PROBE);
    if valid_probe(s) {
        Ok(s.to_owned())
    } else {
        Err(Error::from(
            "NRF54_PROBE must be VID:PID:SERIAL (hex:hex:alphanumeric)",
        ))
    }
}

/// How many lines of a `probe-rs list` listing name `selector`. probe-rs also prints the
/// interface (`2886:0066-1:SERIAL`); that is accepted. The match is exact, not a prefix of a
/// longer serial.
pub fn count_matching(listing: &str, selector: &str) -> usize {
    let mut parts = selector.splitn(3, ':');
    let (Some(vid), Some(pid), Some(serial)) = (parts.next(), parts.next(), parts.next()) else {
        return 0;
    };
    let head = format!("{vid}:{pid}");
    let edge = |c: Option<char>| c.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == ':'));
    listing
        .lines()
        .filter(|line| {
            line.match_indices(&head).any(|(at, _)| {
                if !edge(line[..at].chars().next_back()) {
                    return false;
                }
                let mut rest = &line[at + head.len()..];
                if let Some(r) = rest.strip_prefix('-') {
                    let digits = r.bytes().take_while(u8::is_ascii_digit).count();
                    if digits == 0 {
                        return false;
                    }
                    rest = &r[digits..];
                }
                rest.strip_prefix(':')
                    .and_then(|r| r.strip_prefix(serial))
                    .is_some_and(|r| edge(r.chars().next()))
            })
        })
        .count()
}

/// The `probe-rs` program to run. Only with `NRF54_TEST=1` may `PROBE_RS` replace it.
pub fn program_from(test: Option<&str>, probe_rs: Option<&OsStr>) -> OsString {
    match (test, probe_rs) {
        (Some("1"), Some(p)) if !p.is_empty() => p.to_owned(),
        _ => OsString::from("probe-rs"),
    }
}

/// How a download reads its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// ELF (the default).
    Elf,
    /// Intel HEX.
    Hex,
    /// Raw binary at a base address.
    Bin(u32),
}

/// One probe, pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    program: OsString,
    selector: String,
    /// The chip name probe-rs knows.
    chip: &'static str,
}

impl Probe {
    /// A probe for `chip` from the environment: `serial` (the selector from the command line)
    /// wins over `NRF54_PROBE`, which wins over the default; `NRF54_TEST` and `PROBE_RS` choose
    /// the program.
    pub fn from_env(chip: &'static str, serial: Option<&str>) -> Result<Probe> {
        let var = |k| std::env::var_os(k);
        let selector = match (serial, var("NRF54_PROBE")) {
            (Some(s), _) => selector_from(Some(s))?,
            (None, None) => selector_from(None)?,
            (None, Some(v)) => selector_from(Some(v.to_str().unwrap_or("")))?,
        };
        let test = var("NRF54_TEST");
        Ok(Probe {
            program: program_from(
                test.as_deref().and_then(OsStr::to_str),
                var("PROBE_RS").as_deref(),
            ),
            selector,
            chip,
        })
    }

    /// A probe with a given program, selector and chip.
    #[cfg(test)]
    pub fn new(program: impl Into<OsString>, selector: &str, chip: &'static str) -> Result<Probe> {
        Ok(Probe {
            program: program.into(),
            selector: selector_from(Some(selector))?,
            chip,
        })
    }

    /// The pinned probe selector, `VID:PID:SERIAL`.
    pub fn selector(&self) -> &str {
        &self.selector
    }

    /// Whether the program is the installed `probe-rs`.
    #[cfg(test)]
    pub fn is_default_program(&self) -> bool {
        self.program == "probe-rs"
    }

    /// The arguments of `probe-rs <sub> --chip C --probe P --non-interactive <extra>`.
    pub fn args(&self, sub: &str, extra: &[OsString]) -> Vec<OsString> {
        let mut a: Vec<OsString> = [
            sub,
            "--chip",
            self.chip,
            "--probe",
            &self.selector,
            "--non-interactive",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        a.extend_from_slice(extra);
        a
    }

    fn command(&self, args: &[OsString]) -> Command {
        let mut c = Command::new(&self.program);
        c.args(args).stdin(Stdio::null());
        c
    }

    fn pinned(&self, sub: &str, extra: &[OsString]) -> Command {
        self.command(&self.args(sub, extra))
    }

    /// Exactly one attached probe must carry the pinned serial (others may be attached).
    pub fn check(&self) -> Result<()> {
        let mut c = Command::new(&self.program);
        c.arg("list").stdin(Stdio::null());
        let out = capture(&mut c, limit::SHORT)
            .map_err(|e| Error::from(format!("probe-rs list failed: {e}")))?;
        let n = count_matching(&String::from_utf8_lossy(&out), &self.selector);
        if n == 1 {
            Ok(())
        } else {
            Err(Error::from(format!(
                "expected exactly one probe {}, found {n}",
                self.selector
            )))
        }
    }

    /// Whether this probe-rs has a `read` subcommand.
    pub fn has_read(&self) -> bool {
        let mut c = Command::new(&self.program);
        c.args(["read", "--help"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::flash::run_bounded(&mut c, limit::SHORT).is_ok()
    }

    /// The arguments of a download of `file`, verified.
    pub fn download_args(&self, fmt: Format, file: &Path) -> Vec<OsString> {
        let mut extra: Vec<OsString> = Vec::new();
        match fmt {
            Format::Elf => {}
            Format::Hex => extra.extend(["--binary-format".into(), "hex".into()]),
            Format::Bin(base) => extra.extend([
                "--binary-format".into(),
                "bin".into(),
                "--base-address".into(),
                format!("{base:#X}").into(),
            ]),
        }
        extra.extend(["--verify".into(), file.as_os_str().to_owned()]);
        self.args("download", &extra)
    }

    /// `probe-rs download --verify` (sector erase only; never the whole chip).
    pub fn download(&self, fmt: Format, file: &Path) -> Result<()> {
        crate::flash::run_bounded(
            &mut self.command(&self.download_args(fmt, file)),
            limit::DOWNLOAD,
        )
    }

    /// `probe-rs erase --allow-erase-all`: the whole chip. Only `recover` calls this.
    pub fn erase_all(&self) -> Result<()> {
        crate::flash::run_bounded(
            &mut self.pinned("erase", &["--allow-erase-all".into()]),
            limit::ERASE,
        )
    }

    /// Writes one 32-bit word.
    pub fn write_word(&self, addr: u32, value: u32) -> Result<()> {
        let extra = [
            "b32".into(),
            format!("{addr:#X}").into(),
            value.to_string().into(),
        ];
        crate::flash::run_bounded(&mut self.pinned("write", &extra), limit::SHORT)
    }

    /// Resets the target.
    pub fn reset(&self) -> Result<()> {
        crate::flash::run_bounded(&mut self.pinned("reset", &[]), limit::SHORT)
    }

    /// Reads `words` 32-bit words at `addr` and returns the little-endian image.
    pub fn read_words(&self, addr: u32, words: u32) -> Result<Vec<u8>> {
        let extra = [
            "--format".into(),
            "simple-hex".into(),
            "b32".into(),
            format!("{addr:#X}").into(),
            words.to_string().into(),
        ];
        let out = capture(&mut self.pinned("read", &extra), limit::READ)?;
        super::manifest::words_to_bytes(&String::from_utf8_lossy(&out), words as usize)
    }
}

/// The most bytes of output [`capture`] accepts.
pub const CAPTURE_MAX: usize = 64 * 1024 * 1024;

/// Runs `cmd` and returns its stdout; stderr passes through. The command is killed if it has not
/// exited within `secs`, or writes more than [`CAPTURE_MAX`] bytes.
pub fn capture(cmd: &mut Command, secs: u64) -> Result<Vec<u8>> {
    capture_max(cmd, secs, CAPTURE_MAX)
}

/// [`capture`] with a limit on the output: at most `max` bytes are read, and a command that
/// writes more is killed.
pub fn capture_max(cmd: &mut Command, secs: u64, max: usize) -> Result<Vec<u8>> {
    let program = cmd.get_program().to_owned();
    let child = Tracked::new(
        cmd.stdout(Stdio::piped())
            .spawn()
            .map_err(|e| Error::from(format!("{program:?}: {e}")))?,
    );
    let pipe = child.take_stdout().expect("stdout was piped");
    // One byte more than `max` is read, to tell a full pipe from an overlong one; the rest is
    // never read.
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        pipe.take(max as u64 + 1).read_to_end(&mut buf).map(|_| buf)
    });
    let end = Instant::now() + Duration::from_secs(secs);
    let timeout = || {
        child.kill();
        Error::from(format!("{program:?} did not finish within {secs} s"))
    };
    let too_long = || {
        child.kill();
        Error::from(format!("{program:?} wrote more than {max} bytes; killed"))
    };
    let mut status = None;
    let buf = loop {
        if status.is_none() {
            status = child.try_wait()?;
        }
        // The reader ends at the end of the output or at the limit; a command that has exited
        // but whose grandchild holds the pipe open is bounded by the same deadline.
        if reader.is_finished() {
            let buf = reader
                .join()
                .map_err(|_| Error::from("output reader panicked"))??;
            if buf.len() > max {
                return Err(too_long());
            }
            break buf;
        }
        if Instant::now() >= end {
            return Err(timeout());
        }
        sleep(Duration::from_millis(5));
    };
    // The output is complete; the command must still exit in time.
    let status = loop {
        if let Some(s) = status {
            break s;
        }
        status = child.try_wait()?;
        if status.is_none() {
            if Instant::now() >= end {
                return Err(timeout());
            }
            sleep(Duration::from_millis(5));
        }
    };
    if status.success() {
        Ok(buf)
    } else {
        Err(Error::from(format!("{program:?} failed: {status}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "2886:0066:0123ABCD";

    #[test]
    fn selector_default_and_validation() {
        assert_eq!(selector_from(None).unwrap(), DEFAULT_PROBE);
        assert_eq!(selector_from(Some(P)).unwrap(), P);
        for bad in [
            "",
            "0123ABCD",
            "2886:0066:",
            "2886:0066:A B",
            "-r:0066:AB",
            "2886:0066:a:b",
        ] {
            let e = selector_from(Some(bad)).unwrap_err().to_string();
            assert!(
                e.contains("NRF54_PROBE must be VID:PID:SERIAL"),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn listing_match_is_exact() {
        let listing = "The following debug probes were found:\n\
            [0]: Test XIAO CMSIS-DAP -- 2886:0066-1:0123ABCD (CMSIS-DAP)\n\
            [1]: ESP JTAG -- 303a:1001:00:11:22:33:44:55 (EspJtag)\n";
        assert_eq!(count_matching(listing, P), 1);
        assert_eq!(count_matching(listing, "2886:0066:0123ABCE"), 0);
        // A longer serial, a longer product id and a different case are different probes.
        assert_eq!(count_matching(listing, "2886:0066:0123AB"), 0);
        assert_eq!(count_matching(listing, "2886:0066:0123abcd"), 0);
        assert_eq!(count_matching(listing, "2886:006:0123ABCD"), 0);
        // No interface suffix is fine; two matching lines count twice; none counts zero.
        assert_eq!(
            count_matching("[0]: x -- 2886:0066:0123ABCD (CMSIS-DAP)", P),
            1
        );
        let twice = "[0]: a -- 2886:0066-1:0123ABCD\n[1]: b -- 2886:0066-2:0123ABCD\n";
        assert_eq!(count_matching(twice, P), 2);
        assert_eq!(count_matching("", P), 0);
        // A suffix of a longer serial must not match, nor a digit-less interface.
        assert_eq!(count_matching("x 2886:0066:0123ABCDE", P), 0);
        assert_eq!(count_matching("x 2886:0066-:0123ABCD", P), 0);
        assert_eq!(count_matching("x A2886:0066:0123ABCD", P), 0);
        assert_eq!(count_matching("x 2886:0066:0123ABCD,", P), 1);
    }

    #[test]
    fn program_seam_needs_nrf54_test() {
        let stub = OsString::from("/x/stub");
        assert_eq!(program_from(None, Some(&stub)), "probe-rs");
        assert_eq!(program_from(Some("0"), Some(&stub)), "probe-rs");
        assert_eq!(program_from(Some("1"), Some(&stub)), "/x/stub");
        assert_eq!(program_from(Some("1"), Some(OsStr::new(""))), "probe-rs");
        assert_eq!(program_from(Some("1"), None), "probe-rs");
    }

    #[test]
    fn commands_are_pinned() {
        let p = Probe::new("probe-rs", P, "nRF54L15").unwrap();
        assert!(p.is_default_program());
        let a = p.args("reset", &[]);
        assert_eq!(
            a,
            [
                "reset",
                "--chip",
                "nRF54L15",
                "--probe",
                P,
                "--non-interactive"
            ]
        );
        let d = p.download_args(Format::Bin(0x14E000), Path::new("/t/lfs.bin"));
        assert_eq!(
            &d[6..],
            [
                "--binary-format",
                "bin",
                "--base-address",
                "0x14E000",
                "--verify",
                "/t/lfs.bin"
            ]
        );
        let h = p.download_args(Format::Hex, Path::new("s.hex"));
        assert_eq!(&h[6..], ["--binary-format", "hex", "--verify", "s.hex"]);
        let e = p.download_args(Format::Elf, Path::new("i.elf"));
        assert_eq!(&e[6..], ["--verify", "i.elf"]);
        assert!(Probe::new("probe-rs", "nope", "nRF54L15").is_err());
        assert!(
            !Probe::new("/x/stub", P, "nRF54L15")
                .unwrap()
                .is_default_program()
        );
    }

    #[cfg(unix)]
    #[test]
    fn capture_returns_stdout_and_kills_a_stuck_command() {
        let out = capture(Command::new("echo").arg("DEADBEEF"), 10).unwrap();
        assert_eq!(out, b"DEADBEEF\n");
        assert!(capture(&mut Command::new("false"), 10).is_err());
        let err = capture(Command::new("sleep").arg("30"), 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not finish"), "{err}");
        assert!(capture(&mut Command::new("/nonexistent/probe-rs"), 1).is_err());
        // The command exits at once but a background child keeps the pipe open: bounded too.
        let t = Instant::now();
        let mut c = Command::new("bash");
        c.args(["--noprofile", "--norc", "-c", "sleep 30 & echo hi"]);
        let err = capture(&mut c, 1).unwrap_err().to_string();
        assert!(err.contains("did not finish"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn capture_stops_an_overlong_output() {
        let mut c = Command::new("yes");
        let err = capture_max(&mut c, 10, 1000).unwrap_err().to_string();
        assert!(err.contains("more than 1000 bytes"), "{err}");
        let out = capture_max(Command::new("echo").arg("abc"), 10, 4).unwrap();
        assert_eq!(out, b"abc\n");
        assert!(capture_max(Command::new("echo").arg("abc"), 10, 3).is_err());
    }
}
