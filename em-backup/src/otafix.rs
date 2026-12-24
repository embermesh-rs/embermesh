//! The write-deciding rules of the OTAFIX bootloader update: whether a bootloader update may go
//! ahead on a board, and whether it took.
//!
//! The pinned bootloader comes from the release manifest (made by
//! `.github/scripts/release-manifest.py` from `.github/otafix.lock`); the installed one is the
//! parsed `INFO_UF2.TXT`. Both are untrusted. Nothing here panics on any input.
//!
//! Stable codes ([`ErrorKind::code`]): `E_OTAFIX_INPUT` (the pin is not usable),
//! `E_OTAFIX_BOARD`, `E_OTAFIX_VERSION`, `E_OTAFIX_NOT_NEWER`, `E_OTAFIX_SD`,
//! `E_OTAFIX_NOT_APPLIED`; an unknown or non-nRF52840 board is `E_LAYOUT`.
//!
//! The SoftDevice installed on the node. The OTAFIX updaters are `_nosd` (bootloader only), so
//! the SoftDevice already on the board stays. When the bootloader's `INFO_UF2.TXT` prints a
//! `SoftDevice:` line, the update is allowed only if it names the pinned SoftDevice
//! (`S140 version 7.3.0` and `S140 7.3.0` are the same): a bootloader built for S140 7.3.0 on
//! a board that holds S140 6.1.1 would not boot. A bootloader that prints no such line (the
//! stock Heltec 0.9.0) leaves the SoftDevice unknown, and then only the app-base rule below
//! applies.
//!
//! The way back from GDFU (see [`crate::gdfu`]). An installed `gdfu-` version cannot be compared
//! with an OTAFIX one, so it is taken as a switch of bootloader: the Board-ID must match and the
//! `SoftDevice:` line must be there and name the pinned SoftDevice.
//!
//! SoftDevice to app base (the first flash address above the SoftDevice, which is where the
//! board's `app.bin` starts): S140 6.1.1 is 0x26000 (152 KiB; Nordic's S140 v6.1.1 release
//! notes and the Adafruit nRF52 bootloader's `linker/nrf52840.ld`, `FLASH ORIGIN = 0x26000`
//! for its S140 6.1.1 builds), S140 7.x is 0x27000 (156 KiB; Nordic's S140 v7.3.0 release
//! notes and the Adafruit bootloader's S140 7.3.0 build, `ORIGIN = 0x27000`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::drive::{BootInfo, clean_name};
use crate::layout::{NRF52840, layout};
use crate::{Error, ErrorKind, Result};

/// The most bytes of any one pinned field that is read.
pub(crate) const MAX_FIELD: usize = 256;
/// The most `replacesBoardIds` that are read.
pub(crate) const MAX_REPLACES: usize = 16;

/// The `bootloader` object of the release manifest.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pinned {
    /// The bootloader's name (`OTAFIX`).
    pub name: String,
    /// The version, for example `0.9.2-OTAFIX2.3-BP1.4`.
    pub version: String,
    /// The Board-ID the updated bootloader reports.
    pub board_id: String,
    /// Board-IDs of the stock bootloaders this one replaces.
    pub replaces_board_ids: Vec<String>,
    /// The SoftDevice the update brings, for example `S140 6.1.1`.
    pub softdevice: String,
}

/// What a permitted update will do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtafixPlan {
    /// Whether the installed bootloader is a stock one (its Board-ID is in `replaces_board_ids`).
    pub stock: bool,
    /// The installed version line.
    pub from: String,
    /// The pinned version.
    pub to: String,
    /// The app base the board and the SoftDevice agree on.
    pub app_base: u32,
}

/// A bootloader version: the numeric core and the OTAFIX and BP release numbers, if any. The
/// derived order is the update order: core first, then OTAFIX (none is lowest), then BP.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version {
    core: [u32; 3],
    otafix: Option<[u32; 2]>,
    bp: Option<[u32; 2]>,
}

/// A run of ASCII digits at the start of `s` and the rest.
pub(crate) fn number(s: &str) -> Option<(u32, &str)> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (d, rest) = s.split_at(end);
    if d.is_empty() {
        return None;
    }
    Some((d.parse().ok()?, rest))
}

/// `a.b` at the start of `s`.
fn pair(s: &str) -> Option<[u32; 2]> {
    let (a, s) = number(s)?;
    let (b, _) = number(s.strip_prefix('.')?)?;
    Some([a, b])
}

