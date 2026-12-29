//! What an app can ask the firmware: the number of each operation, the permission it needs, and the
//! status of an answer.
//!
//! A number and its fields never change their meaning. A result may get new fields; a new operation
//! or permission raises [`API`](crate::cfg::API) by one.

use crate::cfg::Perms;

/// `ui.page{items=, back=}`: true. Replaces the page.
pub const UI_PAGE: u16 = 0x0101;
/// `ui.dialog{text=, buttons=, on_pick=}`: true. At most 200 characters of text and 1..=3 buttons of
/// at most 16.
pub const UI_DIALOG: u16 = 0x0102;
/// `ui.value(id)`: a string, or [`Status::NotFound`].
pub const UI_VALUE: u16 = 0x0103;
/// `store.get(key)`: a string or nil.
pub const STORE_GET: u16 = 0x0201;
/// `store.set(key, value or nil)`: true, or [`Status::Full`], [`Status::TooBig`],
/// [`Status::NoCard`], [`Status::Failed`].
pub const STORE_SET: u16 = 0x0202;
/// `store.keys()`: an array of strings.
pub const STORE_KEYS: u16 = 0x0203;
/// `store.saved()`: whether everything is on the card.
pub const STORE_SAVED: u16 = 0x0204;
/// `assets.read(name [, offset [, len]])`: a string, empty at the end. `len` is 1..=16384, and 16384
/// when it is left out; the case of letters does not matter.
pub const ASSETS_READ: u16 = 0x0301;
/// `node.info()`: a map. Never the public key, the PIN, the position or the last node heard.
pub const NODE_INFO: u16 = 0x0401;
/// `contacts.list([from])`: at most 32, then the next `from` or nil.
pub const CONTACTS_LIST: u16 = 0x0501;
/// `channels.list()`: an array of maps.
pub const CHANNELS_LIST: u16 = 0x0601;
/// `messages.list(chat [, before])`: at most 8, the oldest first.
pub const MESSAGES_LIST: u16 = 0x0701;
/// `messages.since([id])`: at most 8, the id for the next call, and whether some are lost.
pub const MESSAGES_SINCE: u16 = 0x0702;
/// `messages.on(fn or nil)`: true.
pub const MESSAGES_ON: u16 = 0x0703;
/// `send.ask{chat=, text=, done=}`: true. It only asks: the user confirms each message on a page of
/// the firmware.
pub const SEND_ASK: u16 = 0x0801;
/// `location.get()`: a map with `on`, `fix`, `sats` and, with the GPS on and a position, `lat`, `lon`
/// (millionths of a degree) and `age` (seconds); or [`Status::NotFound`] without a GPS.
pub const LOCATION_GET: u16 = 0x0901;
/// `sound.play(notes)`: true. 1..=32 notes of `{Hz, ms}`.
pub const SOUND_PLAY: u16 = 0x0A01;
/// `sound.stop()`: true.
pub const SOUND_STOP: u16 = 0x0A02;

/// The permission an operation needs, [`Perms::NONE`] for none. `None`: there is no such operation,
/// and the answer is [`Status::Unsupported`]. Ask this before anything of a request is read.
pub const fn permission(op: u16) -> Option<Perms> {
    Some(match op {
        UI_PAGE | UI_DIALOG | UI_VALUE => Perms::NONE,
        STORE_GET | STORE_SET | STORE_KEYS | STORE_SAVED => Perms::NONE,
        ASSETS_READ | NODE_INFO => Perms::NONE,
        CONTACTS_LIST => Perms::CONTACTS,
        CHANNELS_LIST => Perms::CHANNELS,
        MESSAGES_LIST | MESSAGES_SINCE | MESSAGES_ON => Perms::MSG_READ,
        SEND_ASK => Perms::MSG_SEND,
        LOCATION_GET => Perms::LOCATION,
        SOUND_PLAY | SOUND_STOP => Perms::SOUND,
        _ => return None,
    })
}

/// How a call went. [`Status::Denied`] and [`Status::BadArgument`] raise an error in the app; every
/// other one but [`Status::Ok`] gives it `nil` and the word.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Status {
    /// Done; the reply is the result.
    Ok = 0,
    /// The app has no permission for it.
    Denied = 1,
    /// An argument is missing or wrong.
    BadArgument = 2,
    /// There is no such thing.
    NotFound = 3,
    /// Something is longer than allowed.
    TooBig = 4,
    /// There is no room left.
    Full = 5,
    /// Not now; the app may try again.
    Busy = 6,
    /// There is no card.
    NoCard = 7,
    /// Switched off until the app is opened again.
    Off = 8,
    /// This firmware has no such operation.
    Unsupported = 9,
    /// It did not work.
    Failed = 10,
    /// The text cannot be sent as it is.
    Text = 11,
    /// Too soon after the last time.
    Wait = 12,
}

impl Status {
    /// The number in a reply.
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// What the app gets beside `nil`; `None` where it does not get `nil`.
    pub const fn word(self) -> Option<&'static str> {
        Some(match self {
            Self::Ok | Self::Denied | Self::BadArgument => return None,
            Self::NotFound => "not found",
            Self::TooBig => "too big",
            Self::Full => "full",
            Self::Busy => "busy",
            Self::NoCard => "no card",
            Self::Off => "off",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
            Self::Text => "text",
            Self::Wait => "wait",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_the_operations_of_the_table_exist() {
        let table = [
            (0x0101, Perms::NONE),
            (0x0102, Perms::NONE),
            (0x0103, Perms::NONE),
            (0x0201, Perms::NONE),
            (0x0202, Perms::NONE),
            (0x0203, Perms::NONE),
            (0x0204, Perms::NONE),
            (0x0301, Perms::NONE),
            (0x0401, Perms::NONE),
            (0x0501, Perms::CONTACTS),
            (0x0601, Perms::CHANNELS),
            (0x0701, Perms::MSG_READ),
            (0x0702, Perms::MSG_READ),
            (0x0703, Perms::MSG_READ),
            (0x0801, Perms::MSG_SEND),
            (0x0901, Perms::LOCATION),
            (0x0A01, Perms::SOUND),
            (0x0A02, Perms::SOUND),
        ];
        for op in 0..=u16::MAX {
            let want = table.iter().find(|t| t.0 == op).map(|t| t.1);
            assert_eq!(permission(op), want, "{op:#06x}");
        }
    }

    #[test]
    fn status_numbers_and_words_are_those_apps_know() {
        let table = [
            (Status::Ok, None),
            (Status::Denied, None),
            (Status::BadArgument, None),
            (Status::NotFound, Some("not found")),
            (Status::TooBig, Some("too big")),
            (Status::Full, Some("full")),
            (Status::Busy, Some("busy")),
            (Status::NoCard, Some("no card")),
            (Status::Off, Some("off")),
            (Status::Unsupported, Some("unsupported")),
            (Status::Failed, Some("failed")),
            (Status::Text, Some("text")),
            (Status::Wait, Some("wait")),
        ];
        for (code, (status, word)) in (0..).zip(table) {
            assert_eq!((status.code(), status.word()), (code, word));
        }
    }
}
