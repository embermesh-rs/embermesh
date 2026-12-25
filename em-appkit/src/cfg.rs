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
//!   trimmed. The last line needs no line end.
//! - Each key comes at most once. `api`, `id`, `name` and `version` are required.
//!
//! | key | value |
//! |---|---|
//! | `api` | decimal 1..=65535, no leading zero |
//! | `id` | an [`AppId`], equal to the folder's name |
//! | `name` | 1..=24 of ASCII letters, digits, space, `-`, `_`, `.`; no space at either end, no two in a row |
//! | `version` | 1..=12 of ASCII letters, digits, `.`, `-` |
//! | `permissions` | the names in [`Perms`], separated by commas without spaces, none twice; at least one, or no such line |
//! | `memory` | decimal [`MEMORY_MIN_KIB`]`..=`[`MEMORY_MAX_KIB`], the app's whole block in KiB with its sources; the least when there is no such line. No leading zero |

/// The interface for apps that this firmware has: the highest `api=` it opens.
///
/// 2 added the permissions `background`, `sound` and `location`. An app that asks for one of them
/// must say `api=2` or higher; with a lower `api` its `APP.CFG` is refused.
pub const API: u16 = 2;
/// The `api` that added [`Perms::BACKGROUND`], [`Perms::SOUND`] and [`Perms::LOCATION`].
const API_NEW_PERMS: u32 = 2;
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

    /// `background`: go on running after the user leaves the app.
    pub const BACKGROUND: Self = Self(1 << 5);
    /// `sound`: play tones.
    pub const SOUND: Self = Self(1 << 6);
    /// `location`: read the device's position.
    pub const LOCATION: Self = Self(1 << 7);

    /// Every permission there is.
    pub const ALL: Self = Self((1 << 8) - 1);

    /// The permissions that an app needs `api=2` or higher for.
    const SINCE_API_2: Self = Self::BACKGROUND.with(Self::SOUND).with(Self::LOCATION);

    /// The permission `APP.CFG` calls `name`.
    fn from_name(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"fullscreen" => Self::FULLSCREEN,
            b"contacts" => Self::CONTACTS,
            b"channels" => Self::CHANNELS,
            b"messages.read" => Self::MSG_READ,
            b"messages.send" => Self::MSG_SEND,
            b"background" => Self::BACKGROUND,
            b"sound" => Self::SOUND,
            b"location" => Self::LOCATION,
            _ => return None,
        })
    }

    /// The value of a `permissions` line: every name known, none twice.
    fn from_list(list: &[u8]) -> Option<Self> {
        list.split(|&b| b == b',')
            .try_fold(Self::NONE, |all, name| {
                let p = Self::from_name(name)?;
                (!all.has(p)).then_some(all.with(p))
            })
    }

    /// The permissions with the bits `b`; `None` when one of them has no meaning.
    pub fn from_bits(b: u16) -> Option<Self> {
        (b & !Self::ALL.0 == 0).then_some(Self(b))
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
/// Where more than one of the last checks fails, the order of the lines does not matter: the result is
/// the first of `BadCfg`, `IdMismatch`, `TooBigMemory` and `NeedsNewer`.
///
/// # Errors
///
/// [`Broken::BadCfg`], [`Broken::NeedsNewer`], [`Broken::IdMismatch`] and [`Broken::TooBigMemory`].
pub fn parse(text: &[u8], folder: &AppId, served: Perms) -> Result<Cfg, Broken> {
    if text.is_empty() || text.len() > CFG_MAX || !lines(text).all(well_formed) {
        return Err(Broken::BadCfg);
    }
    let api = match only(text, b"api").and_then(decimal) {
        Some(api) if api <= u32::from(API) => api,
        Some(api) if api <= u32::from(u16::MAX) => return Err(Broken::NeedsNewer),
        _ => return Err(Broken::BadCfg),
    };
    read(text, api, folder, served).unwrap_or(Err(Broken::BadCfg))
}

/// The checks that come after `api`. `None` is [`Broken::BadCfg`].
fn read(text: &[u8], api: u32, folder: &AppId, served: Perms) -> Option<Result<Cfg, Broken>> {
    let (mut id, mut name, mut version, mut perms, mut memory) = (None, None, None, None, None);
    for (key, value) in entries(text) {
        // Every value is `Some` once its line was read, so a second line shows.
        let again = match key {
            b"api" => false,
            b"id" => id.replace(AppId::new(value)?).is_some(),
            b"name" => name.replace(app_name(value)?).is_some(),
            b"version" => version.replace(app_version(value)?).is_some(),
            b"permissions" => perms.replace(Perms::from_list(value)?).is_some(),
            b"memory" => memory.replace(decimal(value)?).is_some(),
            _ => return None,
        };
        if again {
            return None;
        }
    }
    let (id, name, version) = (id?, name?, version?);
    let perms = perms.unwrap_or(Perms::NONE);
    // An older app cannot ask for what its `api` did not have, so no old app gains a permission.
    if api < API_NEW_PERMS && perms.0 & Perms::SINCE_API_2.0 != 0 {
        return None;
    }
    let memory = memory.unwrap_or(u32::from(MEMORY_MIN_KIB));
    if memory < u32::from(MEMORY_MIN_KIB) {
        return None;
    }
    Some(if id != *folder {
        Err(Broken::IdMismatch)
    } else if memory > u32::from(MEMORY_MAX_KIB) {
        Err(Broken::TooBigMemory)
    } else if !served.has(perms) {
        Err(Broken::NeedsNewer)
    } else {
        Ok(Cfg {
            id,
            name,
            version,
            perms,
            // At most `MEMORY_MAX_KIB`, as checked above.
            memory_kib: memory as u16,
        })
    })
}

/// The lines, without LF or CRLF. A CR anywhere else stays, and is no allowed byte.
fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split_inclusive(|&b| b == b'\n')
        .map(|l| match l.strip_suffix(b"\n") {
            Some(l) => l.strip_suffix(b"\r").unwrap_or(l),
            None => l,
        })
}

