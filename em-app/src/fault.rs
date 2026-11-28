//! The fault console: what runs instead of the mesh after repeated panics (P4-DESIGN, Data flow
//! step 6). The firmware reads USB console bytes, feeds them to a [`FaultConsole`] and acts on
//! the [`FaultCmd`] it returns.

use heapless::Vec;

/// Consecutive panics (reset reason marker) after which the node stays in the fault console
/// instead of booting the mesh again.
pub const PANIC_LIMIT: u8 = 2;

/// Whether `consecutive_panics` panics in a row call for the fault console.
pub const fn should_enter_fault_console(consecutive_panics: u8) -> bool {
    consecutive_panics >= PANIC_LIMIT
}

/// The prompt line printed when the fault console starts.
pub const BANNER: &str = "\r\nEmberMesh fault console: reboot | dfu | erase\r\n> ";

/// Longest line the console keeps; a longer line is discarded.
pub const LINE_MAX: usize = 32;

/// A command of the fault console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultCmd {
    /// Reset the chip.
    Reboot,
    /// Enter the UF2 bootloader.
    Dfu,
    /// Erase the internal flash regions of the node.
    Erase,
}

/// Parses one console line into a [`FaultCmd`].
///
/// The line is a single lower-case word (`reboot`, `dfu`, `erase`) with optional surrounding
/// spaces, tabs, CR, LF or NUL. Anything else, including a different case or extra words,
/// is `None`: `erase` destroys the node's data, so it must be typed exactly.
pub fn parse_fault_command(line: &[u8]) -> Option<FaultCmd> {
    let is_pad = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0);
    let start = line.iter().position(|b| !is_pad(b))?;
    let end = line.iter().rposition(|b| !is_pad(b))? + 1;
    match &line[start..end] {
        b"reboot" => Some(FaultCmd::Reboot),
        b"dfu" => Some(FaultCmd::Dfu),
        b"erase" => Some(FaultCmd::Erase),
        _ => None,
    }
}

/// Assembles console bytes into lines and parses them.
#[derive(Debug, Default)]
pub struct FaultConsole {
    line: Vec<u8, LINE_MAX>,
    overflowed: bool,
}

impl FaultConsole {
    /// An empty console.
    pub const fn new() -> Self {
        Self {
            line: Vec::new(),
            overflowed: false,
        }
    }

    /// Feeds one input byte. At a line end (CR or LF) returns the command the line held, if
    /// any; a line longer than [`LINE_MAX`] is discarded whole (an overlong line never
    /// parses, even if its tail would).
    pub fn feed(&mut self, b: u8) -> Option<FaultCmd> {
        if b == b'\r' || b == b'\n' {
            let cmd = if self.overflowed {
                None
            } else {
                parse_fault_command(&self.line)
            };
            self.line.clear();
            self.overflowed = false;
            return cmd;
        }
        if self.line.push(b).is_err() {
            self.overflowed = true;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_three_commands() {
        assert_eq!(parse_fault_command(b"reboot"), Some(FaultCmd::Reboot));
        assert_eq!(parse_fault_command(b"dfu"), Some(FaultCmd::Dfu));
        assert_eq!(parse_fault_command(b"erase"), Some(FaultCmd::Erase));
    }

    #[test]
    fn trims_padding() {
        assert_eq!(parse_fault_command(b"  erase\r\n"), Some(FaultCmd::Erase));
        assert_eq!(parse_fault_command(b"\tdfu \0"), Some(FaultCmd::Dfu));
    }

    #[test]
    fn rejects_everything_else() {
        for l in [
            &b""[..],
            b"   ",
            b"\r\n",
            b"Reboot",
            b"ERASE",
            b"erase now",
            b"erase\x01",
            b"re boot",
            b"reboo",
            b"rebootreboot",
            b"er\0ase",
            b"help",
            b"\xff\xfe",
        ] {
            assert_eq!(parse_fault_command(l), None, "{l:?}");
        }
    }

    #[test]
    fn console_assembles_lines() {
        let mut c = FaultConsole::new();
        let mut out = std::vec::Vec::new();
        for &b in b"dfu\r\nreboot\nxx\r\n  erase  \r" {
            out.extend(c.feed(b));
        }
        assert_eq!(out, [FaultCmd::Dfu, FaultCmd::Reboot, FaultCmd::Erase]);
    }

    #[test]
    fn console_discards_overlong_lines_whole() {
        let mut c = FaultConsole::new();
        // 40 spaces then `erase`: the tail alone would parse, the whole line must not.
        for _ in 0..40 {
            assert_eq!(c.feed(b' '), None);
        }
        for &b in b"erase" {
            assert_eq!(c.feed(b), None);
        }
        assert_eq!(c.feed(b'\n'), None);
        // The next line is clean.
        for &b in b"erase" {
            c.feed(b);
        }
        assert_eq!(c.feed(b'\r'), Some(FaultCmd::Erase));
    }

    #[test]
    fn panic_limit() {
        assert!(!should_enter_fault_console(0));
        assert!(!should_enter_fault_console(1));
        assert!(should_enter_fault_console(2));
        assert!(should_enter_fault_console(255));
    }
}
