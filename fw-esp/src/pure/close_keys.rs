//! The two keys that close an app, as holding the trackball does: Shift+$ on every keyboard, and
//! Alt+Backspace on one that can say which keys are down.
//!
//! The keyboard is a small computer of its own on the I2C bus ([`Keyboard`]). In **key mode** each read
//! gives one byte: the last key pressed, or 0. Shift+$ is the byte [`SHIFT_DOLLAR`], which nothing else
//! sends. Alt changes nothing about Backspace, so for that the firmware has to look at the keys: newer
//! keyboards (since June 2025) have a **raw mode**, in which a read gives five bytes, one for each column
//! of keys, with a bit for each key that is down.
//!
//! So after a Backspace, and only while an app has the screen, [`CloseKeys::poll`] switches to raw mode, reads the
//! five bytes and switches back:
//!
//! - Only [`ALT_BACKSPACE`] exactly closes the app. Everything else, and any error on the bus, is a plain
//!   Backspace. So is one whose keys were up again before the look, at most one poll after the press.
//! - Older keyboards ignore the command. Then the first byte read is the next key, if there is one, and it
//!   is handed on; what comes after it is not defined. The firmware stops asking after [`MISSES`] answers
//!   without a Backspace that is down, until the next app opens.
//! - One byte and four zeros may be either: such a key of an older keyboard, or keys that are down on a
//!   newer one. Before a keyboard has shown its raw mode, a printable character is then handed on, which on
//!   a newer keyboard may be one that nobody typed. Anything else is dropped: an Enter or a Shift+$ typed in
//!   that moment is lost, which is better than one nobody typed.
//! - A newer keyboard keeps a key that is typed during the look, and gives it in key mode.
//! - The keyboard must not stay in raw mode, where a read gives a column of keys, which could look like
//!   Shift+$. So the command for key mode is repeated until the keyboard has taken it, and no key is read
//!   before that. It is also sent at the start, because a restart may have come in the middle of a look, and
//!   whenever an app opens or closes: the keyboard's bus hardware acknowledges a command before its
//!   firmware has handled it, so an acknowledged one may still have been lost.

/// The byte of Shift+$.
pub const SHIFT_DOLLAR: u8 = 0x04;
/// The byte of Backspace.
const BACKSPACE: u8 = 0x08;

/// The command for raw mode.
const RAW_MODE: [u8; 1] = [0x03];
/// The command for key mode.
const KEY_MODE: [u8; 1] = [0x04];

/// The columns of keys in raw mode.
const COLUMNS: usize = 5;
/// What raw mode says when Alt and Backspace are down, and nothing else.
const ALT_BACKSPACE: [u8; COLUMNS] = [0x10, 0, 0, 0, BACKSPACE_DOWN];
/// Backspace in the last column.
const BACKSPACE_DOWN: u8 = 0x08;
/// A column has seven keys, so in raw mode this bit is never set. A bus nobody drives reads as ones.
const NO_KEY: u8 = 0x80;

/// So many answers in a row without a Backspace that is down, and none with one, mean that the keyboard has
/// no raw mode.
const MISSES: u8 = 5;
/// How often in a row the command for key mode is tried before keys are read without it, unless the keyboard
/// was told to go to raw mode. One that takes no command cannot be in raw mode, or is not there.
const KEY_MODE_TRIES: u8 = 20;

/// The keyboard on its bus.
pub trait Keyboard {
    /// Why a transfer failed.
    type Error;
    /// Sends a command.
    fn write(&mut self, bytes: &[u8]) -> Result<(), Self::Error>;
    /// Reads as many bytes as `buf` has.
    fn read(&mut self, buf: &mut [u8]) -> Result<(), Self::Error>;
}

/// What came from the keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pressed {
    /// The user wants the app closed.
    pub close: bool,
    /// The bytes of the keys to hand on, in this order; 0 is none.
    pub keys: [u8; 2],
}

