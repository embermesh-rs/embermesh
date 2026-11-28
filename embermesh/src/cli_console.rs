//! ZephCore's USB console line editor and `"  -> "` reply format
//! (`server_main_common.cpp:231-308`).
//!
//! The editor echoes each character, handles backspace, collapses CRLF and LFCR pairs and
//! returns every finished line, blank ones included (`region load` commits on a blank line).
//! It takes one byte at a time from the [`Console`], so bytes after a finished line stay in the
//! console until the caller has run that line, as ZephCore does.
//!
//! The line buffer of ZephCore is `CLI_LINE_BUF_SIZE` = 256 bytes, so a line holds up to 255
//! characters; further characters are dropped without echo.

use zeroize::Zeroize;

use crate::link::Console;

/// ZephCore's `CLI_LINE_BUF_SIZE`.
pub const CLI_LINE_BUF_SIZE: usize = 256;

/// ZephCore's companion USB text line, `USB_TEXT_LINE_MAX` (`ZephyrCompanionUSB.cpp`): 128, so a
/// line holds up to 127 characters. The repeater's server console is [`CLI_LINE_BUF_SIZE`].
pub const COMPANION_LINE_BUF_SIZE: usize = 128;

/// Line editor over a [`Console`]: per-char echo, backspace, CRLF collapsing.
#[derive(Debug)]
pub struct CliConsole<const N: usize = CLI_LINE_BUF_SIZE> {
    buf: heapless::Vec<u8, N>,
    prev: u8,
}

impl<const N: usize> Drop for CliConsole<N> {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl<const N: usize> Default for CliConsole<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> CliConsole<N> {
    /// An empty editor.
    pub const fn new() -> Self {
        Self {
            buf: heapless::Vec::new(),
            prev: 0,
        }
    }

    /// Overwrites and empties the line buffer (it can hold a password or key).
    fn wipe(&mut self) {
        self.buf.as_mut_slice().zeroize();
        self.buf.clear();
    }

    /// Per-char echo, backspace `"\b \b"`, CRLF/LFCR collapsed, blank lines dispatched.
    /// Returns one finished line (without terminator); call until `None`.
    pub fn poll_line(&mut self, io: &mut dyn Console) -> Option<heapless::Vec<u8, N>> {
        let mut one = [0u8; 1];
        while io.read(&mut one) == 1 {
            let byte = one[0];
            let prev = self.prev;
            self.prev = byte;
            match byte {
                b'\r' | b'\n' => {
                    // The tail of a CRLF/LFCR pair is skipped.
                    if (prev == b'\r' || prev == b'\n') && byte != prev {
                        continue;
                    }
                    let line = self.buf.clone();
                    self.wipe();
                    return Some(line);
                }
                0x7F | 0x08 => {
                    if let Some(last) = self.buf.last_mut() {
                        *last = 0;
                        self.buf.pop();
                        io.write(b"\x08 \x08");
                    }
                }
                _ => {
                    if self.buf.len() < N.saturating_sub(1) && self.buf.push(byte).is_ok() {
                        io.write(&[byte]);
                    }
                }
            }
        }
        None
    }
}

/// Writes `"\r\n"` before the command runs, so a command that prints straight to the console
/// starts on its own line.
pub fn begin_reply(io: &mut dyn Console) {
    io.write(b"\r\n");
}

/// Writes `"  -> {reply}\r\n"` if `reply` is non-empty.
pub fn finish_reply(io: &mut dyn Console, reply: &str) {
    if !reply.is_empty() {
        io.write(b"  -> ");
        io.write(reply.as_bytes());
        io.write(b"\r\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::BufConsole;

    fn feed(c: &mut BufConsole<512>, s: &[u8]) {
        assert_eq!(c.push_input(s), s.len());
    }

    #[test]
    fn echoes_and_returns_line_on_cr() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"ver\r");
        let l = ed.poll_line(&mut io).expect("line");
        assert_eq!(&l[..], b"ver");
        assert_eq!(io.output_str(), "ver");
        assert!(ed.poll_line(&mut io).is_none());
    }

    #[test]
    fn crlf_and_lfcr_are_one_terminator_but_double_cr_is_a_blank_line() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"a\r\nb\n\rc\r\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"a");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"b");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"c");
        // "\r\r": the second CR is the same byte as the first, so a blank line.
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"");
        assert!(ed.poll_line(&mut io).is_none());
    }

    #[test]
    fn crlf_split_across_polls_still_collapses() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"x\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"x");
        feed(&mut io, b"\ny\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"y");
    }

    #[test]
    fn blank_line_is_dispatched() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"\r");
        assert_eq!(ed.poll_line(&mut io).unwrap().len(), 0);
    }

    #[test]
    fn backspace_edits_and_echoes_only_when_there_is_something_to_erase() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"\x7F\x08ab\x7Fc\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"ac");
        assert_eq!(io.output_str(), "ab\x08 \x08c");
    }

    #[test]
    fn line_is_cut_at_n_minus_1_without_echo() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<8>::new();
        feed(&mut io, b"0123456789\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"0123456");
        assert_eq!(io.output_str(), "0123456");
    }

    #[test]
    fn leaves_bytes_after_the_line_in_the_console() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"a\rb\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"a");
        assert_eq!(io.input.len(), 2);
    }

    #[test]
    fn reply_format() {
        let mut io = BufConsole::<64>::new();
        begin_reply(&mut io);
        finish_reply(&mut io, "OK");
        finish_reply(&mut io, "");
        assert_eq!(io.output_str(), "\r\n  -> OK\r\n");
    }
}
