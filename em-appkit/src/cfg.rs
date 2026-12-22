//! An app's id, its permissions and its description file, `APP.CFG`.
//!
//! ```text
//! # comment
//! api=1
//! id=SNAKE
//! name=Snake
//! version=1.2
//! permissions=fullscreen,messages.read
//! memory=256
//! ```
//!
//! - The file has 1 to [`CFG_MAX`] bytes, all `0x20..=0x7E` or line ends (LF or CRLF): no byte order
//!   mark, no tab, no NUL.
//! - A line is empty, starts with `#`, or is `key=value`, split at the first `=`. No space is
//!   trimmed.
//! - Each key comes at most once. `api`, `id`, `name` and `version` are required.
//!
//! | key | value |
//! |---|---|
//! | `api` | decimal 1..=65535, no leading zero |
//! | `id` | an [`AppId`], equal to the folder's name |
//! | `name` | 1..=24 of ASCII letters, digits, space, `-`, `_`, `.`; no space at either end, no two in a row |
//! | `version` | 1..=12 of ASCII letters, digits, `.`, `-` |
//! | `permissions` | the names in [`Perms`], separated by commas without spaces, none twice; at least one, or no such line |
//! | `memory` | decimal [`MEMORY_MIN_KIB`]`..=`[`MEMORY_MAX_KIB`], the app's whole block in KiB with its sources; the least when there is no such line |

/// The interface for apps that this firmware has: the highest `api=` it opens.
pub const API: u16 = 1;
/// The longest `APP.CFG`, bytes.
pub const CFG_MAX: usize = 1024;
/// The longest name of an app, bytes.
pub const NAME_MAX: usize = 24;
/// The longest version of an app, bytes.
pub const VERSION_MAX: usize = 12;
/// The least `memory` an app can ask for, and what it gets when it does not ask.
pub const MEMORY_MIN_KIB: u16 = 256;
/// The most `memory` an app can ask for.
pub const MEMORY_MAX_KIB: u16 = 1024;

/// An app's id, which is also its folder's 8.3 name: 1..=8 of `A-Z`, `0-9`, `_` and `-`, the first
/// a letter or a digit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct AppId([u8; 8]);

impl AppId {
    /// The id `s`, without padding; `None` when it breaks the rule above.
    pub fn new(s: &[u8]) -> Option<Self> {
        let good = |b: &u8| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-');
        if !s.first()?.is_ascii_alphanumeric() || !s.iter().all(good) {
            return None;
        }
        let mut id = [0; 8];
        id.get_mut(..s.len())?.copy_from_slice(s);
        Some(Self(id))
    }

    /// The id as text, without padding.
    pub fn as_str(&self) -> &str {
        let len = self.0.iter().position(|&b| b == 0).unwrap_or(self.0.len());
        // ASCII, as `new` checked.
        str::from_utf8(&self.0[..len]).unwrap_or_default()
    }

    /// The id with NULs up to 8 bytes, as records and the card's store use it.
    pub fn padded(&self) -> &[u8; 8] {
        &self.0
    }
}

/// What an app may do. The user gives permissions; an app's files only ask for them. Bits without
/// a meaning are never kept.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Perms(u16);

impl Perms {
    /// None.
    pub const NONE: Self = Self(0);
    /// `fullscreen`: draw on the whole screen.
    pub const FULLSCREEN: Self = Self(1);
    /// `contacts`: read the contact list.
    pub const CONTACTS: Self = Self(1 << 1);
    /// `channels`: read the channels' names.
    pub const CHANNELS: Self = Self(1 << 2);
    /// `messages.read`: read all messages, old and new.
    pub const MSG_READ: Self = Self(1 << 3);
    /// `messages.send`: ask the user to send a message.
    pub const MSG_SEND: Self = Self(1 << 4);

    const ALL: u16 = (1 << 5) - 1;

    /// The permissions with the bits `b`; `None` when one of them has no meaning.
    pub fn from_bits(b: u16) -> Option<Self> {
        (b & !Self::ALL == 0).then_some(Self(b))
    }

    /// The bits, as an approval record holds them.
    pub fn bits(self) -> u16 {
        self.0
    }

    /// Whether all of `p` are among these. Always so for [`Perms::NONE`].
    pub fn has(self, p: Self) -> bool {
        self.0 & p.0 == p.0
    }

    /// These and `p`.
    #[must_use]
    pub const fn with(self, p: Self) -> Self {
        Self(self.0 | p.0)
    }