/// Whether the keyboard has a raw mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawMode {
    /// Not known yet, after so many answers that did not show it.
    Unknown(u8),
    /// It has one.
    Yes,
    /// It does not seem to have one.
    No,
}

/// Reads the keyboard and finds the two keys (see the module documentation).
#[derive(Debug)]
pub struct CloseKeys {
    raw_mode: RawMode,
    /// An app was open at the last poll.
    open: bool,
    /// The keyboard has to be told to go to key mode.
    key_mode_due: bool,
    /// It may be in raw mode, because it was told so.
    was_raw: bool,
    /// How often in a row the command for key mode has failed.
    tries: u8,
}

impl CloseKeys {
    /// A keyboard of which nothing is known.
    pub const fn new() -> Self {
        Self {
            raw_mode: RawMode::Unknown(0),
            open: false,
            key_mode_due: true,
            was_raw: false,
            tries: 0,
        }
    }

    /// Whether the keyboard has a raw mode, as far as it is known.
    pub fn raw_mode(&self) -> RawMode {
        self.raw_mode
    }

    /// Reads the keyboard once. `open`: an app has the screen, so the two keys close it.
    ///
    /// # Errors
    ///
    /// Nothing could be read. The next poll goes on from there.
    pub fn poll<K: Keyboard>(&mut self, kb: &mut K, open: bool) -> Result<Pressed, K::Error> {
        if open != self.open {
            self.open = open;
            // In case the last one was acknowledged and lost.
            self.key_mode_due = true;
            if open && self.raw_mode == RawMode::No {
                // A few quick presses may have looked like a keyboard without it.
                self.raw_mode = RawMode::Unknown(0);
            }
        }
        if self.key_mode_due
            && let Err(e) = self.key_mode(kb)
            && (self.was_raw || self.tries < KEY_MODE_TRIES)
        {
            self.tries = self.tries.saturating_add(1);
            return Err(e);
        }
        let mut byte = [0];
        kb.read(&mut byte)?;
        Ok(match byte {
            [SHIFT_DOLLAR] if open => Pressed {
                close: true,
                ..Pressed::default()
            },
            [BACKSPACE] if open && !self.key_mode_due && self.raw_mode != RawMode::No => {
                self.look(kb)
            }
            [key] => Pressed {
                close: false,
                keys: [key, 0],
            },
        })
    }

    /// Tells the keyboard to go to key mode.
    fn key_mode<K: Keyboard>(&mut self, kb: &mut K) -> Result<(), K::Error> {
        kb.write(&KEY_MODE)?;
        self.key_mode_due = false;
        self.was_raw = false;
        self.tries = 0;
        Ok(())
    }

    /// Which keys are down, now that Backspace has come?
    fn look<K: Keyboard>(&mut self, kb: &mut K) -> Pressed {
        // The keyboard may have taken a command whose write failed.
        self.key_mode_due = true;
        self.was_raw = true;
        let mut answer = [0; COLUMNS];
        let answer = kb
            .write(&RAW_MODE)
            .and_then(|()| kb.read(&mut answer))
            .is_ok()
            .then_some(answer);
        // One that fails is repeated by the next poll, before it reads.
        let _ = self.key_mode(kb);
        let next = answer.map_or(0, |a| self.learn(&a));
        if answer == Some(ALT_BACKSPACE) || next == SHIFT_DOLLAR {
            return Pressed {
                close: true,
                ..Pressed::default()
            };
        }
        Pressed {
            close: false,
            keys: [BACKSPACE, next],
        }
    }

