//! The ESP-IDF app descriptor (`esp_app_desc_t`) of an ESP32-S3 app image: what `fw-esp` stamps
//! into it and the check `build` runs on every image it writes.
//!
//! The firmware fills `version` with the firmware version (`embermesh::version::VERSION`, for
//! example `1.19.0.1`) and `project_name` with `embermesh-<role>`, so a flasher, `esptool
//! image_info` or an OTA tool can tell what an image is. The role is the name `xtask` gives it
//! (`Role::name`), except for the two bridge images, which drop the `repeater-` so the name fits
//! the field (31 bytes): `embermesh-bridge-rs232` and `embermesh-bridge-espnow`. The LilyGo
//! T-Deck images (the companion and the `bringup` UI stress bench image) name the board instead:
//! `embermesh-tdeck-companion` ([`TDECK_PROJECT`]), which `flash` and `backup` read from a node
//! to tell a T-Deck from a RAK3112 (`em_flashrules::esp_app_board`; the marker prefix is in
//! the board's `em_flashrules::BoardSpec`). The Heltec WiFi LoRa 32 images name the board and
//! the role: `embermesh-<alias>-<role>` (`embermesh-hv4r8-room-server`).

use crate::backup::esp32s3::TDECK_PROJECT;
use crate::table::{Board, Role};
use crate::{Error, Result};

/// Bytes of the image header (24) and the first segment header (8): the descriptor starts there,
/// at the start of the first segment (`.flash.appdesc` is linked first).
const DESC_OFFSET: usize = 32;
/// `ESP_APP_DESC_MAGIC_WORD`.
const MAGIC: u32 = 0xABCD_5432;
/// Offsets and sizes of the fields in `esp_app_desc_t`.
const VERSION_AT: usize = 16;
const NAME_AT: usize = 48;
const TIME_AT: usize = 80;
const DATE_AT: usize = 96;
const STR_LEN: usize = 32;

/// The fields of an app descriptor that identify an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppDesc {
    /// The firmware version, `1.19.0.1`.
    pub version: String,
    /// The project name, `embermesh-<role>`.
    pub project_name: String,
    /// The build time, `HH:MM:SS`.
    pub time: String,
    /// The build date, `YYYY-MM-DD`.
    pub date: String,
}

/// The project name `fw-esp` stamps into the image of `role` on `board`
/// (`fw_esp::project_name`). Every T-Deck image is built as the companion with the board's
/// name ([`TDECK_PROJECT`]).
pub fn project_name(board: Board, role: Role) -> String {
    if board == Board::LilygoTdeck {
        return TDECK_PROJECT.to_owned();
    }
    let name = role.name();
    if let Some(prefix) = em_flashrules::board(board.name()).and_then(|b| b.marker_prefix)
        && board != Board::LilygoTdeck
    {
        // A marked board's image names its node role: the uplink and bridge images carry the
        // plain role's name (as the firmware's `project_name`), so the longest name still fits
        // the descriptor's 31 bytes.
        return format!("{prefix}{}", role.base().name());
    }
    let name = if role.is_bridge() {
        name.strip_prefix("repeater-").unwrap_or(name)
    } else {
        name
    };
    format!("embermesh-{name}")
}

/// The NUL-terminated string at `at`, or `None` when it is unterminated or not UTF-8.
fn cstr(desc: &[u8], at: usize, len: usize) -> Option<String> {
    let field = desc.get(at..at + len)?;
    let end = field.iter().position(|&b| b == 0)?;
    String::from_utf8(field[..end].to_vec()).ok()
}

/// Reads the app descriptor of an ESP32-S3 app image (`espflash save-image` output).
pub fn parse(image: &[u8]) -> Result<AppDesc> {
    let desc = image
        .get(DESC_OFFSET..DESC_OFFSET + 256)
        .ok_or_else(|| Error::from("app image is too short for an app descriptor"))?;
    if desc[..4] != MAGIC.to_le_bytes() {
        return Err(Error::from("no app descriptor at the start of the image"));
    }
    let field = |at: usize, len: usize, what: &str| {
        cstr(desc, at, len).ok_or_else(|| Error::from(format!("app descriptor: bad {what} string")))
    };
    Ok(AppDesc {
        version: field(VERSION_AT, STR_LEN, "version")?,
        project_name: field(NAME_AT, STR_LEN, "project name")?,
        time: field(TIME_AT, 16, "time")?,
        date: field(DATE_AT, 16, "date")?,
    })
}

