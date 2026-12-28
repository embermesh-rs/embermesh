//! The write-deciding rules of the GDFU bootloader install: whether GDFU may be put on a board,
//! and whether it took.
//!
//! GDFU is a fork of the OTAFIX bootloader whose over-the-air update runs over the LoRa radio. A
//! wrong decision can leave a board that only an SWD probe brings back, so every doubt is a
//! refusal. The pin comes from the release manifest (`.github/gdfu.lock`) and the installed
//! bootloader from `INFO_UF2.TXT`. Both are untrusted. Nothing here panics on any input.
//!
//! Stable codes ([`ErrorKind::code`]): `E_GDFU_INPUT` (the pin is not usable), `E_GDFU_BOARD`,
//! `E_GDFU_VERSION`, `E_GDFU_NOT_NEWER`, `E_GDFU_SD`, `E_GDFU_NOT_APPLIED`; an unknown or
//! non-nRF52840 board is `E_LAYOUT`.
//!
//! Versions are `gdfu-Y.M.K[-rcN][-emN]`: ordered by `Y.M.K`, then release candidate (a release
//! is above its candidates), then the EmberMesh build number (none is 0). An installed
//! development build may carry more (`-<sha>`, `-dirty`, `+<text>`), which the order ignores; a
//! pin, and the bootloader read back after the install, may not.
//!
//! Unlike [`crate::otafix`], a drive with no `SoftDevice:` line is refused: the updaters are
//! `_nosd` (bootloader only), and nothing else shows that the board would boot.
//!
//! The radio band is not in `INFO_UF2.TXT`, so changing it means installing the same version
//! again (`reinstall`).

use alloc::format;
use alloc::string::String;

use crate::drive::{BootInfo, clean_name};
use crate::otafix::{
    Pinned, err, normalize_softdevice, nrf52840_app_base, number, parse_version,
    softdevice_app_base, too_long,
};
use crate::{ErrorKind, Result};

/// The name a usable pin carries.
const NAME: &str = "GDFU";
/// What a GDFU version token starts with.
const PREFIX: &str = "gdfu-";

/// What a permitted install will do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GdfuPlan {
    /// The installed version line.
    pub from: String,
    /// The pinned version.
    pub to: String,
    /// The app base the board and the SoftDevice agree on.
    pub app_base: u32,
    /// Whether the installed bootloader is not GDFU.
    pub switching: bool,
    /// Whether the same version is installed again.
    pub reinstall: bool,
}

/// Where a build stands among those of one `Y.M.K`. The derived order is the update order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Candidate(u32),
    Release,
}

/// A GDFU version. The derived order is the update order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    core: [u32; 3],
    stage: Stage,
    em: u32,
}

/// The first word of a version line that names a GDFU version, readable or not.
pub(crate) fn version_token(line: &str) -> Option<&str> {
    line.split_whitespace().find(|t| t.starts_with(PREFIX))
}

/// The number of a `-rcN` or `-emN` part: `None` when `part` is not of that kind, `Some(None)`
/// when it starts like one but the number is not readable.
fn tagged(part: &str, tag: &str) -> Option<Option<u32>> {
    let rest = part.strip_prefix(tag)?;
    Some(number(rest).and_then(|(n, after)| after.is_empty().then_some(n)))
}

/// Reads a `gdfu-` token. Also returns whether anything followed the known parts (the `-<sha>`
/// and `-dirty` of a development build, or the `+<text>` of a local one), which the order ignores.
fn parse_token(token: &str) -> Option<(Version, bool)> {
    let (token, build) = match token.split_once('+') {
        Some((_, "")) => return None,
        Some((token, _)) => (token, true),
        None => (token, false),
    };
    let mut parts = token.strip_prefix(PREFIX)?.split('-');
    let core = parts.next()?;
    let (y, core) = number(core)?;
    let (m, core) = number(core.strip_prefix('.')?)?;
    let (k, core) = number(core.strip_prefix('.')?)?;
    if !core.is_empty() {
        return None;
    }
    let mut v = Version {
        core: [y, m, k],
        stage: Stage::Release,
        em: 0,
    };
    let mut next = parts.next();
    if let Some(n) = next.and_then(|p| tagged(p, "rc")) {
        v.stage = Stage::Candidate(n?);
        next = parts.next();
    }
    if let Some(n) = next.and_then(|p| tagged(p, "em")) {
        v.em = n?;
        next = parts.next();
    }
    Some((v, build || next.is_some()))
}