    /// Learns from an answer whether there is a raw mode. The key in it, or 0.
    fn learn(&mut self, answer: &[u8; COLUMNS]) -> u8 {
        let [first, rest @ ..] = *answer;
        // Not when it is one byte over and over: nobody holds down five keys that lie so.
        let repeated = first != 0 && rest == [first; COLUMNS - 1];
        let columns = !repeated && answer.iter().all(|c| c & NO_KEY == 0);
        if columns && answer[COLUMNS - 1] & BACKSPACE_DOWN != 0 {
            self.raw_mode = RawMode::Yes;
            return 0;
        }
        if let RawMode::Unknown(misses) = self.raw_mode {
            self.raw_mode = match misses + 1 {
                MISSES.. => RawMode::No,
                n => RawMode::Unknown(n),
            };
        }
        if first & NO_KEY != 0 {
            return 0;
        }
        if !columns {
            // An older keyboard's.
            return first;
        }
        // Either a key and nothing after it, or some keys that are down, which come as keys later. With a
        // keyboard that has shown its raw mode it is the latter. Else a printable character is taken for a
        // typed one, but nothing that does more than write: a lost Enter is better than an invented one.
        if self.raw_mode != RawMode::Yes && rest == [0; COLUMNS - 1] && first >= b' ' {
            first
        } else {
            0
        }
    }
}

impl Default for CloseKeys {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::vec::Vec;

    /// The byte of Enter.
    const ENTER: u8 = 0x0D;

    /// What a keyboard sends after its one byte when five are read.
    #[derive(Clone, Copy, Debug)]
    enum Tail {
        Ones,
        Zeros,
        /// The same byte again.
        Same,
    }

    /// A keyboard as its firmware does it: one key waits, and raw mode shows what is down.
    struct Fake {
        /// `None`: it has raw mode.
        old: Option<Tail>,
        raw: bool,
        key: u8,
        down: [u8; COLUMNS],
        /// Whether each of the next transfers fails, and whether the keyboard has it all the same.
        faults: VecDeque<(bool, bool)>,
        /// Typed when the command for raw mode comes.
        meanwhile: u8,
        commands: Vec<u8>,
    }

    impl Fake {
        fn new(old: Option<Tail>) -> Self {
            Self {
                old,
                raw: false,
                key: 0,
                down: [0; COLUMNS],
                faults: VecDeque::new(),
                meanwhile: 0,
                commands: Vec::new(),
            }
        }

        fn press(&mut self, key: u8, down: [u8; COLUMNS]) {
            self.key = key;
            self.down = down;
        }

        /// Alt+Backspace, held.
        fn alt_backspace(&mut self) {
            self.press(BACKSPACE, ALT_BACKSPACE);
        }

        fn fault(&mut self) -> (bool, bool) {
            self.faults.pop_front().unwrap_or((false, true))
        }
    }

    impl Keyboard for Fake {
        type Error = ();

        fn write(&mut self, bytes: &[u8]) -> Result<(), ()> {
            let (fails, taken) = self.fault();
            if taken {
                self.commands.extend(bytes);
                if bytes == RAW_MODE {
                    self.raw = self.old.is_none();
                    if self.meanwhile != 0 {
                        self.key = core::mem::take(&mut self.meanwhile);
                    }
                } else if bytes == KEY_MODE {
                    self.raw = false;
                }
            }
            if fails { Err(()) } else { Ok(()) }
        }

        fn read(&mut self, buf: &mut [u8]) -> Result<(), ()> {
            let (fails, taken) = self.fault();
            if !taken {
                return Err(());
            }
            if self.raw {
                buf.copy_from_slice(&self.down[..buf.len()]);
            } else {
                let key = core::mem::take(&mut self.key);
                buf.fill(match self.old {
                    Some(Tail::Zeros) => 0,
                    Some(Tail::Same) => key,
                    _ => 0xFF,
                });
                buf[0] = key;
            }
            if fails { Err(()) } else { Ok(()) }
        }
    }

    const OK: (bool, bool) = (false, true);
    const LOST: (bool, bool) = (true, false);
    /// It fails, but the keyboard has it.
    const HALF: (bool, bool) = (true, true);
    /// Acknowledged, but the keyboard's firmware never sees it.
    const IGNORED: (bool, bool) = (false, false);
    const CLOSE: Result<Pressed, ()> = Ok(Pressed {
        close: true,
        keys: [0, 0],
    });
    const TAILS: [Tail; 3] = [Tail::Ones, Tail::Zeros, Tail::Same];

