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
//!
//! Beyond ZephCore:
//!
//! * The value typed after a secret's `set` (see [`is_secret_entry`]) echoes as `*`, as on the
//!   observer. ZephCore echoes it in clear. In an image with an extension, so does the rest of a
//!   line that starts as one of the extension's secret lines ([`CliConsole::poll_input_with`]).
//! * While a CA paste runs ([`CliConsole::poll_input`] with `paste`), ESC or Ctrl-C aborts it,
//!   and a CRLF or LFCR pair counts as one line end only once. In ZephCore's rule a terminator
//!   right after a pair is the tail of another pair, so the lone CR a terminal sends after a
//!   CRLF line never ends the empty line that closes the paste.

use zeroize::Zeroize;

use crate::link::Console;

/// ZephCore's `CLI_LINE_BUF_SIZE`.
pub const CLI_LINE_BUF_SIZE: usize = 256;

/// ZephCore's companion USB text line, `USB_TEXT_LINE_MAX` (`ZephyrCompanionUSB.cpp`): 128, so a
/// line holds up to 127 characters. The repeater's server console is [`CLI_LINE_BUF_SIZE`].
pub const COMPANION_LINE_BUF_SIZE: usize = 128;

/// Commands whose value is a secret: the console echoes `*` for each character typed after
/// them. `set mqtt<N>.password ` is one too (see [`is_secret_entry`]).
const SECRET_PREFIXES: [&[u8]; 9] = [
    b"set wifi.psk ",
    b"set wifi.pwd ",
    b"set mqtt.password ",
    b"set uplink.wifi.psk ",
    b"set uplink.mqtt.password ",
    b"password ",
    b"set guest.password ",
    b"set ro.password ",
    b"set prv.key ",
];

/// Whether the next character typed into `line` is part of a secret: the line so far starts
/// (after leading spaces) with `set wifi.psk `, `set wifi.pwd `, `set mqtt.password `,
/// `set uplink.wifi.psk `, `set uplink.mqtt.password `, `set mqtt<digits>.password `, `password `,
/// `set guest.password `, `set ro.password ` or `set prv.key `. A leading `xx|` tag (three bytes, `|` at index 2, as
/// `server_uplink::command` strips it) is skipped first. The observer's console and
/// [`CliConsole`] both mask with it.
pub fn is_secret_entry(line: &[u8]) -> bool {
    let line = without_tag(line);
    if SECRET_PREFIXES.iter().any(|p| line.starts_with(p)) {
        return true;
    }
    // `set mqtt<digits>.password `.
    line.strip_prefix(b"set mqtt")
        .map(|r| {
            let digits = r.iter().take_while(|b| b.is_ascii_digit()).count();
            digits > 0 && r[digits..].starts_with(b".password ")
        })
        .unwrap_or(false)
}

/// The command in a line: without leading spaces and an `xx|` tag.
fn without_tag(line: &[u8]) -> &[u8] {
    let line = line.trim_ascii_start();
    if line.len() > 4 && line[2] == b'|' {
        &line[3..]
    } else {
        line
    }
}

/// What [`CliConsole::poll_input`] found.
#[derive(Clone, PartialEq, Eq)]
pub enum ConsoleInput<const N: usize> {
    /// A finished line, without its terminator (possibly empty).
    Line(heapless::Vec<u8, N>),
    /// ESC or Ctrl-C during a paste; the line typed so far is wiped.
    Abort,
}

impl<const N: usize> core::fmt::Debug for ConsoleInput<N> {
    /// A line can hold a password: only its length is shown.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Line(l) => f.debug_struct("Line").field("len", &l.len()).finish(),
            Self::Abort => f.write_str("Abort"),
        }
    }
}

/// Line editor over a [`Console`]: per-char echo (`*` for a secret), backspace, CRLF
/// collapsing.
pub struct CliConsole<const N: usize = CLI_LINE_BUF_SIZE> {
    buf: heapless::Vec<u8, N>,
    prev: u8,
}