/// Checks that the app image of `role` on `board` carries this firmware's version and its
/// project name (and a build date and time), so a build that lost the stamp fails instead of
/// shipping.
pub fn check(image: &[u8], board: Board, role: Role) -> Result<()> {
    let d = parse(image)?;
    let want = project_name(board, role);
    if d.version != embermesh::version::VERSION || d.project_name != want {
        return Err(Error::from(format!(
            "FAIL: app descriptor says {} {}, expected {} {want}",
            d.project_name,
            d.version,
            embermesh::version::VERSION
        )));
    }
    // The board marker the flash gate reads (`em_flashrules::esp_app_board`) must agree with the
    // board: a marked board's images carry its marker, every other image carries none.
    let marker = em_flashrules::esp_app_board(image);
    let want_marker = em_flashrules::board(board.name())
        .and_then(|b| b.marker_prefix.is_some().then_some(b.alias))
        .map_or(
            em_flashrules::AppBoard::Unmarked,
            em_flashrules::AppBoard::Marked,
        );
    if marker != want_marker {
        return Err(Error::from(format!(
            "FAIL: app descriptor {} reads as {marker:?} for the flash gate, expected \
             {want_marker:?}",
            d.project_name
        )));
    }
    if d.date.is_empty() || d.time.is_empty() {
        return Err(Error::from(
            "FAIL: app descriptor has no build date or time",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An app image prefix with the given descriptor strings.
    fn image(version: &str, name: &str) -> Vec<u8> {
        let mut img = vec![0u8; DESC_OFFSET + 256];
        img[0] = 0xE9;
        img[DESC_OFFSET..DESC_OFFSET + 4].copy_from_slice(&MAGIC.to_le_bytes());
        let put = |img: &mut Vec<u8>, at: usize, s: &str| {
            img[DESC_OFFSET + at..DESC_OFFSET + at + s.len()].copy_from_slice(s.as_bytes());
        };
        put(&mut img, VERSION_AT, version);
        put(&mut img, NAME_AT, name);
        put(&mut img, TIME_AT, "12:34:56");
        put(&mut img, DATE_AT, "2026-12-14");
        img
    }

    #[test]
    fn names_fit_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for i in crate::table::IMAGES
            .iter()
            .filter(|i| i.chip == crate::table::Chip::Esp32s3)
        {
            let n = project_name(i.board, i.role);
            assert!(n.len() < STR_LEN, "{n} does not fit with its NUL");
            assert!(n.starts_with("embermesh-"), "{n}");
            // Only the T-Deck images carry the T-Deck's name (it tells a T-Deck from a RAK3112).
            assert_eq!(
                n == TDECK_PROJECT,
                i.board == Board::LilygoTdeck,
                "{}",
                i.bin
            );
            // A marked board's image carries its board's marker and its node role (an
            // uplink or bridge image the plain role's).
            let marked = matches!(
                i.board,
                Board::HeltecV3
                    | Board::HeltecV4
                    | Board::HeltecV4R8
                    | Board::LilygoTbeam1w
                    | Board::StationG2
                    | Board::LilygoTbeamSupreme
            );
            let alias = i.board.alias();
            if marked {
                assert_eq!(
                    n,
                    format!("embermesh-{alias}-{}", i.role.base().name()),
                    "{}",
                    i.bin
                );
            }
            assert_eq!(
                em_flashrules::esp_app_board(&image(embermesh::version::VERSION, &n)),
                if marked || i.board == Board::LilygoTdeck {
                    em_flashrules::AppBoard::Marked(alias)
                } else {
                    em_flashrules::AppBoard::Unmarked
                },
                "{}",
                i.bin
            );
            if i.board == Board::XiaoEsp32s3 {
                assert!(seen.insert(n.clone()), "{n} is not unique");
            }
        }
        assert_eq!(
            project_name(Board::XiaoEsp32s3, Role::Companion),
            "embermesh-companion"
        );
        assert_eq!(
            project_name(Board::XiaoEsp32s3, Role::RoomServerUplink),
            "embermesh-room-server-uplink"
        );
        assert_eq!(
            project_name(Board::XiaoEsp32s3, Role::RepeaterBridgeRs232),
            "embermesh-bridge-rs232"
        );
        assert_eq!(
            project_name(Board::XiaoEsp32s3, Role::RepeaterBridgeEspnow),
            "embermesh-bridge-espnow"
        );
        assert_eq!(
            project_name(Board::LilygoTbeam1w, Role::RoomServerUplink),
            "embermesh-tbeam1w-room-server"
        );
        assert_eq!(
            project_name(Board::LilygoTbeam1w, Role::RepeaterBridgeEspnow),
            "embermesh-tbeam1w-repeater"
        );
        assert_eq!(
            project_name(Board::StationG2, Role::RoomServerUplink),
            "embermesh-g2-room-server"
        );
        assert_eq!(
            project_name(Board::LilygoTbeamSupreme, Role::RoomServer),
            "embermesh-tbeams3-room-server"
        );
    }

    #[test]
    fn the_descriptor_is_read_and_checked() {
        let v = embermesh::version::VERSION;
        let img = image(v, "embermesh-repeater");
        let d = parse(&img).unwrap();
        assert_eq!(d.version, v);
        assert_eq!(d.project_name, "embermesh-repeater");
        assert_eq!(
            (d.time.as_str(), d.date.as_str()),
            ("12:34:56", "2026-12-14")
        );
        check(&img, Board::XiaoEsp32s3, Role::Repeater).unwrap();
        // The right version under another role's name, and the right name under another version.
        assert!(check(&img, Board::XiaoEsp32s3, Role::Companion).is_err());
        assert!(
            check(
                &image("0.1.0", "embermesh-repeater"),
                Board::XiaoEsp32s3,
                Role::Repeater
            )
            .is_err()
        );
    }

    #[test]
    fn the_tdeck_images_carry_the_tdeck_name() {
        let v = embermesh::version::VERSION;
        assert_eq!(TDECK_PROJECT, "embermesh-tdeck-companion");
        // The companion and the UI stress bench image (`bringup`).
        for role in [Role::Companion, Role::Bringup] {
            assert_eq!(project_name(Board::LilygoTdeck, role), TDECK_PROJECT);
            check(&image(v, TDECK_PROJECT), Board::LilygoTdeck, role).unwrap();
            // The plain companion name, or the old T-Deck name, is a build that lost the stamp.
            assert!(check(&image(v, "embermesh-companion"), Board::LilygoTdeck, role).is_err());
            assert!(check(&image(v, "lilygo-tdeck"), Board::LilygoTdeck, role).is_err());
        }
        // A RAK3112 (same partition table) image with the T-Deck name is refused, and the other way
        // round.
        assert_eq!(
            project_name(Board::Rak3112, Role::Companion),
            "embermesh-companion"
        );
        assert!(check(&image(v, TDECK_PROJECT), Board::Rak3112, Role::Companion).is_err());
        check(
            &image(v, "embermesh-companion"),
            Board::Rak3112,
            Role::Companion,
        )
        .unwrap();
    }

    #[test]
    fn a_bad_image_is_refused() {
        assert!(parse(&[]).is_err());
        assert!(parse(&[0u8; DESC_OFFSET + 256]).is_err());
        // A full 32-byte name has no NUL.
        let mut img = image(embermesh::version::VERSION, "x");
        img[DESC_OFFSET + NAME_AT..DESC_OFFSET + NAME_AT + 32].fill(b'a');
        assert!(parse(&img).is_err());
    }
}