    fn keys(a: u8, b: u8) -> Result<Pressed, ()> {
        Ok(Pressed {
            close: false,
            keys: [a, b],
        })
    }

    /// Past the first polls, with an app open.
    fn started(old: Option<Tail>) -> (CloseKeys, Fake) {
        let (mut c, mut kb) = (CloseKeys::new(), Fake::new(old));
        assert_eq!(c.poll(&mut kb, false), keys(0, 0));
        assert_eq!(kb.commands, KEY_MODE);
        assert_eq!(c.poll(&mut kb, true), keys(0, 0));
        kb.commands.clear();
        (c, kb)
    }

    #[test]
    fn shift_dollar_closes_an_app_on_every_keyboard() {
        for old in [None, Some(Tail::Ones), Some(Tail::Zeros), Some(Tail::Same)] {
            let (mut c, mut kb) = started(old);
            kb.press(SHIFT_DOLLAR, [0x40, 0, 0, 0, 0x10]);
            assert_eq!(c.poll(&mut kb, true), CLOSE);
            assert_eq!(c.poll(&mut kb, true), keys(0, 0));
            assert!(kb.commands.is_empty(), "nothing has to be asked");
            // Without an app it is a key as ever.
            kb.press(SHIFT_DOLLAR, [0; COLUMNS]);
            assert_eq!(c.poll(&mut kb, false), keys(SHIFT_DOLLAR, 0));
        }
    }

    #[test]
    fn alt_backspace_closes_an_app() {
        let (mut c, mut kb) = started(None);
        kb.alt_backspace();
        assert_eq!(c.poll(&mut kb, true), CLOSE);
        assert_eq!(kb.commands, [0x03, 0x04]);
        assert!(!kb.raw);
        assert_eq!(c.raw_mode(), RawMode::Yes);
        assert_eq!(c.poll(&mut kb, true), keys(0, 0));
    }

    #[test]
    fn without_an_app_nothing_is_asked() {
        let (mut c, mut kb) = started(None);
        assert_eq!(c.poll(&mut kb, false), keys(0, 0));
        kb.commands.clear();
        kb.alt_backspace();
        assert_eq!(c.poll(&mut kb, false), keys(BACKSPACE, 0));
        assert!(kb.commands.is_empty());
    }

    #[test]
    fn key_mode_is_sent_again_whenever_an_app_opens_or_closes() {
        let (mut c, mut kb) = started(None);
        for open in [false, true, false] {
            for _ in 0..3 {
                assert_eq!(c.poll(&mut kb, open), keys(0, 0));
            }
            assert_eq!(kb.commands, KEY_MODE, "once");
            kb.commands.clear();
        }
        for (before, after) in [(true, false), (false, true)] {
            let (mut c, mut kb) = started(None);
            // Both transfers of the look work, and the command that ends it is acknowledged and lost.
            kb.alt_backspace();
            kb.faults.extend([OK, OK, OK, IGNORED]);
            assert_eq!(c.poll(&mut kb, true), CLOSE);
            assert_eq!(c.poll(&mut kb, before).map(|p| p.close), Ok(false));
            kb.raw = true;
            // Sym is down, which would read like Shift+$.
            kb.press(b'x', [SHIFT_DOLLAR, 0, 0, 0, 0]);
            // The keyboard is not read before it has taken the command.
            kb.faults.push_back(LOST);
            assert_eq!(c.poll(&mut kb, after), Err(()));
            assert_eq!(c.poll(&mut kb, after), keys(b'x', 0));
            assert!(!kb.raw);
        }
    }