/// Checks the pin: sizes bounded, the name, an exact version and no empty Board-ID.
fn check_pinned(p: &Pinned) -> Result<Version> {
    let bad = |why: &str| {
        err(
            ErrorKind::GdfuInput,
            format!("the pinned bootloader is not usable: {why}"),
        )
    };
    if too_long(p) {
        return Err(bad("a field is too long"));
    }
    if p.name != NAME {
        return Err(bad("it is not GDFU"));
    }
    if p.board_id.is_empty() || p.replaces_board_ids.iter().any(String::is_empty) {
        return Err(bad("a Board-ID is empty"));
    }
    match parse_token(&p.version) {
        Some((v, false)) => Ok(v),
        _ => Err(bad("its version is not gdfu-Y.M.K[-rcN][-emN]")),
    }
}

/// Decides whether the pinned GDFU may be installed on `board` over the installed bootloader.
/// `reinstall` allows the installed version again, which is how the radio band is changed.
///
/// # Errors
///
/// Checked in this order:
///
/// - [`ErrorKind::Layout`]: `board` is not an nRF52840 board.
/// - [`ErrorKind::GdfuInput`]: the pin is unusable.
/// - [`ErrorKind::GdfuBoard`]: the installed Board-ID is neither the pinned one nor, for a
///   stock bootloader (not GDFU or OTAFIX), one it replaces.
/// - [`ErrorKind::GdfuSd`]: the pinned SoftDevice's app base is not the board's, or the
///   installed bootloader does not report the pinned SoftDevice.
/// - [`ErrorKind::GdfuNotNewer`]: the installed GDFU is newer, or the same without
///   `reinstall`.
/// - [`ErrorKind::GdfuVersion`]: the installed `gdfu-` version is not readable, or the
///   bootloader is not GDFU, has no readable version and its Board-ID is not a replaced one.
pub fn gdfu_check(
    board: &str,
    info: &BootInfo,
    pinned: &Pinned,
    reinstall: bool,
) -> Result<GdfuPlan> {
    let app_base = nrf52840_app_base(board)?;
    let want = check_pinned(pinned)?;
    // `replaces_board_ids` are ids of stock bootloaders, which some different boards share. GDFU
    // and OTAFIX builds report their own board's id, so there only the pinned one is this board.
    let own_id = version_token(&info.version).is_some() || info.version.contains("OTAFIX");
    let replaced = !own_id && pinned.replaces_board_ids.contains(&info.board_id);
    if info.board_id != pinned.board_id && !replaced {
        let mut ids = alloc::vec![pinned.board_id.as_str()];
        ids.extend(pinned.replaces_board_ids.iter().map(String::as_str));
        return Err(err(
            ErrorKind::GdfuBoard,
            format!(
                "the bootloader reports Board-ID {}, but this GDFU package is for {}",
                clean_name(&info.board_id),
                clean_name(&ids.join(", "))
            ),
        ));
    }
    if softdevice_app_base(&pinned.softdevice) != Some(app_base) {
        return Err(err(
            ErrorKind::GdfuSd,
            format!(
                "GDFU {} comes with SoftDevice {}, which does not match the {}'s app base \
                 {app_base:#x}",
                clean_name(&pinned.version),
                clean_name(&pinned.softdevice),
                clean_name(board)
            ),
        ));
    }
    let wanted_sd = normalize_softdevice(&pinned.softdevice);
    if info.softdevice.as_deref().map(normalize_softdevice) != Some(wanted_sd) {
        return Err(err(
            ErrorKind::GdfuSd,
            format!(
                "this board's SoftDevice ({}) is not shown to be the GDFU build's ({}); \
                 installing could leave it unbootable",
                clean_name(info.softdevice.as_deref().unwrap_or("not reported")),
                clean_name(&pinned.softdevice)
            ),
        ));
    }
    let unreadable = || {
        err(
            ErrorKind::GdfuVersion,
            format!(
                "the installed bootloader version ({}) cannot be read",
                clean_name(&info.version)
            ),
        )
    };
    let (switching, reinstalling) = match version_token(&info.version) {
        Some(token) => {
            let (have, _) = parse_token(token).ok_or_else(unreadable)?;
            if have > want || (have == want && !reinstall) {
                return Err(err(
                    ErrorKind::GdfuNotNewer,
                    format!(
                        "the installed bootloader ({}) is {} GDFU {}",
                        clean_name(&info.version),
                        if have == want {
                            "already"
                        } else {
                            "newer than"
                        },
                        clean_name(&pinned.version)
                    ),
                ));
            }
            (false, have == want)
        }
        None if replaced || parse_version(&info.version).is_some() => (true, false),
        None => return Err(unreadable()),
    };
    Ok(GdfuPlan {
        from: info.version.clone(),
        to: pinned.version.clone(),
        app_base,
        switching,
        reinstall: reinstalling,
    })
}

