//! Parses the test-only console lines of the `hang-test` feature (never in a shipped image):
//! `hang` wedges the mesh loop, `panic` panics. Pure; compiled always so the host tests cover it.

/// A test-only command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestCmd {
    /// Wedge the mesh loop (the watchdog resets the chip).
    Hang,
    /// Panic.
    Panic,
}

/// Longest line kept; a longer line is discarded whole.
const LINE_MAX: usize = 16;

/// Assembles console bytes into lines and recognises the test commands.
#[derive(Debug, Default)]
pub struct TestCmdScanner {
    line: [u8; LINE_MAX],
    len: usize,
    overflowed: bool,
}

impl TestCmdScanner {
    /// An empty scanner.
    pub const fn new() -> Self {
        Self {
            line: [0; LINE_MAX],
            len: 0,
            overflowed: false,
        }
    }

    /// Feeds one byte; at a line end returns the command the line held, if any.
    pub fn feed(&mut self, b: u8) -> Option<TestCmd> {
        if b == b'\r' || b == b'\n' {
            let cmd = if self.overflowed {
                None
            } else {
                match &self.line[..self.len] {
                    b"hang" => Some(TestCmd::Hang),
                    b"panic" => Some(TestCmd::Panic),
                    _ => None,
                }
            };
            self.len = 0;
            self.overflowed = false;
            return cmd;
        }
        if self.len < LINE_MAX {
            self.line[self.len] = b;
            self.len += 1;
        } else {
            self.overflowed = true;
        }
        None
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    fn scan(s: &[u8]) -> std::vec::Vec<TestCmd> {
        let mut sc = TestCmdScanner::new();
        s.iter().filter_map(|&b| sc.feed(b)).collect()
    }

    #[test]
    fn recognises_both_commands() {
        assert_eq!(scan(b"hang\r"), [TestCmd::Hang]);
        assert_eq!(scan(b"panic\n"), [TestCmd::Panic]);
        assert_eq!(scan(b"hang\rpanic\r"), [TestCmd::Hang, TestCmd::Panic]);
    }

    #[test]
    fn ignores_everything_else() {
        assert!(scan(b"").is_empty());
        assert!(scan(b"hang").is_empty()); // no line end yet
        assert!(scan(b"hangs\r").is_empty());
        assert!(scan(b"xhang\r").is_empty());
        assert!(scan(b"HANG\r").is_empty());
        assert!(scan(b"reboot\r").is_empty());
    }

    #[test]
    fn an_overlong_line_is_discarded() {
        let mut long = std::vec![b'a'; 40];
        long.extend_from_slice(b"hang\r");
        assert!(scan(&long).is_empty());
        // and the scanner recovers for the next line
        long.extend_from_slice(b"hang\r");
        assert_eq!(scan(&long), [TestCmd::Hang]);
    }
}