fn is_comment(line: &[u8]) -> bool {
    line.is_empty() || line.starts_with(b"#")
}

fn well_formed(line: &[u8]) -> bool {
    line.iter().all(|b| matches!(b, 0x20..=0x7e)) && (is_comment(line) || split(line).is_some())
}

/// Key and value.
fn split(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = line.iter().position(|&b| b == b'=')?;
    Some((line.get(..at)?, line.get(at + 1..)?))
}

fn entries(text: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    lines(text).filter(|l| !is_comment(l)).filter_map(split)
}

/// The value of `key`, when there is exactly one.
fn only<'a>(text: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut all = entries(text).filter(|e| e.0 == key);
    let (_, value) = all.next()?;
    all.next().is_none().then_some(value)
}

/// A decimal number from 1, without a leading zero. One that is too large for the type gives the
/// largest.
fn decimal(s: &[u8]) -> Option<u32> {
    if s.is_empty() || s.starts_with(b"0") {
        return None;
    }
    s.iter().try_fold(0u32, |n, b| {
        let digit = b.is_ascii_digit().then(|| u32::from(b - b'0'))?;
        Some(n.saturating_mul(10).saturating_add(digit))
    })
}

/// `s` as the name of an app, if it is one.
pub(crate) fn app_name(s: &[u8]) -> Option<heapless::String<NAME_MAX>> {
    let good = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.');
    let spaces = s.starts_with(b" ") || s.ends_with(b" ") || s.windows(2).any(|w| w == b"  ");
    if s.is_empty() || spaces || !s.iter().all(good) {
        return None;
    }
    str::from_utf8(s).ok()?.try_into().ok()
}