    /// Those that are not in `old`: what an approval page marks as new.
    #[must_use]
    pub fn added(self, old: Self) -> Self {
        Self(self.0 & !old.0)
    }
}

/// A checked `APP.CFG`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Cfg {
    /// `id`, equal to the folder's name.
    pub id: AppId,
    /// `name`.
    pub name: heapless::String<NAME_MAX>,
    /// `version`.
    pub version: heapless::String<VERSION_MAX>,
    /// `permissions`: what the app asks for, not what it may do.
    pub perms: Perms,
    /// `memory`: the app's whole block, its sources included.
    pub memory_kib: u16,
}

/// Why an app on the card cannot be opened.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Broken {
    /// There is no `APP.CFG`.
    NoCfg,
    /// `APP.CFG` breaks a rule.
    BadCfg,
    /// There is no `MAIN.LUA`.
    NoMain,
    /// `id` is not the folder's name.
    IdMismatch,
    /// Two files have the same name, which only a damaged or crafted card can hold.
    DuplicateFile,
    /// More `.LUA` files than [`package::LUA_FILES_MAX`](crate::package::LUA_FILES_MAX), or too many
    /// entries in the folder.
    TooManyFiles,
    /// `APP.CFG` and the `.LUA` files are larger than
    /// [`package::CODE_MAX`](crate::package::CODE_MAX) together.
    TooBigCode,
    /// `memory` is more than [`MEMORY_MAX_KIB`].
    TooBigMemory,
    /// The sources leave less than [`package::HEAP_MIN`](crate::package::HEAP_MIN) of `memory`.
    CodeOverMemory,
    /// `api` is higher than [`API`], or a permission is asked for that this firmware knows and does
    /// not serve.
    NeedsNewer,
}

/// Reads the `APP.CFG` of the app in `folder`. `served` are the permissions this firmware can serve.
///
/// The checks come in this order: bytes and the shape of every line; `api`, where a higher one than
/// [`API`] is [`Broken::NeedsNewer`] whatever else the file holds; all other keys. Only then an
/// unknown key or permission is [`Broken::BadCfg`], and a known permission outside `served` is
/// [`Broken::NeedsNewer`].
///
/// # Errors
///
/// [`Broken::BadCfg`], [`Broken::NeedsNewer`], [`Broken::IdMismatch`] and [`Broken::TooBigMemory`].
pub fn parse(text: &[u8], folder: &AppId, served: Perms) -> Result<Cfg, Broken> {
    let _ = (text, folder, served);
    Err(Broken::BadCfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_follow_the_rule_for_folder_names() {
        for good in ["A", "7", "SNAKE", "A-B_C", "ABCDEFGH", "0_------"] {
            let id = AppId::new(good.as_bytes()).expect(good);
            assert_eq!(id.as_str(), good);
            assert_eq!(&id.padded()[..good.len()], good.as_bytes());
            assert!(id.padded()[good.len()..].iter().all(|&b| b == 0));
        }
        for bad in [
            "",
            "-A",
            "_A",
            "snake",
            "A B",
            "A.B",
            "ABCDEFGHI",
            "A\0",
            "A/B",
            "UTILIT~1",
            "\u{c4}",
        ] {
            assert_eq!(AppId::new(bad.as_bytes()), None, "{bad:?}");
        }
    }

    #[test]
    fn permissions_keep_known_bits_only() {
        let all = [
            Perms::FULLSCREEN,
            Perms::CONTACTS,
            Perms::CHANNELS,
            Perms::MSG_READ,
            Perms::MSG_SEND,
        ];
        for (i, p) in all.into_iter().enumerate() {
            assert_eq!(p.bits(), 1 << i, "the bits are stored in records");
            assert_eq!(Perms::from_bits(1 << i), Some(p));
        }
        assert_eq!(Perms::from_bits(0), Some(Perms::NONE));
        assert_eq!(Perms::from_bits(1 << 5), None);
        assert_eq!(Perms::from_bits(u16::MAX), None);
    }

    #[test]
    fn permissions_compare_as_sets() {
        let old = Perms::FULLSCREEN.with(Perms::CONTACTS);
        let new = Perms::FULLSCREEN.with(Perms::MSG_READ);
        assert!(old.has(Perms::CONTACTS) && !new.has(Perms::CONTACTS));
        assert!(!new.has(old), "all of them, not one");
        assert!(Perms::NONE.has(Perms::NONE) && !Perms::NONE.has(Perms::FULLSCREEN));
        assert_eq!(new.added(old), Perms::MSG_READ);
        assert_eq!(old.added(old), Perms::NONE);
    }
}