/// Reads the version out of a version line (`UF2 Bootloader 0.9.2-OTAFIX2.3-BP1.4 lib/...`): the
/// first token that starts with a digit (after an optional `v`) must read `major.minor[.patch]`,
/// then optional `-OTAFIX<a>.<b>` and `-BP<c>.<d>` parts; anything else after them (git
/// describe suffixes) is ignored. `None` when there is no such token.
pub(crate) fn parse_version(text: &str) -> Option<Version> {
    let token = text.split_whitespace().find(|t| {
        t.strip_prefix(['v', 'V'])
            .unwrap_or(t)
            .starts_with(|c: char| c.is_ascii_digit())
    })?;
    let token = token.strip_prefix(['v', 'V']).unwrap_or(token);
    let (major, rest) = number(token)?;
    let (minor, rest) = number(rest.strip_prefix('.')?)?;
    let (patch, rest) = match rest.strip_prefix('.') {
        Some(r) => number(r)?,
        None => (0, rest),
    };
    let mut v = Version {
        core: [major, minor, patch],
        otafix: None,
        bp: None,
    };
    for part in rest.split('-') {
        if let Some(r) = part.strip_prefix("OTAFIX") {
            v.otafix = pair(r).or(v.otafix);
        } else if let Some(r) = part.strip_prefix("BP") {
            v.bp = pair(r).or(v.bp);
        }
    }
    Some(v)
}

/// The app base a SoftDevice name implies: S140 6.x at 0x26000, S140 7.x at 0x27000 (see the
/// module documentation). `None` for any other SoftDevice.
pub fn softdevice_app_base(softdevice: &str) -> Option<u32> {
    let rest = softdevice.trim().get(..4).and_then(|h| {
        h.eq_ignore_ascii_case("S140")
            .then(|| softdevice.trim()[4..].trim_start())
    })?;
    let rest = rest.strip_prefix(['v', 'V']).unwrap_or(rest);
    match number(rest)? {
        (6, r) if r.starts_with('.') => Some(0x26000),
        (7, r) if r.starts_with('.') => Some(0x27000),
        _ => None,
    }
}

/// A SoftDevice name in one form for comparing: lower case, words separated by one space, the
/// word `version` and a `v` before the number dropped (`S140 version 7.3.0` is `s140 7.3.0`).
pub(crate) fn normalize_softdevice(s: &str) -> String {
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| !w.eq_ignore_ascii_case("version"))
        .map(|w| match w.strip_prefix(['v', 'V']) {
            Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => r,
            _ => w,
        })
        .collect();
    words.join(" ").to_ascii_lowercase()
}

pub(crate) fn err(kind: ErrorKind, msg: impl Into<String>) -> Error {
    Error::new(kind, msg)
}

/// The app base of `board`, or `E_LAYOUT` when it is not an nRF52840 board.
pub(crate) fn nrf52840_app_base(board: &str) -> Result<u32> {
    layout(board)
        .filter(|l| l.chip == NRF52840)
        .and_then(|l| l.file("app.bin"))
        .map(|f| f.addr)
        .ok_or_else(|| {
            err(
                ErrorKind::Layout,
                format!("{} is not an nRF52840 board", clean_name(board)),
            )
        })
}

/// Whether a field of the pin is over its bound.
pub(crate) fn too_long(p: &Pinned) -> bool {
    let long = |s: &str| s.len() > MAX_FIELD;
    long(&p.name)
        || long(&p.version)
        || long(&p.board_id)
        || long(&p.softdevice)
        || p.replaces_board_ids.len() > MAX_REPLACES
        || p.replaces_board_ids.iter().any(|s| long(s))
}

/// Checks the pin: sizes bounded, a parseable version, no empty Board-ID.
fn check_pinned(p: &Pinned) -> Result<Version> {
    if too_long(p) {
        return Err(err(
            ErrorKind::OtafixInput,
            "the pinned bootloader is malformed (a field is too long)",
        ));
    }
    if p.board_id.is_empty() {
        return Err(err(
            ErrorKind::OtafixInput,
            "the pinned bootloader has no Board-ID",
        ));
    }
    parse_version(&p.version).ok_or_else(|| {
        err(
            ErrorKind::OtafixInput,
            format!(
                "the pinned bootloader version `{}` is not readable",
                clean_name(&p.version)
            ),
        )
    })
}