/// `s` as the version of an app, if it is one.
pub(crate) fn app_version(s: &[u8]) -> Option<heapless::String<VERSION_MAX>> {
    let good = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-');
    if s.is_empty() || !s.iter().all(good) {
        return None;
    }
    str::from_utf8(s).ok()?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;
    use alloc::vec::Vec;

    use super::*;
    use crate::test_rng::Rng;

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
            Perms::BACKGROUND,
            Perms::SOUND,
            Perms::LOCATION,
        ];
        for (i, p) in all.into_iter().enumerate() {
            assert_eq!(p.bits(), 1 << i, "the bits are stored in records");
            assert_eq!(Perms::from_bits(1 << i), Some(p));
        }
        assert_eq!(Perms::from_bits(0), Some(Perms::NONE));
        assert_eq!(Perms::from_bits(1 << 8), None);
        assert_eq!(Perms::from_bits(0xFF), Some(Perms::ALL));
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
    const ALL: Perms = Perms::ALL;

    fn snake() -> AppId {
        AppId::new(b"SNAKE").expect("an id")
    }

    fn parse_all(text: &str) -> Result<Cfg, Broken> {
        parse(text.as_bytes(), &snake(), ALL)
    }

    /// The least file (`api=2`), and `more`.
    fn with(more: &str) -> String {
        format!("api=2\nid=SNAKE\nname=Snake\nversion=1.2\n{more}")
    }

    /// The least file with another line for `key`.
    fn instead(key: &str, line: &str) -> String {
        with("")
            .lines()
            .map(|l| if l.starts_with(key) { line } else { l })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_full_file_is_read() {
        let text = "# comment\n\napi=1\nid=SNAKE\nname=Snake\nversion=1.2\n\
                    permissions=fullscreen,messages.read\nmemory=300\n";
        let want = Cfg {
            id: snake(),
            name: "Snake".try_into().expect("short"),
            version: "1.2".try_into().expect("short"),
            perms: Perms::FULLSCREEN.with(Perms::MSG_READ),
            memory_kib: 300,
        };
        assert_eq!(parse_all(text), Ok(want.clone()));
        assert_eq!(parse_all(&text.replace('\n', "\r\n")), Ok(want.clone()));
        assert_eq!(parse_all(text.trim_end()), Ok(want.clone()));
        let turned: Vec<&str> = text.lines().rev().collect();
        assert_eq!(parse_all(&turned.join("\n")), Ok(want));
    }

    #[test]
    fn what_can_be_left_out_has_a_default() {
        let cfg = parse_all(&with("")).expect("good");
        assert_eq!((cfg.perms, cfg.memory_kib), (Perms::NONE, MEMORY_MIN_KIB));
    }

    #[test]
    fn every_required_key_is_required() {
        for key in ["api", "id", "name", "version"] {
            let text = instead(key, "");
            assert_eq!(parse_all(&text), Err(Broken::BadCfg), "{text:?}");
        }
    }

    #[test]
    fn no_key_comes_twice() {
        let all = with("permissions=contacts\nmemory=256\n");
        assert!(parse_all(&all).is_ok());
        for line in all.lines() {
            assert_eq!(
                parse_all(&format!("{all}{line}\n")),
                Err(Broken::BadCfg),
                "{line}"
            );
        }
        assert_eq!(
            parse_all(&with("api=2")),
            Err(Broken::BadCfg),
            "no api to go by"
        );
    }

    #[test]
    fn only_plain_bytes_and_whole_line_ends_are_allowed() {
        for b in 0..=u8::MAX {
            let mut text = with("# ").into_bytes();
            text.extend([b, b'x', b'=']);
            let good = matches!(b, b'\n' | 0x20..=0x7e);
            let got = parse(&text, &snake(), ALL);
            // After a line end, "x=" is an unknown key.
            assert_eq!(got.is_ok(), good && b != b'\n', "{b:#04x}");
        }
        for bad in ["memory=256\r", "\r\r\n", "\r", "\u{feff}", "#\t"] {
            assert_eq!(parse_all(&with(bad)), Err(Broken::BadCfg), "{bad:?}");
        }
        let marked = format!("\u{feff}{}", with(""));
        assert_eq!(parse_all(&marked), Err(Broken::BadCfg));
    }

    #[test]
    fn a_line_has_a_known_key_and_no_space_is_trimmed() {
        for bad in [
            "memory",
            "=",
            "=256",
            " memory=256",
            "memory =256",
            "memory= 256",
            "memory=256 ",
            "Memory=256",
            "author=me",
            " ",
            " # comment",
        ] {
            assert_eq!(parse_all(&with(bad)), Err(Broken::BadCfg), "{bad:?}");
        }
        assert!(parse_all(&with("#=\n#\n##api=9\n\n")).is_ok());
        assert_eq!(parse_all(&instead("name", "name=a=b")), Err(Broken::BadCfg));
    }

    #[test]
    fn a_file_has_1_to_1024_bytes() {
        assert_eq!(parse_all(""), Err(Broken::BadCfg));
        let start = with("#");
        for (len, good) in [(CFG_MAX, true), (CFG_MAX + 1, false)] {
            let text = format!("{start}{}", "x".repeat(len - start.len()));
            assert_eq!(text.len(), len);
            assert_eq!(parse_all(&text).is_ok(), good, "{len}");
        }
    }

    #[test]
    fn a_newer_api_wins_over_everything_but_a_file_that_is_no_text() {
        for (api, want) in [
            ("3", Broken::NeedsNewer),
            ("65535", Broken::NeedsNewer),
            ("65536", Broken::BadCfg),
            ("99999999999999999999", Broken::BadCfg),
            ("0", Broken::BadCfg),
            ("01", Broken::BadCfg),
            ("+1", Broken::BadCfg),
            ("-1", Broken::BadCfg),
            ("1.0", Broken::BadCfg),
            ("", Broken::BadCfg),
        ] {
            assert_eq!(
                parse_all(&instead("api", &format!("api={api}"))),
                Err(want),
                "{api:?}"
            );
        }
        for rest in [
            "",
            "new=1",
            "id=OTHER",
            "id=a\nid=b",
            "memory=9999\nname=",
            "permissions=fly",
        ] {
            let text = format!("{rest}\napi=3\n");
            assert_eq!(parse_all(&text), Err(Broken::NeedsNewer), "{text:?}");
        }
        for shape in ["what", "a=\u{e4}", "a=\0"] {
            let text = format!("api=3\n{shape}");
            assert_eq!(parse_all(&text), Err(Broken::BadCfg), "{text:?}");
        }
    }

    #[test]
    fn the_id_is_the_folders() {
        assert_eq!(
            parse_all(&instead("id", "id=SNAKE2")),
            Err(Broken::IdMismatch)
        );
        for bad in ["id=snake", "id=", "id=SNAKESNAK", "id=SNAKE "] {
            assert_eq!(parse_all(&instead("id", bad)), Err(Broken::BadCfg), "{bad}");
        }
    }

    #[test]
    fn names_and_versions_keep_their_rules() {
        let n24 = "n".repeat(NAME_MAX);
        for good in ["a", "7", "-", ".", "My Game 2.0_b-1", n24.as_str()] {
            let cfg = parse_all(&instead("name", &format!("name={good}"))).expect(good);
            assert_eq!(cfg.name, good);
        }
        let n25 = "n".repeat(NAME_MAX + 1);
        for bad in ["", " ", " a", "a ", "a  b", "a/b", "a'b", "a,b", &n25] {
            let got = parse_all(&instead("name", &format!("name={bad}")));
            assert_eq!(got, Err(Broken::BadCfg), "{bad:?}");
        }
        for good in ["1", "1.2.3-beta", "123456789012"] {
            let cfg = parse_all(&instead("version", &format!("version={good}"))).expect(good);
            assert_eq!(cfg.version, good);
        }
        for bad in ["", "1 2", "1_2", "1+2", "1234567890123"] {
            let got = parse_all(&instead("version", &format!("version={bad}")));
            assert_eq!(got, Err(Broken::BadCfg), "{bad:?}");
        }
    }

    #[test]
    fn memory_keeps_its_limits() {
        for (memory, want) in [
            ("255", Err(Broken::BadCfg)),
            ("256", Ok(256)),
            ("1024", Ok(1024)),
            ("1025", Err(Broken::TooBigMemory)),
            ("65792", Err(Broken::TooBigMemory)),
            ("4294967552", Err(Broken::TooBigMemory)),
            ("99999999999999999999999", Err(Broken::TooBigMemory)),
            ("0", Err(Broken::BadCfg)),
            ("0256", Err(Broken::BadCfg)),
            ("0x200", Err(Broken::BadCfg)),
            ("300K", Err(Broken::BadCfg)),
            ("", Err(Broken::BadCfg)),
        ] {
            let got = parse_all(&with(&format!("memory={memory}")));
            assert_eq!(got.map(|c| c.memory_kib), want, "{memory:?}");
        }
    }

    #[test]
    fn permissions_are_known_names_once_each() {
        let names = [
            "fullscreen",
            "contacts",
            "channels",
            "messages.read",
            "messages.send",
            "background",
            "sound",
            "location",
        ];
        for (i, name) in names.into_iter().enumerate() {
            let cfg = parse_all(&with(&format!("permissions={name}"))).expect(name);
            assert_eq!(cfg.perms.bits(), 1 << i);
        }
        let cfg = parse_all(&with(&format!("permissions={}", names.join(",")))).expect("all");
        assert_eq!(cfg.perms, ALL);
        for bad in [
            "",
            ",",
            "contacts,",
            ",contacts",
            "contacts,,channels",
            "contacts, channels",
            "contacts,contacts",
            "Contacts",
            "messages",
            "fly",
        ] {
            let got = parse_all(&with(&format!("permissions={bad}")));
            assert_eq!(got, Err(Broken::BadCfg), "{bad:?}");
        }
    }

    #[test]
    fn a_permission_that_is_not_served_needs_a_newer_firmware() {
        let all = Perms::ALL.bits();
        for served in (0..=all).map(Perms) {
            for bits in 1..=all {
                let names: Vec<&str> = ["fullscreen", "contacts", "channels"]
                    .into_iter()
                    .chain(["messages.read", "messages.send"])
                    .chain(["background", "sound", "location"])
                    .enumerate()
                    .filter_map(|(i, n)| (bits & (1 << i) != 0).then_some(n))
                    .collect();
                let text = with(&format!("permissions={}", names.join(",")));
                let want = if bits & !served.0 == 0 {
                    Ok(Perms(bits))
                } else {
                    Err(Broken::NeedsNewer)
                };
                let got = parse(text.as_bytes(), &snake(), served);
                assert_eq!(got.map(|c| c.perms), want);
            }
        }
    }

    #[test]
    fn the_new_permissions_need_api_2() {
        for name in ["background", "sound", "location"] {
            let text =
                |api: u8| format!("api={api}\nid=SNAKE\nname=Snake\nversion=1\npermissions={name}");
            assert_eq!(parse_all(&text(1)), Err(Broken::BadCfg), "{name}");
            let cfg = parse_all(&text(2)).expect(name);
            assert_eq!(cfg.perms.bits().count_ones(), 1);
            assert_eq!(parse_all(&text(3)), Err(Broken::NeedsNewer), "{name}");
        }
        // The old permissions stay as they were with `api=1`, also next to a new one that is refused.
        let old = "api=1\nid=SNAKE\nname=Snake\nversion=1\npermissions=fullscreen,messages.send";
        let want = Perms::FULLSCREEN.with(Perms::MSG_SEND);
        assert_eq!(parse_all(old).map(|c| c.perms), Ok(want));
        assert_eq!(parse_all(&format!("{old},sound")), Err(Broken::BadCfg));
    }

    #[test]
    fn the_new_permissions_are_not_served_unless_the_firmware_says_so() {
        let old = Perms::FULLSCREEN
            .with(Perms::CONTACTS)
            .with(Perms::CHANNELS)
            .with(Perms::MSG_READ)
            .with(Perms::MSG_SEND);
        for name in ["background", "sound", "location"] {
            let text = with(&format!("permissions={name}"));
            let got = parse(text.as_bytes(), &snake(), old);
            assert_eq!(got, Err(Broken::NeedsNewer), "{name}");
        }
    }

    #[test]
    fn the_order_of_lines_does_not_choose_the_error() {
        let mut lines = ["api=1", "id=OTHER", "name=Snake", "version=1"].to_vec();
        lines.extend(["permissions=contacts", "memory=2000"]);
        let check = |lines: &[&str], want| {
            for turn in 0..lines.len() {
                let mut l = lines.to_vec();
                l.rotate_left(turn);
                let got = parse(l.join("\n").as_bytes(), &snake(), Perms::NONE);
                assert_eq!(got, Err(want), "{l:?}");
            }
        };
        check(&lines, Broken::IdMismatch);
        lines[1] = "id=SNAKE";
        check(&lines, Broken::TooBigMemory);
        lines[5] = "memory=300";
        check(&lines, Broken::NeedsNewer);
        lines.push("x=y");
        check(&lines, Broken::BadCfg);
    }

    #[test]
    fn random_files_never_panic_and_give_only_what_the_rules_allow() {
        let mut rng = Rng::new(1);
        let whole = with("permissions=contacts,channels\nmemory=256\n");
        let mut good = 0;
        for round in 0..60_000 {
            let text = if round % 3 == 0 {
                let len = rng.below(80);
                rng.bytes(len)
            } else {
                // A good file with a few bytes changed.
                let mut text = whole.clone().into_bytes();
                for _ in 0..rng.below(3) {
                    let at = rng.below(text.len());
                    match rng.below(3) {
                        0 => text[at] = rng.next() as u8,
                        1 => drop(text.remove(at)),
                        _ => text.insert(at, b"\n=#,1 A"[rng.below(7)]),
                    }
                }
                text
            };
            if let Ok(cfg) = parse(&text, &snake(), ALL) {
                good += 1;
                assert_eq!(cfg.id, snake());
                assert!(app_name(cfg.name.as_bytes()).is_some());
                assert!(app_version(cfg.version.as_bytes()).is_some());
                assert!((MEMORY_MIN_KIB..=MEMORY_MAX_KIB).contains(&cfg.memory_kib));
            }
        }
        assert!(good > 1000, "{good}");
    }
}