    #[test]
    fn any_other_keys_with_backspace_are_a_plain_one() {
        let (mut c, mut kb) = started(None);
        for down in [
            // Alone, and up again already; Alt alone, as Backspace went up first.
            [0, 0, 0, 0, 8],
            [0; COLUMNS],
            [0x10, 0, 0, 0, 0],
            // With one more key.
            [0x11, 0, 0, 0, 8],
            [0x10, 0x40, 0, 0, 8],
            [0x10, 0, 0, 0, 0x18],
            // Keys whose column looks like Shift+$, Backspace or a letter.
            [0x04, 0, 0, 0, 0],
            [0x08, 0, 0, 0, 0],
            [0x61, 0, 0, 0, 8],
        ] {
            kb.press(BACKSPACE, down);
            assert_eq!(c.poll(&mut kb, true), keys(BACKSPACE, 0), "{down:?}");
            assert_eq!(c.poll(&mut kb, true), keys(0, 0));
        }
    }

    #[test]
    fn keys_that_are_down_never_close_an_app_before_the_raw_mode_is_known() {
        for column in 0..0x80 {
            let (mut c, mut kb) = started(None);
            kb.press(BACKSPACE, [column, 0, 0, 0, 0]);
            let got = c.poll(&mut kb, true).expect("it answers");
            assert!(!got.close, "{column:#x}");
            // What reads like a printable character is handed on, although nobody typed it: from an older
            // keyboard it would be a typed one.
            let extra = if column >= b' ' { column } else { 0 };
            assert_eq!(got.keys, [BACKSPACE, extra]);
        }
    }

    #[test]
    fn a_key_typed_during_the_look_is_not_lost() {
        // A newer keyboard keeps it.
        let (mut c, mut kb) = started(None);
        kb.press(BACKSPACE, [0, 0, 0, 0, 8]);
        kb.meanwhile = b'k';
        assert_eq!(c.poll(&mut kb, true), keys(BACKSPACE, 0));
        assert_eq!(c.poll(&mut kb, true), keys(b'k', 0));
        // An older one gives it instead of the keys that are down.
        for tail in TAILS {
            for key in b' '..0x7F {
                assert_eq!(typed_during_the_look(tail, key), keys(BACKSPACE, key));
            }
        }
        for tail in [Tail::Ones, Tail::Same] {
            assert_eq!(typed_during_the_look(tail, ENTER), keys(BACKSPACE, ENTER));
            assert_eq!(typed_during_the_look(tail, SHIFT_DOLLAR), CLOSE);
        }
    }

    #[test]
    fn enter_and_shift_dollar_are_lost_where_they_may_be_keys_that_are_down() {
        for key in [ENTER, SHIFT_DOLLAR] {
            let got = typed_during_the_look(Tail::Zeros, key);
            assert_eq!(got, keys(BACKSPACE, 0), "{key:#x}");
        }
    }

    /// What an older keyboard's answer to the look is taken for.
    fn typed_during_the_look(tail: Tail, key: u8) -> Result<Pressed, ()> {
        let (mut c, mut kb) = started(Some(tail));
        kb.alt_backspace();
        kb.meanwhile = key;
        let got = c.poll(&mut kb, true);
        assert_eq!(c.raw_mode(), RawMode::Unknown(1));
        got
    }

    #[test]
    fn a_keyboard_without_raw_mode_is_soon_left_alone() {
        for tail in TAILS {
            let (mut c, mut kb) = started(Some(tail));
            for _ in 0..50 {
                kb.alt_backspace();
                assert_eq!(c.poll(&mut kb, true), keys(BACKSPACE, 0));
                assert_eq!(c.poll(&mut kb, true), keys(0, 0));
            }
            assert_eq!(kb.commands.len(), 2 * usize::from(MISSES), "{tail:?}");
            assert_eq!(c.raw_mode(), RawMode::No);
            // The next app asks anew.
            assert_eq!(c.poll(&mut kb, false), keys(0, 0));
            kb.alt_backspace();
            assert_eq!(c.poll(&mut kb, true), keys(BACKSPACE, 0));
            assert_eq!(c.raw_mode(), RawMode::Unknown(1));
        }
    }