impl<const N: usize> core::fmt::Debug for CliConsole<N> {
    /// The line typed so far can hold a password: only its length is shown.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CliConsole")
            .field("len", &self.buf.len())
            .finish_non_exhaustive()
    }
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
        match self.poll_input(io, false)? {
            ConsoleInput::Line(l) => Some(l),
            // Only a paste aborts.
            ConsoleInput::Abort => None,
        }
    }

    /// As [`poll_line`](Self::poll_line). With `paste` (a CA paste runs), ESC or Ctrl-C gives
    /// [`ConsoleInput::Abort`], and a terminator right after a collapsed CRLF or LFCR pair ends
    /// a line (the empty one that closes the paste) instead of being skipped as another tail.
    pub fn poll_input(&mut self, io: &mut dyn Console, paste: bool) -> Option<ConsoleInput<N>> {
        self.poll_input_with(io, paste, &[])
    }

    /// As [`poll_input`](Self::poll_input), and what follows one of the line starts in `secret`
    /// echoes as `*` too. They are found as those of [`is_secret_entry`] are: byte for byte, after
    /// leading spaces and a tag. The line returned holds what was typed.
    pub fn poll_input_with(
        &mut self,
        io: &mut dyn Console,
        paste: bool,
        secret: &[&[u8]],
    ) -> Option<ConsoleInput<N>> {
        let mut one = [0u8; 1];
        while io.read(&mut one) == 1 {
            let byte = one[0];
            let prev = self.prev;
            self.prev = byte;
            match byte {
                0x03 | 0x1B if paste => {
                    self.prev = 0;
                    self.wipe();
                    return Some(ConsoleInput::Abort);
                }
                b'\r' | b'\n' => {
                    // The tail of a CRLF/LFCR pair is skipped.
                    if (prev == b'\r' || prev == b'\n') && byte != prev {
                        if paste {
                            // A pair is one line end, once: the next terminator ends a line.
                            self.prev = 0;
                        }
                        continue;
                    }
                    let line = self.buf.clone();
                    self.wipe();
                    return Some(ConsoleInput::Line(line));
                }
                0x7F | 0x08 => {
                    if let Some(last) = self.buf.last_mut() {
                        *last = 0;
                        self.buf.pop();
                        io.write(b"\x08 \x08");
                    }
                }
                _ => {
                    let secret = is_secret_entry(&self.buf)
                        || secret.iter().any(|s| without_tag(&self.buf).starts_with(s));
                    if self.buf.len() < N.saturating_sub(1) && self.buf.push(byte).is_ok() {
                        io.write(if secret {
                            b"*"
                        } else {
                            core::slice::from_ref(&byte)
                        });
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
    use std::format;
    use std::vec::Vec;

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
    fn secret_values_echo_as_stars() {
        for (typed, echo) in [
            ("set uplink.wifi.psk ab c", "set uplink.wifi.psk ****"),
            ("set uplink.mqtt.password pw", "set uplink.mqtt.password **"),
            ("set mqtt.password pw", "set mqtt.password **"),
            ("set mqtt3.password pw", "set mqtt3.password **"),
            ("set wifi.psk pw", "set wifi.psk **"),
            ("set wifi.pwd pw", "set wifi.pwd **"),
            ("set wifi.ssid pw", "set wifi.ssid pw"),
            ("  set mqtt.password pw", "  set mqtt.password **"),
            // Not secrets.
            ("set uplink.mqtt.user pw", "set uplink.mqtt.user pw"),
            ("set mqtt.passwordx pw", "set mqtt.passwordx pw"),
            ("get uplink.mqtt.password", "get uplink.mqtt.password"),
        ] {
            let mut io = BufConsole::<512>::new();
            let mut ed = CliConsole::<256>::new();
            feed(&mut io, typed.as_bytes());
            feed(&mut io, b"\r");
            // The line itself keeps the real value.
            assert_eq!(&ed.poll_line(&mut io).unwrap()[..], typed.as_bytes());
            assert_eq!(io.output_str(), echo, "{typed}");
        }
    }

    #[test]
    fn backspace_inside_a_secret_still_erases() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"set mqtt.password ab\x7Fc\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"set mqtt.password ac");
        assert_eq!(io.output_str(), "set mqtt.password **\x08 \x08*");
    }

    /// What the console shows of `typed`, and the line it returns.
    fn typed_with(typed: &[u8], secret: &[&[u8]]) -> (std::string::String, Vec<u8>) {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, typed);
        feed(&mut io, b"\r");
        let Some(ConsoleInput::Line(l)) = ed.poll_input_with(&mut io, false, secret) else {
            panic!("no line");
        };
        (io.output_str().into(), l.to_vec())
    }

    #[test]
    fn lines_the_caller_calls_secret_echo_as_stars_too() {
        let secret: &[&[u8]] = &[b"key load ", b"pin "];
        for (typed, echo) in [
            ("key load 1/3 aB|c", "key load ********"),
            ("pin 1", "pin *"),
            ("  key load ab", "  key load **"),
            ("xy|key load ab", "xy|key load **"),
            (" xy|pin ab", " xy|pin **"),
            // A space after the start is a part of the secret.
            ("pin  1", "pin **"),
            // The ones every console knows stay.
            ("password pw", "password **"),
            // Not one of them. Commands are in lower case.
            ("key loads ab", "key loads ab"),
            ("key load", "key load"),
            ("KEY LOAD ab", "KEY LOAD ab"),
            ("xyz|pin ab", "xyz|pin ab"),
            ("get pin ab", "get pin ab"),
        ] {
            let (shown, line) = typed_with(typed.as_bytes(), secret);
            assert_eq!(shown, echo, "{typed}");
            assert_eq!(line, typed.as_bytes());
        }
        assert_eq!(typed_with(b"pin 1", &[]).0, "pin 1");
    }

    #[test]
    fn backspace_over_the_start_of_a_secret_line_ends_the_stars() {
        // Two characters, then back over them and the space: `pin` alone is no secret line.
        let (shown, line) = typed_with(b"pin ab\x7F\x7F\x7Fs c", &[b"pin "]);
        assert_eq!(shown, "pin **\x08 \x08\x08 \x08\x08 \x08s c");
        assert_eq!(line, b"pins c");
        // And back into it.
        let (shown, line) = typed_with(b"pin a\x08\x08 bc", &[b"pin "]);
        assert_eq!(shown, "pin *\x08 \x08\x08 \x08 **");
        assert_eq!(line, b"pin bc");
    }

    #[test]
    fn a_secret_line_in_pieces_and_too_long_shows_nothing_of_the_secret() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<8>::new();
        for part in [&b"pi"[..], b"n", b" ", b"12", b"3456\r"] {
            feed(&mut io, part);
            if let Some(l) = ed.poll_input_with(&mut io, false, &[b"pin "]) {
                assert_eq!(
                    l,
                    ConsoleInput::Line(heapless::Vec::from_slice(b"pin 123").unwrap())
                );
            }
        }
        assert_eq!(io.output_str(), "pin ***");
    }

    #[test]
    fn secret_entry_prefixes() {
        assert!(is_secret_entry(b"set uplink.wifi.psk "));
        assert!(is_secret_entry(b"set uplink.mqtt.password x"));
        assert!(is_secret_entry(b"set mqtt12.password "));
        assert!(!is_secret_entry(b"set uplink.wifi.psk"));
        assert!(!is_secret_entry(b"set mqtt.password"));
        assert!(!is_secret_entry(b"set mqttx.password "));
        assert!(is_secret_entry(b"ab|set uplink.wifi.psk X"));
        assert!(is_secret_entry(b"  ab|set mqtt3.password "));
        assert!(!is_secret_entry(b"ab|set uplink.wifi.psk"));
        assert!(!is_secret_entry(b"abc|set uplink.wifi.psk x"));
        assert!(is_secret_entry(b"password hunter2"));
        assert!(is_secret_entry(b"set guest.password x"));
        assert!(is_secret_entry(b"set ro.password x"));
        assert!(is_secret_entry(b"set prv.key ab"));
        assert!(!is_secret_entry(b"password"));
        assert!(!is_secret_entry(b"set prv.key"));
        assert!(!is_secret_entry(b"get prv.key "));
        assert!(!is_secret_entry(b"set mqtt.password2 "));
        assert!(!is_secret_entry(b""));
    }

    /// Feeds `s` in paste mode and collects what comes out until the input runs dry.
    fn paste_all(s: &[u8]) -> Vec<ConsoleInput<256>> {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, s);
        core::iter::from_fn(|| ed.poll_input(&mut io, true)).collect()
    }

    fn line(s: &str) -> ConsoleInput<256> {
        ConsoleInput::Line(heapless::Vec::from_slice(s.as_bytes()).unwrap())
    }

    #[test]
    fn crlf_then_a_lone_cr_ends_an_empty_line_while_pasting() {
        // The hardware case: CRLF lines, then a lone CR for the closing empty line.
        assert_eq!(paste_all(b"A\r\nB\r\n\r"), [line("A"), line("B"), line("")]);
        // Outside a paste ZephCore's rule stands: the CR is another pair's tail.
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"A\r\n\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"A");
        assert!(ed.poll_line(&mut io).is_none());
    }

    #[test]
    fn paste_line_endings_cr_lf_crlf_lfcr_and_mixed() {
        let want = [line("A"), line("B"), line("")];
        for input in [
            &b"A\rB\r\r"[..],
            b"A\nB\n\n",
            b"A\r\nB\r\n\r\n",
            b"A\n\rB\n\r\n\r",
            b"A\r\nB\n\r\n",
            b"A\nB\r\n\n",
            b"A\rB\r\n\r",
        ] {
            assert_eq!(paste_all(input), want, "{input:?}");
        }
    }

    #[test]
    fn crlf_split_across_polls_collapses_while_pasting() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"A\r");
        assert_eq!(ed.poll_input(&mut io, true), Some(line("A")));
        assert_eq!(ed.poll_input(&mut io, true), None);
        feed(&mut io, b"\n\r");
        assert_eq!(ed.poll_input(&mut io, true), Some(line("")));
    }

    #[test]
    fn esc_and_ctrl_c_abort_a_paste_only() {
        assert_eq!(paste_all(b"AB\x1bC\r"), [ConsoleInput::Abort, line("C")]);
        assert_eq!(paste_all(b"\x03"), [ConsoleInput::Abort]);
        // Outside a paste they are ordinary bytes.
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"a\x1bb\r");
        assert_eq!(&ed.poll_line(&mut io).unwrap()[..], b"a\x1bb");
    }

    #[test]
    fn debug_hides_the_line() {
        let mut io = BufConsole::<512>::new();
        let mut ed = CliConsole::<256>::new();
        feed(&mut io, b"set mqtt.password hunter2");
        assert!(ed.poll_line(&mut io).is_none());
        assert!(!format!("{ed:?}").contains("hunter2"));
        assert_eq!(format!("{:?}", line("hunter2")), "Line { len: 7 }");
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