/// Decides whether the pinned bootloader may be installed on `board` over the installed one.
///
/// # Errors
///
/// - [`ErrorKind::Layout`]: `board` is not an nRF52840 board.
/// - [`ErrorKind::OtafixInput`]: the pin is unusable.
/// - [`ErrorKind::OtafixBoard`]: the installed Board-ID is neither the pinned one nor one of
///   the stock ones it replaces.
/// - [`ErrorKind::OtafixVersion`]: the installed version cannot be read and the Board-ID is not
///   a stock one.
/// - [`ErrorKind::OtafixNotNewer`]: the installed version is equal to or newer than the pin.
/// - [`ErrorKind::OtafixSd`]: the pinned SoftDevice's app base is not the board's, the
///   SoftDevice installed on the node (when the bootloader reports it) is not the pinned one,
///   or the installed bootloader is GDFU and reports no SoftDevice.
pub fn otafix_check(board: &str, info: &BootInfo, pinned: &Pinned) -> Result<OtafixPlan> {
    let app_base = nrf52840_app_base(board)?;
    let want = check_pinned(pinned)?;
    // GDFU reports its own board's id: a stock id under it is another board.
    let from_gdfu = crate::gdfu::version_token(&info.version).is_some();
    let stock = !from_gdfu && pinned.replaces_board_ids.contains(&info.board_id);
    if info.board_id != pinned.board_id && !stock {
        let mut ids = alloc::vec![pinned.board_id.as_str()];
        ids.extend(pinned.replaces_board_ids.iter().map(String::as_str));
        return Err(err(
            ErrorKind::OtafixBoard,
            format!(
                "the bootloader reports Board-ID {}, but this {} package is for {}",
                clean_name(&info.board_id),
                clean_name(&pinned.name),
                clean_name(&ids.join(", "))
            ),
        ));
    }
    // GDFU's version is on another scale: nothing to compare, but the SoftDevice must be known.
    if from_gdfu && info.softdevice.is_none() {
        return Err(err(
            ErrorKind::OtafixSd,
            format!(
                "the installed GDFU bootloader reports no SoftDevice, so it cannot be shown that \
                 the {} build ({}) would boot",
                clean_name(&pinned.name),
                clean_name(&pinned.softdevice)
            ),
        ));
    }
    // An unreadable version is accepted only from a known stock bootloader (by its Board-ID).
    match (!from_gdfu).then(|| parse_version(&info.version)) {
        Some(None) if !stock => {
            return Err(err(
                ErrorKind::OtafixVersion,
                format!(
                    "the installed bootloader version ({}) cannot be compared with {}",
                    clean_name(&info.version),
                    clean_name(&pinned.version)
                ),
            ));
        }
        Some(Some(have)) if have.cmp(&want) != Ordering::Less => {
            return Err(err(
                ErrorKind::OtafixNotNewer,
                format!(
                    "the installed bootloader ({}) is {} {} {}: nothing to do",
                    clean_name(&info.version),
                    if have == want {
                        "already"
                    } else {
                        "newer than"
                    },
                    clean_name(&pinned.name),
                    clean_name(&pinned.version)
                ),
            ));
        }
        _ => {}
    }
    if softdevice_app_base(&pinned.softdevice) != Some(app_base) {
        return Err(err(
            ErrorKind::OtafixSd,
            format!(
                "{} {} comes with SoftDevice {}, which does not match the {}'s app base {:#x}: \
                 its backup and release images would no longer fit",
                clean_name(&pinned.name),
                clean_name(&pinned.version),
                clean_name(&pinned.softdevice),
                clean_name(board),
                app_base
            ),
        ));
    }
    if let Some(have) = info.softdevice.as_deref()
        && normalize_softdevice(have) != normalize_softdevice(&pinned.softdevice)
    {
        return Err(err(
            ErrorKind::OtafixSd,
            format!(
                "this board's SoftDevice ({}) doesn't match the {} build ({}); updating would \
                 leave it unbootable",
                clean_name(have),
                clean_name(&pinned.name),
                clean_name(&pinned.softdevice)
            ),
        ));
    }
    Ok(OtafixPlan {
        stock,
        from: info.version.clone(),
        to: pinned.version.clone(),
        app_base,
    })
}