    #[test]
    fn one_that_has_shown_its_raw_mode_is_always_asked() {
        let (mut c, mut kb) = started(None);
        kb.press(BACKSPACE, [0, 0, 0, 0, 8]);
        assert_eq!(c.poll(&mut kb, true), keys(BACKSPACE, 0));
        for _ in 0..50 {
            kb.press(BACKSPACE, [0; COLUMNS]);
            assert_eq!(c.poll(&mut kb, true), keys(BACKSPACE, 0));
        }
        kb.alt_backspace();
        assert_eq!(c.poll(&mut kb, true), CLOSE);
    }

    #[test]
    fn an_error_at_any_step_is_a_plain_backspace_and_ends_in_key_mode() {
        for bad in [LOST, HALF] {
            for step in 0..2 {
                let (mut c, mut kb) = started(None);
                kb.alt_backspace();
                kb.faults.push_back(OK);
                kb.faults.extend([OK; 2].iter().take(step));
                kb.faults.push_back(bad);
                assert_eq!(c.poll(&mut kb, true), keys(BACKSPACE, 0));
                assert!(!kb.raw, "{bad:?} at {step}");
                kb.press(b'x', [1; COLUMNS]);
                assert_eq!(c.poll(&mut kb, true), keys(b'x', 0));
            }
        }
    }

    #[test]
    fn nothing_is_read_before_the_keyboard_is_back_in_key_mode() {
        let (mut c, mut kb) = started(None);
        kb.alt_backspace();
        // The look itself works, and then the keyboard takes nothing for long.
        kb.faults.extend([OK, OK, OK, LOST]);
        assert_eq!(c.poll(&mut kb, true), CLOSE);
        assert!(kb.raw);
        // Sym is down, which reads like Shift+$.
        kb.down = [0x04, 0, 0, 0, 0];
        for _ in 0..1_000 {
            kb.faults.push_back(LOST);
            assert_eq!(c.poll(&mut kb, true), Err(()));
            assert!(kb.faults.is_empty(), "one try in a poll");
        }
        kb.key = b'x';
        assert_eq!(c.poll(&mut kb, true), keys(b'x', 0));
        assert!(!kb.raw);
    }

    #[test]
    fn a_restart_in_the_middle_of_a_look_leaves_key_mode_behind() {
        let mut kb = Fake::new(None);
        kb.raw = true;
        kb.press(b'x', [0x04, 0, 0, 0, 0]);
        let mut c = CloseKeys::new();
        // It is slow to answer after the restart.
        kb.faults.extend([LOST, LOST]);
        assert_eq!(c.poll(&mut kb, false), Err(()));
        assert_eq!(c.poll(&mut kb, false), Err(()));
        assert_eq!(c.poll(&mut kb, false), keys(b'x', 0));
    }

    #[test]
    fn a_keyboard_that_takes_no_commands_still_types() {
        let mut kb = Fake::new(Some(Tail::Ones));
        let mut c = CloseKeys::new();
        for _ in 0..KEY_MODE_TRIES {
            kb.faults.push_back(LOST);
            assert_eq!(c.poll(&mut kb, false), Err(()));
        }
        for key in [b'x', BACKSPACE] {
            kb.key = key;
            kb.faults.push_back(LOST);
            assert_eq!(c.poll(&mut kb, true), keys(key, 0));
        }
        kb.key = SHIFT_DOLLAR;
        kb.faults.push_back(LOST);
        assert_eq!(c.poll(&mut kb, true), CLOSE);
        assert!(kb.commands.is_empty());
    }

    #[test]
    fn a_keyboard_that_is_absent_and_comes_later_works() {
        let mut kb = Fake::new(None);
        let mut c = CloseKeys::new();
        for _ in 0..200 {
            kb.faults.extend([LOST; 2]);
            assert_eq!(c.poll(&mut kb, true), Err(()));
            kb.faults.clear();
        }
        kb.alt_backspace();
        assert_eq!(c.poll(&mut kb, true), CLOSE);
    }
}