/// Checks the drive's `INFO_UF2.TXT` after the install: it must show the pinned Board-ID and
/// the pinned version.
///
/// # Errors
///
/// [`ErrorKind::GdfuInput`] for an unusable pin; [`ErrorKind::GdfuNotApplied`] when the
/// Board-ID or the version is not the pinned one.
pub fn gdfu_after_check(info: &BootInfo, pinned: &Pinned) -> Result<()> {
    let want = check_pinned(pinned)?;
    if info.board_id != pinned.board_id {
        return Err(err(
            ErrorKind::GdfuNotApplied,
            format!(
                "the bootloader now reports Board-ID {}, not {}: GDFU was not installed",
                clean_name(&info.board_id),
                clean_name(&pinned.board_id)
            ),
        ));
    }
    if version_token(&info.version)
        .and_then(parse_token)
        .filter(|&(_, extra)| !extra)
        .map(|(v, _)| v)
        != Some(want)
    {
        return Err(err(
            ErrorKind::GdfuNotApplied,
            format!(
                "the bootloader now reports {}, not {}: GDFU was not installed",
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
    use alloc::vec;
    use alloc::vec::Vec;

    const VER: &str = "gdfu-2026.12.3-em1";

    /// (board, board_id, replaces, softdevice): the boards of `.github/gdfu.lock`.
    const LOCK: [(&str, &str, &[&str], &str); 6] = [
        ("xiao-nrf52840", "nRF52840-SeeedXiao-v1", &[], "S140 7.3.0"),
        (
            "xiao-nrf52840",
            "nRF52840-SeeedXiaoSense-v1",
            &["Seeed_XIAO_nRF52840_Sense"],
            "S140 7.3.0",
        ),
        (
            "rak3401-1w",
            "WisBlock-RAK3401-Board",
            &["WisBlock-RAK4631-Board"],
            "S140 6.1.1",
        ),
        ("rak4631", "WisBlock-RAK4631-Board", &[], "S140 6.1.1"),
        ("heltec-t114", "HT-n5262", &[], "S140 6.1.1"),
        (
            "seeed-sensecap-solar",
            "nRF52840-SeeedSenseCAPSolarP1-v1",
            &[],
            "S140 7.3.0",
        ),
    ];

    fn pin(e: &(&str, &str, &[&str], &str)) -> Pinned {
        Pinned {
            name: "GDFU".into(),
            version: VER.into(),
            board_id: e.1.into(),
            replaces_board_ids: e.2.iter().map(|s| (*s).into()).collect(),
            softdevice: e.3.into(),
        }
    }

    /// An `INFO_UF2.TXT`; an empty `sd` leaves the SoftDevice line out.
    fn info(version: &str, id: &str, sd: &str) -> BootInfo {
        let sd = if sd.is_empty() {
            String::new()
        } else {
            format!("SoftDevice: {sd}\n")
        };
        parse_boot_info(&format!(
            "UF2 Bootloader {version} lib/nrfx (v2.0.0)\nModel: m\nBoard-ID: {id}\n{sd}"
        ))
        .unwrap()
    }

    fn kind(r: Result<GdfuPlan>) -> ErrorKind {
        r.unwrap_err().kind()
    }

    #[test]
    fn every_board_switches_from_stock_and_otafix_and_verifies_after() {
        for e in &LOCK {
            let p = pin(e);
            let stock_id = e.2.first().copied().unwrap_or(e.1);
            for (from, id) in [
                ("0.6.1", stock_id),
                ("0.9.0-2-g836c8dc-dirty", stock_id),
                ("0.9.2-OTAFIX2.3-BP1.4", e.1),
                // A version above the pin's numbers is on another scale: still a switch.
                ("9999.0.0", e.1),
            ] {
                for reinstall in [false, true] {
                    let plan = gdfu_check(e.0, &info(from, id, e.3), &p, reinstall).unwrap();
                    assert!(plan.switching && !plan.reinstall, "{} {from}", e.1);
                    assert_eq!(plan.to, VER);
                    assert_eq!(plan.app_base, softdevice_app_base(e.3).unwrap());
                }
            }
            let after = info(VER, e.1, e.3);
            gdfu_after_check(&after, &p).unwrap();
            assert_eq!(
                kind(gdfu_check(e.0, &after, &p, false)),
                ErrorKind::GdfuNotNewer
            );
            let plan = gdfu_check(e.0, &after, &p, true).unwrap();
            assert!(plan.reinstall && !plan.switching);
        }
    }

    #[test]
    fn installed_gdfu_versions_are_ordered() {
        let e = &LOCK[0];
        let p = pin(e);
        let check = |v: &str, reinstall| gdfu_check(e.0, &info(v, e.1, e.3), &p, reinstall);
        for older in [
            "gdfu-2026.12.3",
            "gdfu-2026.12.3-em0",
            "gdfu-2026.12.3-rc1-em1",
            "gdfu-2026.12.3-rc2",
            "gdfu-2026.12.3-rc2-abc1234",
            "gdfu-2026.12.2-em9",
            "gdfu-2026.11.9",
            "gdfu-2025.99.99",
            "gdfu-2026.12.3-4-gabc-dirty",
            "gdfu-2026.12.3+wdt.80070bf8",
            "gdfu-2026.12.3-rc2+wdt-em9",
        ] {
            let plan = check(older, false).unwrap_or_else(|e| panic!("{older}: {e}"));
            assert!(!plan.switching && !plan.reinstall, "{older}");
        }
        for equal in [
            VER,
            "gdfu-2026.12.3-em1-dirty",
            "gdfu-2026.12.3-em1-3-gabc1234",
            "gdfu-2026.12.3-em1+wdt.80070bf8",
        ] {
            assert_eq!(
                kind(check(equal, false)),
                ErrorKind::GdfuNotNewer,
                "{equal}"
            );
            assert!(check(equal, true).unwrap().reinstall, "{equal}");
        }
        for newer in [
            "gdfu-2026.12.3-em2",
            "gdfu-2026.12.4",
            "gdfu-2026.12.4-rc1",
            "gdfu-2027.1.0",
            "gdfu-2026.12.4+wdt",
        ] {
            for reinstall in [false, true] {
                assert_eq!(
                    kind(check(newer, reinstall)),
                    ErrorKind::GdfuNotNewer,
                    "{newer}"
                );
            }
        }
        for unreadable in [
            "gdfu-",
            "gdfu-2026",
            "gdfu-2026.12",
            "gdfu-2026.12.x",
            "gdfu-2026.12.3x",
            "gdfu-2026.12.3.1",
            "gdfu-2026.12.3-rc",
            "gdfu-2026.12.3-rcx",
            "gdfu-2026.12.3-em",
            "gdfu-2026.12.3-em1a",
            "gdfu-2026.12.3+",
            "gdfu-2026.12+wdt",
            "gdfu-+wdt",
            "gdfu-99999999999.1.1",
        ] {
            for reinstall in [false, true] {
                assert_eq!(
                    kind(check(unreadable, reinstall)),
                    ErrorKind::GdfuVersion,
                    "{unreadable}"
                );
            }
        }
        // A digit token after an unreadable GDFU version does not make it a stock bootloader.
        assert_eq!(kind(check("gdfu-x 1.2.3", false)), ErrorKind::GdfuVersion);
    }

    #[test]
    fn release_candidates_are_below_the_release_and_in_order() {
        let v = |s: &str| parse_token(s).unwrap().0;
        let order = [
            "gdfu-2026.12.3-rc1",
            "gdfu-2026.12.3-rc1-em1",
            "gdfu-2026.12.3-rc2",
            "gdfu-2026.12.3",
            "gdfu-2026.12.3-em1",
            "gdfu-2026.12.3-em10",
            "gdfu-2026.12.10-rc1",
        ];
        for w in order.windows(2) {
            assert!(v(w[0]) < v(w[1]), "{} < {}", w[0], w[1]);
        }
    }

    #[test]
    fn an_unreadable_version_only_from_a_replaced_bootloader() {
        let sense = &LOCK[1];
        let p = pin(sense);
        for v in ["", "abc", "7"] {
            let plan = gdfu_check(sense.0, &info(v, sense.2[0], sense.3), &p, false).unwrap();
            assert!(plan.switching);
            assert_eq!(
                kind(gdfu_check(sense.0, &info(v, sense.1, sense.3), &p, false)),
                ErrorKind::GdfuVersion,
                "{v:?}"
            );
        }
    }

    #[test]
    fn the_softdevice_line_must_be_there_and_match() {
        for e in &LOCK {
            let p = pin(e);
            let other = if e.3 == "S140 6.1.1" {
                "S140 version 7.3.0"
            } else {
                "S140 version 6.1.1"
            };
            for sd in ["", other, "not found", "S132 6.1.1", "garbage"] {
                for v in ["0.6.1", "gdfu-2026.12.2"] {
                    let got = gdfu_check(e.0, &info(v, e.1, sd), &p, true).unwrap_err();
                    assert_eq!(got.kind(), ErrorKind::GdfuSd, "{} {sd:?}", e.1);
                    assert_eq!(got.kind().code(), "E_GDFU_SD");
                }
            }
            // The spelling the bootloader uses is the same SoftDevice.
            let spelled = e.3.replace("S140 ", "s140 version ");
            gdfu_check(e.0, &info("0.6.1", e.1, &spelled), &p, false).unwrap();
        }
    }

    #[test]
    fn the_pins_softdevice_must_fit_the_board() {
        for e in &LOCK {
            let mut p = pin(e);
            p.softdevice = if e.3 == "S140 6.1.1" {
                "S140 7.3.0".into()
            } else {
                "S140 6.1.1".into()
            };
            // Even when the drive agrees with the pin.
            let i = info("0.6.1", e.1, &p.softdevice);
            assert_eq!(kind(gdfu_check(e.0, &i, &p, false)), ErrorKind::GdfuSd);
            p.softdevice = String::new();
            let i = info("0.6.1", e.1, "");
            assert_eq!(kind(gdfu_check(e.0, &i, &p, false)), ErrorKind::GdfuSd);
        }
    }

    #[test]
    fn wrong_board_id_and_wrong_board_are_refused() {
        let xiao = &LOCK[0];
        let p = pin(xiao);
        for id in ["nRF52840-SeeedXiaoSense-v1", "HT-n5262", "x", ""] {
            let got = gdfu_check(xiao.0, &info("0.6.1", id, xiao.3), &p, false);
            assert_eq!(kind(got), ErrorKind::GdfuBoard, "{id:?}");
        }
        // The XIAO pin on a board with the other app base: refused on the SoftDevice.
        let i = info("0.6.1", xiao.1, xiao.3);
        assert_eq!(
            kind(gdfu_check("heltec-t114", &i, &p, false)),
            ErrorKind::GdfuSd
        );
        for b in ["xiao-nrf54l15", "xiao-esp32s3", "nope", ""] {
            assert_eq!(kind(gdfu_check(b, &i, &p, false)), ErrorKind::Layout, "{b}");
        }
    }

    #[test]
    fn an_unusable_pin_is_refused() {
        let e = &LOCK[0];
        let i = info("0.6.1", e.1, e.3);
        let good = pin(e);
        let mutations: [&dyn Fn(&mut Pinned); 15] = [
            &|p| p.name = "OTAFIX".into(),
            &|p| p.name = String::new(),
            &|p| p.name = "x".repeat(4096),
            &|p| p.version = "0.9.2-OTAFIX2.3".into(),
            &|p| p.version = "2026.12.3".into(),
            &|p| p.version = "gdfu-2026.12".into(),
            &|p| p.version = "gdfu-2026.12.3-dirty".into(),
            &|p| p.version = "gdfu-2026.12.3-em1+wdt".into(),
            &|p| p.version = "gdfu-2026.12.3-em1 x".into(),
            &|p| p.version = "v".repeat(4096),
            &|p| p.board_id = String::new(),
            &|p| p.board_id = "x".repeat(4096),
            &|p| p.softdevice = "x".repeat(4096),
            &|p| p.replaces_board_ids = vec!["a".into(); 4096],
            &|p| p.replaces_board_ids = vec![String::new()],
        ];
        for (n, mutate) in mutations.iter().enumerate() {
            let mut p = good.clone();
            mutate(&mut p);
            let got = gdfu_check(e.0, &i, &p, false);
            assert_eq!(kind(got), ErrorKind::GdfuInput, "mutation {n}");
            assert_eq!(
                gdfu_after_check(&i, &p).unwrap_err().kind(),
                ErrorKind::GdfuInput,
                "mutation {n}"
            );
        }
    }

    #[test]
    fn a_stock_id_under_gdfu_or_otafix_is_another_board() {
        // A stock RAK3401 reports the RAK4631's id; one with GDFU or OTAFIX reports its own.
        let e = &LOCK[2];
        let p = pin(e);
        let rak4631 = "WisBlock-RAK4631-Board";
        assert!(gdfu_check(e.0, &info("0.4.3", rak4631, e.3), &p, false).is_ok());
        for v in ["gdfu-2026.12.2", VER, "gdfu-x", "0.9.2-OTAFIX2.3-BP1.4"] {
            for reinstall in [false, true] {
                assert_eq!(
                    kind(gdfu_check(e.0, &info(v, rak4631, e.3), &p, reinstall)),
                    ErrorKind::GdfuBoard,
                    "{v}"
                );
            }
        }
    }

    #[test]
    fn after_check_needs_the_exact_version_and_id() {
        let e = &LOCK[2];
        let p = pin(e);
        for (v, id) in [
            ("gdfu-2026.12.3", e.1),
            ("gdfu-2026.12.3-em2", e.1),
            ("gdfu-2026.12.3-rc1-em1", e.1),
            ("0.6.1", e.1),
            ("gdfu-garbage", e.1),
            ("gdfu-2026.12.3-em1-dirty", e.1),
            ("gdfu-2026.12.3-em1+x", e.1),
            (VER, "WisBlock-RAK4631-Board"),
        ] {
            let got = gdfu_after_check(&info(v, id, e.3), &p).unwrap_err();
            assert_eq!(got.kind(), ErrorKind::GdfuNotApplied, "{v} {id}");
            assert!(got.to_string().contains("not installed"), "{got}");
        }
        gdfu_after_check(&info(VER, e.1, e.3), &p).unwrap();
    }

    #[test]
    fn arbitrary_text_does_not_panic() {
        let p = pin(&LOCK[0]);
        let pieces = [
            "gdfu-", "rc", "em", "-", "+", ".", "9", " ", "é", "\0", "S140", "OTAFIX",
        ];
        let mut texts: Vec<String> = Vec::new();
        for a in pieces {
            for b in pieces {
                for c in pieces {
                    texts.push([a, b, c].concat());
                }
            }
        }
        for t in &texts {
            let i = BootInfo {
                version: t.clone(),
                model: t.clone(),
                board_id: p.board_id.clone(),
                softdevice: Some(t.clone()),
            };
            let q = Pinned {
                name: "GDFU".into(),
                version: t.clone(),
                softdevice: t.clone(),
                board_id: t.clone(),
                replaces_board_ids: vec![t.clone()],
            };
            let _ = gdfu_check(t, &i, &q, true);
            let _ = gdfu_check("xiao-nrf52840", &i, &p, false);
            let _ = gdfu_after_check(&i, &q);
            let _ = parse_token(t);
        }
    }
}