/// Checks the drive's `INFO_UF2.TXT` after the update: it must show the pinned Board-ID and
/// the pinned version.
///
/// # Errors
///
/// [`ErrorKind::OtafixInput`] for an unusable pin; [`ErrorKind::OtafixNotApplied`] when the
/// Board-ID or the version is not the pinned one.
pub fn otafix_after_check(info: &BootInfo, pinned: &Pinned) -> Result<()> {
    let want = check_pinned(pinned)?;
    if info.board_id != pinned.board_id {
        return Err(err(
            ErrorKind::OtafixNotApplied,
            format!(
                "the bootloader now reports Board-ID {}, not {}: the update was not applied",
                clean_name(&info.board_id),
                clean_name(&pinned.board_id)
            ),
        ));
    }
    if parse_version(&info.version).as_ref() != Some(&want) {
        return Err(err(
            ErrorKind::OtafixNotApplied,
            format!(
                "the bootloader now reports {}, not {}: the update was not applied",
                clean_name(&info.version),
                clean_name(&pinned.version)
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::parse_boot_info;
    use alloc::string::ToString;

    const VER: &str = "0.9.2-OTAFIX2.3-BP1.4";

    /// The INFO_UF2.TXT of a stock Heltec T1 bootloader.
    const T1_STOCK: &str = "UF2 Bootloader 0.9.0-2-g836c8dc-dirty lib/nrfx (v2.0.0) lib/tinyusb (0.10.1-293-gaf8e5a90) lib/uf2 (remotes/origin/configupdate-9-gadbb8c7)\nModel: mesh-node-t1\nBoard-ID: mesh-node-t1\nDate: Jan  1 2025\nSoftDevice: S140 version 6.1.1\n";

    fn info(text: &str) -> BootInfo {
        parse_boot_info(text).unwrap()
    }

    /// The INFO_UF2.TXT of an OTAFIX bootloader of `version`.
    fn otafix_text(version: &str, id: &str) -> String {
        format!(
            "UF2 Bootloader {version} lib/nrfx (v2.0.0) lib/tinyusb (0.10.1-293-gaf8e5a90)\nModel: x\nBoard-ID: {id}\nDate: Jan  1 2025\nSoftDevice: S140 version 6.1.1\n"
        )
    }

    /// (board, board_id, replaces, softdevice): the entries of `.github/otafix.lock`.
    const LOCK: [(&str, &str, &[&str], &str); 5] = [
        ("xiao-nrf52840", "nRF52840-SeeedXiao-v1", &[], "S140 7.3.0"),
        (
            "xiao-nrf52840",
            "nRF52840-SeeedXiaoSense-v1",
            &["Seeed_XIAO_nRF52840_Sense"],
            "S140 7.3.0",
        ),
        ("heltec-t1", "Heltec-T1", &["mesh-node-t1"], "S140 6.1.1"),
        ("lilygo-techo", "nRF52840-TEcho-v1", &[], "S140 6.1.1"),
        (
            "rak3401-1w",
            "WisBlock-RAK3401-Board",
            &["WisBlock-RAK4631-Board"],
            "S140 6.1.1",
        ),
    ];

    fn pin(e: &(&str, &str, &[&str], &str)) -> Pinned {
        Pinned {
            name: "OTAFIX".into(),
            version: VER.into(),
            board_id: e.1.into(),
            replaces_board_ids: e.2.iter().map(|s| (*s).into()).collect(),
            softdevice: e.3.into(),
        }
    }

    fn kind(r: Result<OtafixPlan>) -> ErrorKind {
        r.unwrap_err().kind()
    }

    #[test]
    fn every_lock_entry_updates_from_its_stock_bootloader_and_verifies_after() {
        for e in &LOCK {
            let p = pin(e);
            let stock_id = e.2.first().copied().unwrap_or(e.1);
            let from = info(&format!(
                "UF2 Bootloader 0.6.1 lib/nrfx\nModel: m\nBoard-ID: {stock_id}\n"
            ));
            let plan = otafix_check(e.0, &from, &p).unwrap();
            assert_eq!(plan.stock, !e.2.is_empty());
            assert_eq!(plan.to, VER);
            assert_eq!(plan.app_base, softdevice_app_base(e.3).unwrap());
            // After: the pinned version and Board-ID.
            let after = info(&otafix_text(VER, e.1));
            otafix_after_check(&after, &p).unwrap();
            // And the update is then "nothing to do".
            assert_eq!(
                kind(otafix_check(e.0, &after, &p)),
                ErrorKind::OtafixNotNewer
            );
        }
    }

    #[test]
    fn t1_stock_bootloader_updates() {
        let p = pin(&LOCK[2]);
        let plan = otafix_check("heltec-t1", &info(T1_STOCK), &p).unwrap();
        assert!(plan.stock);
        assert_eq!(plan.app_base, 0x26000);
        assert!(
            plan.from
                .starts_with("UF2 Bootloader 0.9.0-2-g836c8dc-dirty")
        );
        // The stock T1 still shows its old text after: not applied.
        let e = otafix_after_check(&info(T1_STOCK), &p).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::OtafixNotApplied);
        assert_eq!(e.kind().code(), "E_OTAFIX_NOT_APPLIED");
    }

    #[test]
    fn wrong_board_id_is_refused() {
        let p = pin(&LOCK[2]);
        let other = info(&otafix_text("0.9.0", "nRF52840-TEcho-v1"));
        assert_eq!(
            kind(otafix_check("heltec-t1", &other, &p)),
            ErrorKind::OtafixBoard
        );
        // Pinned for a T1, a T1 stock ID is fine on the wrong board name only through SoftDevice.
        let sense_stock = info(&otafix_text("0.6.1", "Seeed_XIAO_nRF52840_Sense"));
        assert_eq!(
            kind(otafix_check("heltec-t1", &sense_stock, &p)),
            ErrorKind::OtafixBoard
        );
        // An empty Board-ID never matches.
        let none = info("UF2 Bootloader 0.6.1\nModel: x\n");
        assert_eq!(
            kind(otafix_check("heltec-t1", &none, &p)),
            ErrorKind::OtafixBoard
        );
    }

    #[test]
    fn same_or_newer_is_refused() {
        let p = pin(&LOCK[2]);
        for v in [
            VER,
            "0.9.2-OTAFIX2.3-BP1.5",
            "0.9.2-OTAFIX2.4-BP1.0",
            "0.9.2-OTAFIX2.3-BP1.4-dirty",
            "0.9.3",
            "0.10.0",
            "1.0.0",
            "v0.9.2-OTAFIX2.3-BP1.4",
        ] {
            let i = info(&otafix_text(v, "Heltec-T1"));
            assert_eq!(
                kind(otafix_check("heltec-t1", &i, &p)),
                ErrorKind::OtafixNotNewer,
                "{v}"
            );
        }
        for v in [
            "0.9.2",
            "0.9.2-OTAFIX2.2-BP1.4",
            "0.9.2-OTAFIX2.3-BP1.3",
            "0.9.1-OTAFIX9.9",
            "0.9.2-3-gabc",
        ] {
            let i = info(&otafix_text(v, "Heltec-T1"));
            otafix_check("heltec-t1", &i, &p).unwrap_or_else(|e| panic!("{v}: {e}"));
        }
    }

    #[test]
    fn unreadable_version_only_from_a_stock_bootloader() {
        let p = pin(&LOCK[2]);
        let stock = info("UF2 Bootloader\nModel: m\nBoard-ID: mesh-node-t1\n");
        assert!(otafix_check("heltec-t1", &stock, &p).is_ok());
        for v in [
            "UF2 Bootloader",
            "UF2 Bootloader 7",
            "UF2 Bootloader abc",
            "UF2 Bootloader 99999999999.1.1",
        ] {
            let i = info(&format!("{v}\nModel: m\nBoard-ID: Heltec-T1\n"));
            let e = otafix_check("heltec-t1", &i, &p).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtafixVersion, "{v}");
            assert_eq!(e.kind().code(), "E_OTAFIX_VERSION");
        }
    }

    #[test]
    fn softdevice_must_match_the_boards_app_base() {
        // The pin for a 7.3.0 board put on a 6.1.1 board, and the reverse.
        let mut p = pin(&LOCK[2]);
        p.softdevice = "S140 7.3.0".into();
        assert_eq!(
            kind(otafix_check("heltec-t1", &info(T1_STOCK), &p)),
            ErrorKind::OtafixSd
        );
        let mut q = pin(&LOCK[0]);
        q.softdevice = "S140 6.1.1".into();
        let xiao = info(&otafix_text("0.6.1", "nRF52840-SeeedXiao-v1"));
        assert_eq!(
            kind(otafix_check("xiao-nrf52840", &xiao, &q)),
            ErrorKind::OtafixSd
        );
        for sd in [
            "",
            "S132 6.1.1",
            "S140 8.0.0",
            "S140 5.0.0",
            "S140",
            "S140 66.1",
            "é140 6.1",
        ] {
            let mut r = pin(&LOCK[2]);
            r.softdevice = sd.into();
            assert_eq!(
                kind(otafix_check("heltec-t1", &info(T1_STOCK), &r)),
                ErrorKind::OtafixSd,
                "{sd:?}"
            );
        }
        assert_eq!(softdevice_app_base("s140 v7.3.0"), Some(0x27000));
        assert_eq!(softdevice_app_base(" S140 6.1.1 "), Some(0x26000));
    }

    /// The real INFO_UF2.TXT of a stock XIAO with S140 7.3.0 (backup A81F).
    const XIAO_730: &str = "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0) lib/tinyusb (0.10.1-293-gaf8e5a90) lib/uf2 (remotes/origin/configupdate-9-gadbb8c7)\nModel: Seeed XIAO nRF52840\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 7.3.0\nDate: Nov 12 2021\n";

    #[test]
    fn installed_softdevice_must_be_the_pinned_one() {
        // A stock Seeed Sense on S140 6.1.1 must not get the S140 7.3.0 bootloader.
        let p = pin(&LOCK[1]);
        let sense = info(
            "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0)\nModel: Seeed XIAO nRF52840 Sense\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 6.1.1\nDate: Sep  2 2020\n",
        );
        let e = otafix_check("xiao-nrf52840", &sense, &p).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::OtafixSd);
        assert_eq!(e.kind().code(), "E_OTAFIX_SD");
        assert!(e.to_string().contains("S140 version 6.1.1"), "{e}");
        // A stock bootloader that already carries S140 7.3.0 is fine, in either spelling.
        let ok = info(
            "UF2 Bootloader 0.6.1\nModel: x\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 7.3.0\n",
        );
        assert!(otafix_check("xiao-nrf52840", &ok, &p).is_ok());
        let ok = info(
            "UF2 Bootloader 0.6.1\nModel: x\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: s140 V7.3.0\n",
        );
        assert!(otafix_check("xiao-nrf52840", &ok, &p).is_ok());
        // An unreadable or other SoftDevice name is a mismatch.
        for sd in ["S132 7.3.0", "S140 7.3.1", "garbage", "S140 version 6.1.1"] {
            let i = info(&format!(
                "UF2 Bootloader 0.6.1\nModel: x\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: {sd}\n"
            ));
            assert_eq!(
                kind(otafix_check("xiao-nrf52840", &i, &p)),
                ErrorKind::OtafixSd,
                "{sd}"
            );
        }
        // The real stock XIAO bootloader with S140 7.3.0 may be updated.
        let real = info(XIAO_730);
        let plan = otafix_check("xiao-nrf52840", &real, &p).unwrap();
        assert!(plan.stock);
        assert_eq!(plan.app_base, 0x27000);
        // Unknown SoftDevice (no line): as before.
        let t1 = info(
            "UF2 Bootloader 0.9.0-2-g836c8dc-dirty\nModel: mesh-node-t1\nBoard-ID: mesh-node-t1\n",
        );
        assert_eq!(t1.softdevice, None);
        assert!(otafix_check("heltec-t1", &t1, &pin(&LOCK[2])).is_ok());
        // Every lock entry accepts a stock bootloader that reports its pinned SoftDevice.
        for e in &LOCK {
            let id = e.2.first().copied().unwrap_or(e.1);
            let i = info(&format!(
                "UF2 Bootloader 0.6.1\nModel: m\nBoard-ID: {id}\nSoftDevice: {}\n",
                e.3
            ));
            assert!(otafix_check(e.0, &i, &pin(e)).is_ok(), "{}", e.1);
        }
    }

    #[test]
    fn board_and_pin_errors() {
        let p = pin(&LOCK[2]);
        for b in ["xiao-nrf54l15", "xiao-esp32s3", "nope", ""] {
            assert_eq!(
                kind(otafix_check(b, &info(T1_STOCK), &p)),
                ErrorKind::Layout,
                "{b}"
            );
        }
        let mut bad = p.clone();
        bad.version = "OTAFIX".into();
        assert_eq!(
            kind(otafix_check("heltec-t1", &info(T1_STOCK), &bad)),
            ErrorKind::OtafixInput
        );
        assert_eq!(
            otafix_after_check(&info(T1_STOCK), &bad)
                .unwrap_err()
                .kind(),
            ErrorKind::OtafixInput
        );
        bad = p.clone();
        bad.board_id = String::new();
        assert_eq!(
            kind(otafix_check("heltec-t1", &info(T1_STOCK), &bad)),
            ErrorKind::OtafixInput
        );
        bad = p.clone();
        bad.name = "x".repeat(MAX_FIELD + 1);
        assert_eq!(
            kind(otafix_check("heltec-t1", &info(T1_STOCK), &bad)),
            ErrorKind::OtafixInput
        );
        bad = p;
        bad.replaces_board_ids = alloc::vec![String::new(); MAX_REPLACES + 1];
        assert_eq!(
            kind(otafix_check("heltec-t1", &info(T1_STOCK), &bad)),
            ErrorKind::OtafixInput
        );
    }

    #[test]
    fn after_check_needs_the_exact_version_and_id() {
        let p = pin(&LOCK[2]);
        for (v, id) in [
            ("0.9.2-OTAFIX2.2-BP1.4", "Heltec-T1"),
            ("0.9.2-OTAFIX2.4-BP1.4", "Heltec-T1"),
            ("0.9.2", "Heltec-T1"),
            (VER, "mesh-node-t1"),
            ("garbage", "Heltec-T1"),
        ] {
            let i = info(&otafix_text(v, id));
            assert_eq!(
                otafix_after_check(&i, &p).unwrap_err().kind(),
                ErrorKind::OtafixNotApplied,
                "{v} {id}"
            );
        }
        otafix_after_check(&info(&otafix_text(VER, "Heltec-T1")), &p).unwrap();
    }

    #[test]
    fn an_installed_gdfu_is_a_switch_with_a_matching_softdevice() {
        let gdfu = |id: &str, sd: &str| {
            info(&format!(
                "UF2 Bootloader gdfu-2026.12.3-em1 lib/nrfx (v2.0.0)\nModel: m\nBoard-ID: {id}\n{sd}"
            ))
        };
        for e in &LOCK {
            let p = pin(e);
            let sd = format!("SoftDevice: {}\n", e.3);
            let plan = otafix_check(e.0, &gdfu(e.1, &sd), &p).unwrap();
            assert_eq!(plan.to, VER);
            assert!(!plan.stock);
            // Missing and wrong SoftDevice lines are refused.
            let other = if e.3 == "S140 6.1.1" {
                "SoftDevice: S140 version 7.3.0\n"
            } else {
                "SoftDevice: S140 version 6.1.1\n"
            };
            for bad in ["", "SoftDevice: \n", "SoftDevice: not found\n", other] {
                assert_eq!(
                    kind(otafix_check(e.0, &gdfu(e.1, bad), &p)),
                    ErrorKind::OtafixSd,
                    "{} {bad:?}",
                    e.1
                );
            }
            // The Board-ID still has to match.
            assert_eq!(
                kind(otafix_check(e.0, &gdfu("HT-n5262", &sd), &p)),
                ErrorKind::OtafixBoard
            );
        }
        // Under GDFU a stock id is another board: a RAK4631 is not a RAK3401.
        let rak = pin(&LOCK[4]);
        let i = gdfu("WisBlock-RAK4631-Board", "SoftDevice: S140 6.1.1\n");
        assert_eq!(
            kind(otafix_check("rak3401-1w", &i, &rak)),
            ErrorKind::OtafixBoard
        );
    }

    #[test]
    fn version_parsing() {
        let v = |s: &str| parse_version(s);
        assert_eq!(
            v("UF2 Bootloader 0.9.0-2-g836c8dc-dirty").unwrap().core,
            [0, 9, 0]
        );
        assert_eq!(
            v("UF2 Bootloader 0.9.2-OTAFIX2.3-BP1.4").unwrap().otafix,
            Some([2, 3])
        );
        assert_eq!(v("0.9.2-OTAFIX2.3-BP1.4").unwrap().bp, Some([1, 4]));
        assert_eq!(v("0.9").unwrap().core, [0, 9, 0]);
        assert!(v("").is_none());
        assert!(v("a b c").is_none());
        assert!(v("1").is_none());
        assert!(v("1.").is_none());
        assert!(v("1.2.").is_none());
        assert!(v("4294967296.0.0").is_none());
    }
}
