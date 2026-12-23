//! The nRF52840 UF2 bootloader drive: `INFO_UF2.TXT`, `CURRENT.UF2` as an `app.bin`, and what
//! an app image is.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::layout::{NRF52840, layout};
use crate::uf2::{self, APP_LIMIT, PAYLOAD};
use crate::{Error, ErrorKind, Result};

/// The most bytes of `INFO_UF2.TXT` that are read.
pub const MAX_INFO: usize = 16 * 1024;

/// Replaces everything but printable ASCII with `?`.
pub fn clean_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// What `INFO_UF2.TXT` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootInfo {
    /// The bootloader version line, for example `UF2 Bootloader 0.6.1`.
    pub version: String,
    /// The `Model:` line.
    pub model: String,
    /// The `Board-ID:` line.
    pub board_id: String,
    /// The `SoftDevice:` line (for example `S140 version 6.1.1`), when the bootloader prints
    /// one; some do not.
    pub softdevice: Option<String>,
}

impl BootInfo {
    /// The `source` line of `board.txt`.
    pub fn source(&self, what: &str) -> String {
        format!(
            "{what}; bootloader={}; board-id={}; model={}",
            self.version, self.board_id, self.model
        )
    }
}

/// Parses `INFO_UF2.TXT`. Everything is cleaned of control characters.
///
/// # Errors
///
/// The text is over [`MAX_INFO`], or has neither a Model nor a Board-ID line, so it is not a
/// bootloader's description.
pub fn parse_boot_info(text: &str) -> Result<BootInfo> {
    if text.len() > MAX_INFO {
        return Err(Error::new(ErrorKind::BootInfo, "INFO_UF2.TXT is too long"));
    }
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| clean_name(v.trim()))
            .unwrap_or_default()
    };
    let softdevice = Some(value("SoftDevice:")).filter(|v| !v.is_empty());
    let version = text
        .lines()
        .next()
        .map(|l| l.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .map(|l| clean_name(&l))
        .unwrap_or_default();
    let info = BootInfo {
        version,
        model: value("Model:"),
        board_id: value("Board-ID:"),
        softdevice,
    };
    if info.model.is_empty() && info.board_id.is_empty() {
        return Err(Error::new(
            ErrorKind::BootInfo,
            "INFO_UF2.TXT has no Model or Board-ID line: not an Adafruit UF2 bootloader drive",
        ));
    }
    Ok(info)
}

/// The nRF52840 boards that have a UF2 bootloader drive.
///
/// `rak3401-1w` and `rak4631` share one bootloader identity (the stock RAK bootloader reports
/// WisBlock RAK4631 on both), so a drive can never tell them apart: they have the same family
/// words, and the caller's explicit board name and `--serial` are the only guard between them.
/// `heltec-t1` and `heltec-t096` share the family word `heltec` (a plain Heltec id is accepted for
/// both), but an id that names one of them is refused for the other ([`sibling_words`]). The
/// T096's Arduino variant id is `HT-n5262G` (Heltec_nRF52 `boards.txt`: `Mesh Node T096`); it is
/// matched as a whole word ([`whole_ids`]), so it is the T096's and a hard refusal for the T114
/// and the T1, whatever `--allow-unknown-bootloader` says, even when the other field names the
/// requested board (a whole id of another board always wins).
///
/// `xiao-nrf52840` and `seeed-t1000e` share the app base 0x27000 and the family word `seeed`: the
/// Seeed-shipped T1000-E bootloader reads Model `Seeed T1000-E for Meshtastic`, Board-ID
/// `nRF52840-T1000-E-v1`. So the T1000-E's own word is `t1000`, and each of the two refuses an id
/// that names the other ([`sibling_words`]).
///
/// `seeed-sensecap-solar` (the SenseCAP Solar Node P1) has the XIAO nRF52840's app base. The
/// OTAFIX bootloader's Solar build reports Model `Seeed Solar Node P1` and Board-ID
/// `nRF52840-SeeedSenseCAPSolarP1-v1` (`src/boards/sensecap_solar_p1/board.h` in
/// oltaco/Adafruit_nRF52_Bootloader_OTAFIX and meshtastic/nRF52_Bootloader; drive `SENSECAP`).
/// That Board-ID is matched as a whole word ([`whole_ids`]): it is the Solar's own and a hard
/// refusal for the XIAO, the T1000-E and every other board. Some units ship with the plain XIAO
/// bootloader (`nRF52840-SeeedXiao-v1`, drive `XIAO-BOOT`), so a XIAO id is accepted for both the
/// XIAO and the Solar Node, with a warning ([`shared_bootloader_warning`]): the explicit board
/// name and `--serial` are the guard then. An id that says `solar` is the Solar Node's and is
/// refused for the XIAO and the T1000-E.
///
/// `heltec-t114`: Heltec's T114 bootloader (0.9.0) reads Model and Board-ID `HT-n5262`, with no
/// `Heltec`. That id is matched as a whole word ([`whole_ids`]): Heltec's other nRF52840 boards
/// carry ids that start with it (`HT-n5262G`, the T096's, which is whole-word matched for the
/// T096; `HT-n5262-e213`, the Mesh Pocket). The T114 does not share the `heltec` family word, so a T1 or T096 id is refused
/// for it, and an id naming the T114 is refused for the T1 and the T096.
///
/// `seeed-wio-tracker-l1`: the OTAFIX `wio_tracker_l1` build (as Seeed's) reads Model `Seeed
/// TRACKER L1`, Board-ID `TRACKER L1`. It has the XIAO nRF52840's app base and says `Seeed`, but
/// has no family word: only the whole id `TRACKER L1` is its own, and it is a hard refusal for
/// every other board. An id that names the XIAO, the Solar Node or the T1000-E is refused for it.
/// The Wio Tracker L1 1W, which is not supported, reports the same id with its stock bootloader
/// ([`shared_bootloader_warning`]).
///
/// `rak-wismesh-tag`: the OTAFIX `wismesh_tag` build reads Model `WisMesh Tag`, Board-ID
/// `WisMesh-Tag`. Its drive is labelled `RAK4631`, which is not read here. It has no family word
/// (`rak` is the RAK4631's and RAK3401's). RAK ships its RAK4630-based products with the RAK4631's
/// bootloader, and a factory Tag reports `WisBlock-RAK4631-Board`: that id is accepted
/// for the Tag, with a warning ([`shared_bootloader_warning`]). `WisMesh-Tag` is refused for every
/// other board, and a RAK3401 id for the Tag.
///
/// `elecrow-thinknode-m3`: the OTAFIX `thinknode_m3` build (and Meshtastic's list) reads Model
/// `ELECROW ThinkNode-M3`, Board-ID `nRF52840-ThinkNode-M3-v1`. Both are matched as whole words
/// ([`whole_ids`]): the M3's own, and a hard refusal for every other board. The sibling ThinkNode
/// M1 and M6 ids (`nRF52840-ThinkNodeM1-v1`, `nRF52840-ThinkNodeM6-v1`) are refused for the M3.
/// The stock Elecrow bootloader's drive is labelled `ELECROWBOOT`, but its Board-ID is not known,
/// so it is not listed: it is an unknown id, as any other.
///
/// `elecrow-thinknode-m1`: the same with the OTAFIX `thinknode_m1` build, Model `ELECROW
/// ThinkNodeM1`, Board-ID `nRF52840-ThinkNodeM1-v1`. The M3 and M6 ids are refused for it. The
/// stock drive has the M3's label, `ELECROWBOOT`, so the label cannot tell the two apart.
///
/// `lilygo-techo` and `lilygo-techo-lite`: the Lite's stock bootloader (there is no other) reads
/// Model `Lilygo`, Board-ID `T-Echo-Lite-nRF52840`; the T-Echo's reads Model `LilyGo T-Echo`,
/// Board-ID `nRF52840-TEcho-v1` (OTAFIX) or `LilyGo-T-Echo-v1`. The Lite's id starts with the
/// T-Echo's name, so a T-Echo name counts as the Lite's exactly when `lite` follows it
/// ([`names_techo`]), and each board refuses a drive that names the other in either field. The
/// maker's name alone names neither: it is an unknown id for both, and is refused for every board
/// of another maker.
const NRF52_BOARDS: [&str; 14] = [
    "xiao-nrf52840",
    "heltec-t1",
    "rak3401-1w",
    "rak4631",
    "lilygo-techo",
    "heltec-t096",
    "seeed-t1000e",
    "seeed-sensecap-solar",
    "heltec-t114",
    "seeed-wio-tracker-l1",
    "rak-wismesh-tag",
    "elecrow-thinknode-m3",
    "elecrow-thinknode-m1",
    "lilygo-techo-lite",
];

/// The words that put a Model or Board-ID in a board's family.
fn family_words(board: &str) -> &'static [&'static str] {
    match board {
        "xiao-nrf52840" => &["xiao", "seeed"],
        "seeed-t1000e" => &["t1000"],
        "seeed-sensecap-solar" => &["solar", "xiao", "seeed"],
        "heltec-t114" => &["t114"],
        "heltec-t1" => &["heltec", "mesh-node-t1"],
        "heltec-t096" => &["heltec", "t096"],
        "rak3401-1w" | "rak4631" => &["rak"],
        // The RAK4631's bootloader, which a factory Tag has.
        "rak-wismesh-tag" => &["wisblock-rak4631-board"],
        // The Wio Tracker L1 and the ThinkNodes are named by their whole ids only; the two T-Echos
        // by `names_techo`.
        _ => &[],
    }
}

/// Ids that name a board only as a whole word: not followed by a letter, a digit, `-` or `_`.
fn whole_ids(board: &str) -> &'static [&'static str] {
    match board {
        "heltec-t114" => &["ht-n5262"],
        "heltec-t096" => &["ht-n5262g"],
        "seeed-sensecap-solar" => &["nrf52840-seeedsensecapsolarp1-v1"],
        "seeed-wio-tracker-l1" => &["tracker l1"],
        "rak-wismesh-tag" => &["wismesh-tag", "wismesh tag"],
        "elecrow-thinknode-m3" => &["nrf52840-thinknode-m3-v1", "thinknode-m3"],
        "elecrow-thinknode-m1" => &["nrf52840-thinknodem1-v1", "thinknodem1"],
        "lilygo-techo-lite" => &["t-echo-lite-nrf52840"],
        _ => &[],
    }
}

/// The T1's ids, which also contain the `heltec` family word of the T096.
const T1_WORDS: &[&str] = &[
    "heltec-t1",
    "heltec_t1",
    "heltec t1",
    "mesh-node-t1",
    "mesh node t1",
];

/// The words that put a Model or Board-ID on a board's sibling, which shares its family words, and
/// that sibling's name, for each sibling. Checked before the family words: a T1 id (`Heltec-T1`,
/// the OTAFIX bootloader's, or `mesh-node-t1`) is refused for the T096, a T096 id for the T1, and a
/// T114 id for both.
fn sibling_words(board: &str) -> &'static [(&'static [&'static str], &'static str)] {
    match board {
        // The T114 first: `heltec t1` is the start of `heltec t114`.
        "heltec-t096" => &[(&["t114"], "heltec-t114"), (T1_WORDS, "heltec-t1")],
        "heltec-t1" => &[(&["t096"], "heltec-t096"), (&["t114"], "heltec-t114")],
        // Not the T1's words, which start `Heltec T114` too: a T1 id has the `heltec` family word,
        // which is the T1's and not the T114's, so it is refused all the same.
        "heltec-t114" => &[(&["t096"], "heltec-t096")],
        "seeed-t1000e" => &[
            (&["xiao"], "xiao-nrf52840"),
            (&["solar"], "seeed-sensecap-solar"),
        ],
        "xiao-nrf52840" => &[
            (&["t1000"], "seeed-t1000e"),
            (&["solar"], "seeed-sensecap-solar"),
        ],
        "seeed-sensecap-solar" => &[(&["t1000"], "seeed-t1000e")],
        "seeed-wio-tracker-l1" => &[
            // `seeedxiao`: the OTAFIX XIAO ids, where `xiao` does not start a word.
            (&["xiao", "seeedxiao"], "xiao-nrf52840"),
            (&["solar"], "seeed-sensecap-solar"),
            (&["t1000"], "seeed-t1000e"),
        ],
        "rak-wismesh-tag" => &[(&["rak3401"], "rak3401-1w")],
        // This tool does not support the M6, so it is named for the message only.
        "elecrow-thinknode-m3" => &[
            (&["thinknodem1", "thinknode-m1"], "elecrow-thinknode-m1"),
            (&["thinknodem6", "thinknode-m6"], "ThinkNode M6"),
        ],
        "elecrow-thinknode-m1" => &[
            (&["thinknode-m3", "thinknodem3"], "elecrow-thinknode-m3"),
            (&["thinknodem6", "thinknode-m6"], "ThinkNode M6"),
        ],
        _ => &[],
    }
}

/// Whether `w` occurs in `text` at the start of a word (`rak` is in `rak4631`, not in `tracker`).
fn has_word(text: &str, w: &str) -> bool {
    text.match_indices(w).any(|(i, _)| {
        text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric())
    })
}

/// Whether `w` occurs in `text` as a whole word: at the start of a word, and not followed by a
/// letter, a digit, `-` or `_` (`ht-n5262` is in `model: ht-n5262`, not in `ht-n5262g`).
fn has_whole_word(text: &str, w: &str) -> bool {
    text.match_indices(w).any(|(i, _)| {
        let starts = text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let ends = text[i + w.len()..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        starts && ends
    })
}

/// Whether `text` names the T-Echo Lite (`lite`) or the T-Echo: a T-Echo name at the start of a word
/// that is, or is not, followed by `lite`. A text can name both.
fn names_techo(text: &str, lite: bool) -> bool {
    ["techo", "t-echo", "t_echo"].iter().any(|w| {
        text.match_indices(w).any(|(i, _)| {
            let starts = text[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            let rest = text[i + w.len()..].trim_start_matches(['-', '_', ' ']);
            starts && rest.starts_with("lite") == lite
        })
    })
}

/// A warning for a board whose bootloader may share its identity with another board: the Wio
/// Tracker L1 (with the unsupported L1 1W), the WisMesh Tag when the drive shows another identity
/// than its own (the RAK4631's), the
/// RAK4631 when the drive shows the identity a factory WisMesh Tag has too, and the XIAO
/// nRF52840 and the SenseCAP Solar Node P1 when the drive shows the XIAO's identity (the RAK3401
/// and the RAK4631 are the other pair, and are covered in the docs). A Solar image drives P0.02
/// (GNSS wakeup) high, which is the XIAO's user button to GND; a XIAO image on a Solar Node drives
/// the wrong pins. `None` for any other board, and when the drive shows the Solar's own identity
/// (the OTAFIX Solar build), which no XIAO reports.
#[must_use]
pub fn shared_bootloader_warning(board: &str, info: &BootInfo) -> Option<String> {
    if board == "seeed-wio-tracker-l1" {
        return Some(
            "the Wio Tracker L1 1W is a different product, not supported, and its stock \
             bootloader reports the same identity, so this tool cannot tell which board is attached. Do not \
             flash an L1 1W with a Wio Tracker L1 image: its radio power and RF switch are wired \
             differently"
                .into(),
        );
    }
    if board == "rak-wismesh-tag" {
        let text = format!("{} {}", info.model, info.board_id).to_ascii_lowercase();
        let own = whole_ids(board).iter().any(|w| has_whole_word(&text, w));
        return (!own).then(|| {
            "the drive does not show the WisMesh Tag's own bootloader identity (`WisMesh-Tag`). A \
             factory Tag has the RAK4631's bootloader, so this tool cannot tell a Tag from a RAK4631. \
             Make sure the attached board really is a WisMesh Tag, and that --serial is its serial"
                .into()
        });
    }
    if board == "rak4631" {
        let text = format!("{} {}", info.model, info.board_id).to_ascii_lowercase();
        let stock = family_words("rak-wismesh-tag")
            .iter()
            .any(|w| has_word(&text, w));
        return stock.then(|| {
            "a factory RAK WisMesh Tag shows this same bootloader identity, so this tool cannot tell \
             a RAK4631 from a Tag. Never flash a Tag with a RAK4631 image: use `wismesh-tag`. Make \
             sure the attached board really is a RAK4631, and that --serial is its serial"
                .into()
        });
    }
    let (this, other) = match board {
        "seeed-sensecap-solar" => ("seeed-sensecap-solar (solar-p1)", "xiao-nrf52840"),
        "xiao-nrf52840" => ("xiao-nrf52840", "seeed-sensecap-solar (solar-p1)"),
        _ => return None,
    };
    let text = format!("{} {}", info.model, info.board_id).to_ascii_lowercase();
    let own = whole_ids("seeed-sensecap-solar")
        .iter()
        .any(|w| has_whole_word(&text, w))
        || has_word(&text, "solar");
    if own {
        return None;
    }
    Some(format!(
        "the drive shows the XIAO nRF52840's bootloader identity, which {this} and {other} share, \
         so this tool cannot tell which board is attached. A Solar Node image drives P0.02 (GNSS \
         wakeup) high, which is the XIAO nRF52840's user button to GND. Make sure the attached \
         board really is a {this}, and that --serial is its serial"
    ))
}

/// Checks the bootloader's Model and Board-ID against the board. Vendor builds differ, so an
/// unknown ID is accepted (the caller records it); one that clearly belongs to another nRF52840
/// board family is refused. Returns whether the ID was recognised as this board's.
///
/// # Errors
///
/// `board` is not a known board, or the Model or Board-ID names another board
/// ([`ErrorKind::OtherBoard`]).
pub fn check_boot_info(info: &BootInfo, board: &str) -> Result<bool> {
    if layout(board).is_none() {
        return Err(Error::new(
            ErrorKind::Layout,
            format!("unknown board {}", clean_name(board)),
        ));
    }
    let text = format!("{} {}", info.model, info.board_id).to_ascii_lowercase();
    // Each field is read on its own, so that a Board-ID starting with `Lite` cannot turn the
    // Model's T-Echo into a Lite.
    let techo = |lite: bool| {
        [&info.model, &info.board_id]
            .iter()
            .any(|f| names_techo(&f.to_ascii_lowercase(), lite))
    };
    // The Wio Tracker L1 1W is not supported and wired differently: an id that names it is never the
    // L1's.
    if board == "seeed-wio-tracker-l1" && has_word(&text, "1w") {
        return Err(Error::new(
            ErrorKind::OtherBoard,
            format!(
                "the bootloader says Model `{}`, Board-ID `{}`: that is a 1W board, not a {board}; \
                 nothing was written",
                info.model, info.board_id
            ),
        ));
    }
    let hits = |b: &str| {
        family_words(b).iter().any(|w| has_word(&text, w))
            || whole_ids(b).iter().any(|w| has_whole_word(&text, w))
            || match b {
                "lilygo-techo" => techo(false),
                "lilygo-techo-lite" => techo(true),
                _ => false,
            }
    };
    let sibling = sibling_words(board)
        .iter()
        .find(|(words, _)| words.iter().any(|w| has_word(&text, w)))
        .map(|(_, b)| *b)
        // The T114's own words start the T1's (`heltec t1` in `heltec t114`), so the T1's words
        // count for the T114 only as whole words, even when another field names the T114.
        .or_else(|| {
            (board == "heltec-t114" && T1_WORDS.iter().any(|w| has_whole_word(&text, w)))
                .then_some("heltec-t1")
        })
        // Each T-Echo refuses the other's name in either field.
        .or_else(|| match board {
            "lilygo-techo" => techo(true).then_some("lilygo-techo-lite"),
            "lilygo-techo-lite" => techo(false).then_some("lilygo-techo"),
            _ => None,
        });
    // A whole id of another board (the T096's `HT-n5262G`, the T114's `HT-n5262`) is a hard
    // refusal even when another field names this board: a drive that reports both is not this
    // board's.
    let whole_other = || {
        NRF52_BOARDS
            .into_iter()
            .find(|b| *b != board && whole_ids(b).iter().any(|w| has_whole_word(&text, w)))
    };
    let other = match sibling.or_else(whole_other) {
        Some(b) => Some(b),
        None if hits(board) => return Ok(true),
        None => NRF52_BOARDS
            .into_iter()
            .find(|b| *b != board && hits(b))
            // The maker's name alone, for a board of another maker.
            .or_else(|| {
                (!board.starts_with("lilygo-") && has_word(&text, "lilygo"))
                    .then_some("LilyGo board")
            }),
    };
    match other {
        Some(b) => Err(Error::new(
            ErrorKind::OtherBoard,
            format!(
                "the bootloader says Model `{}`, Board-ID `{}`: that is a {b}, not a {board}; \
                 nothing was written",
                info.model, info.board_id
            ),
        )),
        None => Ok(false),
    }
}

/// The `[base, limit)` window of an nRF52840 board's `app.bin`.
fn app_area(board: &str) -> Result<(u32, u32)> {
    let l = layout(board)
        .filter(|l| l.chip == NRF52840)
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Layout,
                format!("{} is not an nRF52840 board", clean_name(board)),
            )
        })?;
    let f = l
        .file("app.bin")
        .ok_or_else(|| Error::new(ErrorKind::Layout, "the board has no app.bin"))?;
    let size = f
        .size
        .ok_or_else(|| Error::new(ErrorKind::Layout, "app.bin has no fixed size"))?;
    let limit = f
        .addr
        .checked_add(size)
        .filter(|l| *l == APP_LIMIT)
        .ok_or_else(|| Error::new(ErrorKind::Layout, "app.bin does not end at the bond store"))?;
    Ok((f.addr, limit))
}

/// The board's `app.bin` out of the bootloader's `CURRENT.UF2`: exactly the size the layout
/// says, erased flash as 0xFF. The file must hold every block of the app area.
///
/// # Errors
///
/// Not an nRF52840 board, or any error of [`uf2::app_from_current`].
pub fn app_from_current_uf2(board: &str, current: &[u8]) -> Result<Vec<u8>> {
    let (base, limit) = app_area(board)?;
    Ok(uf2::app_from_current(current, base, limit, true)?.bytes)
}

/// The board's `bond.bin` out of the bootloader's `CURRENT.UF2`: exactly the bond store window
/// of the layout, erased flash as 0xFF. The file must hold every block of the window, and takes
/// the same rules as [`app_from_current_uf2`] (one family id per file, whichever it is).
///
/// # Errors
///
/// Not an nRF52840 board, [`ErrorKind::Uf2`] when the file is malformed or does not cover the
/// window, or any other error of [`uf2::app_from_current`].
pub fn bond_from_current_uf2(board: &str, current: &[u8]) -> Result<Vec<u8>> {
    let l = layout(board)
        .filter(|l| l.chip == NRF52840)
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Layout,
                format!("{} is not an nRF52840 board", clean_name(board)),
            )
        })?;
    let f = l
        .file("bond.bin")
        .ok_or_else(|| Error::new(ErrorKind::Layout, "the board has no bond.bin"))?;
    let limit = f
        .size
        .and_then(|size| f.addr.checked_add(size))
        .ok_or_else(|| Error::new(ErrorKind::Layout, "bond.bin has no fixed window"))?;
    Ok(uf2::app_from_current(current, f.addr, limit, true)?.bytes)
}

/// What an app image is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    /// Carries the EmberMesh marker the caller supplied.
    Embermesh,
    /// The maint tool image.
    Maint,
    /// The wipe tool image.
    Wipe,
    /// Anything else.
    Foreign,
    /// Erased flash.
    Blank,
}

/// What [`classify_app`] compares an app with. All parts are optional.
#[derive(Debug, Clone, Copy, Default)]
pub struct Known<'a> {
    /// The board's maint tool image, as a UF2 file.
    pub maint: Option<&'a [u8]>,
    /// The board's wipe tool image, as a UF2 file.
    pub wipe: Option<&'a [u8]>,
    /// Bytes that occur in every EmberMesh image and in no other (a version string). Without
    /// it no app is called [`AppKind::Embermesh`].
    pub marker: Option<&'a [u8]>,
}

/// Whether `app` (an image of `base`) holds every block of the UF2 file `tool`.
fn holds(app: &[u8], base: u32, tool: &[u8]) -> Result<bool> {
    let blocks = uf2::parse(tool)?;
    Ok(blocks.iter().all(|b| {
        b.addr
            .checked_sub(base)
            .map(|at| at as usize)
            .and_then(|at| app.get(at..at.checked_add(PAYLOAD)?))
            == Some(&b.data[..])
    }))
}

/// Classifies the `app.bin` of `board`: blank, a tool image, an EmberMesh image or foreign.
/// Erased flash wins, then maint, then wipe, then the marker.
///
/// # Errors
///
/// Not an nRF52840 board, `app` is not the layout's size, or a tool image is not a valid UF2.
pub fn classify_app(board: &str, app: &[u8], known: &Known<'_>) -> Result<AppKind> {
    let (base, limit) = app_area(board)?;
    if app.len() != (limit - base) as usize {
        return Err(Error::new(
            ErrorKind::Size,
            format!("app.bin must be {} bytes, is {}", limit - base, app.len()),
        ));
    }
    if app.iter().all(|b| *b == 0xFF) {
        return Ok(AppKind::Blank);
    }
    if let Some(t) = known.maint
        && holds(app, base, t)?
    {
        return Ok(AppKind::Maint);
    }
    if let Some(t) = known.wipe
        && holds(app, base, t)?
    {
        return Ok(AppKind::Wipe);
    }
    if let Some(m) = known.marker
        && !m.is_empty()
        && app.windows(m.len()).any(|w| w == m)
    {
        return Ok(AppKind::Embermesh);
    }
    Ok(AppKind::Foreign)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    const XIAO: &str = "xiao-nrf52840";
    const BASE: u32 = 0x27000;

    fn bootloader_text() -> &'static str {
        "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0) lib/tinyusb\nModel: Seeed XIAO nRF52840 Sense\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 6.1.1\nDate: Sep  2 2020\n"
    }

    fn solar_info(model: &str, id: &str) -> BootInfo {
        BootInfo {
            version: "UF2 Bootloader 0.9.2-OTAFIX2.3".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: Some("S140 7.3.0".into()),
        }
    }

    #[test]
    fn xiao_and_solar_warn_about_a_shared_xiao_identity_and_nothing_else_does() {
        let xiao = solar_info("Seeed XIAO nRF52840", "nRF52840-SeeedXiao-v1");
        for (b, other) in [
            ("seeed-sensecap-solar", "xiao-nrf52840"),
            ("xiao-nrf52840", "solar-p1"),
        ] {
            let w = shared_bootloader_warning(b, &xiao).unwrap();
            assert!(w.contains(b) && w.contains(other), "{w}");
            assert!(w.contains("P0.02"), "{w}");
        }
        for b in ["rak4631", "heltec-t114", "seeed-t1000e", "nope"] {
            assert!(shared_bootloader_warning(b, &xiao).is_none(), "{b}");
        }
        // An identity with nothing board-specific still warns.
        let blank = solar_info("", "");
        assert!(shared_bootloader_warning("seeed-sensecap-solar", &blank).is_some());
    }

    #[test]
    fn the_solars_own_otafix_identity_is_accepted_only_for_it_and_needs_no_warning() {
        let own = solar_info("Seeed Solar Node P1", "nRF52840-SeeedSenseCAPSolarP1-v1");
        assert!(check_boot_info(&own, "seeed-sensecap-solar").unwrap());
        assert!(shared_bootloader_warning("seeed-sensecap-solar", &own).is_none());
        // The board id alone is enough, whatever the model says.
        let id_only = solar_info("Seeed XIAO nRF52840", "nRF52840-SeeedSenseCAPSolarP1-v1");
        assert!(check_boot_info(&id_only, "seeed-sensecap-solar").unwrap());
        assert!(shared_bootloader_warning("seeed-sensecap-solar", &id_only).is_none());
        for b in NRF52_BOARDS
            .into_iter()
            .filter(|b| *b != "seeed-sensecap-solar")
        {
            for i in [&own, &id_only] {
                let e = check_boot_info(i, b).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::OtherBoard, "{b}");
            }
        }
    }

    #[test]
    fn the_xiao_ids_stay_accepted_for_the_xiao() {
        let plain = solar_info("Seeed XIAO nRF52840", "nRF52840-SeeedXiao-v1");
        let sense = solar_info("Seeed XIAO nRF52840 Sense", "nRF52840-SeeedXiaoSense-v1");
        for i in [&plain, &sense] {
            assert!(check_boot_info(i, "xiao-nrf52840").unwrap());
        }
        assert!(check_boot_info(&plain, "seeed-sensecap-solar").unwrap());
    }

    #[test]
    fn bootloader_text_parses_and_checks() {
        let i = parse_boot_info(bootloader_text()).unwrap();
        assert_eq!(i.version, "UF2 Bootloader 0.6.1");
        assert_eq!(i.board_id, "Seeed_XIAO_nRF52840_Sense");
        assert_eq!(i.softdevice.as_deref(), Some("S140 version 6.1.1"));
        assert!(check_boot_info(&i, XIAO).unwrap());
        let e = check_boot_info(&i, "rak3401-1w").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::OtherBoard);
        assert!(e.to_string().contains("not a rak3401-1w"), "{e}");
        assert!(parse_boot_info("").is_err());
        assert!(parse_boot_info("UF2 Bootloader 0.6.1\nDate: x\n").is_err());
        let u = parse_boot_info("UF2 Bootloader 1\nBoard-ID: Mystery\u{1b}[2J-v9\n").unwrap();
        assert!(!check_boot_info(&u, "lilygo-techo").unwrap());
        assert!(!u.board_id.chars().any(char::is_control));
        assert!(u.source("x").contains("board-id=Mystery"));
        assert_eq!(
            check_boot_info(&u, "nope").unwrap_err().kind(),
            ErrorKind::Layout
        );
    }

    #[test]
    fn oversized_and_odd_info_text_is_refused_without_panic() {
        let big = "Model: x\n".repeat(MAX_INFO);
        assert!(parse_boot_info(&big).is_err());
        let i = parse_boot_info("UF2\nModel:\u{ff}\u{e9}\r\n").unwrap();
        assert_eq!(i.model, "??");
        assert!(parse_boot_info("Model:   \nBoard-ID:\n").is_err());
        // An absent or empty SoftDevice line is `None`; control characters are cleaned.
        assert_eq!(parse_boot_info("UF2\nModel: x\n").unwrap().softdevice, None);
        let e = parse_boot_info("UF2\nModel: x\nSoftDevice:  \n").unwrap();
        assert_eq!(e.softdevice, None);
        let c = parse_boot_info("UF2\nModel: x\nSoftDevice: S1\u{1b}40\n").unwrap();
        assert_eq!(c.softdevice.as_deref(), Some("S1?40"));
    }

    #[test]
    fn family_words_match_whole_words_only() {
        assert!(has_word("wisblock rak4631 board", "rak"));
        assert!(has_word("seeed_xiao_nrf52840", "xiao"));
        assert!(!has_word("gps tracker 9000", "rak"));
        assert!(!has_word("breakout", "rak"));
        let info = BootInfo {
            version: "UF2 Bootloader 1".into(),
            model: "Tracker 9000".into(),
            board_id: "Tracker-9000".into(),
            softdevice: None,
        };
        assert!(!check_boot_info(&info, "lilygo-techo").unwrap());
        assert!(!check_boot_info(&info, "rak3401-1w").unwrap());
    }

    #[test]
    fn the_two_rak_boards_share_one_bootloader_identity() {
        // The stock RAK bootloader names the RAK4631 on both the RAK3401 and the RAK4631, so
        // a drive cannot tell them apart: each board accepts the other's id (the caller's
        // explicit board name and `--serial` are the guard), and no other family is accepted.
        let rak = BootInfo {
            version: "UF2 Bootloader 0.6.1".into(),
            model: "WisBlock RAK4631".into(),
            board_id: "WisBlock-RAK4631-Board".into(),
            softdevice: None,
        };
        assert!(check_boot_info(&rak, "rak3401-1w").unwrap());
        assert!(check_boot_info(&rak, "rak4631").unwrap());
        for other in ["xiao-nrf52840", "heltec-t1", "lilygo-techo"] {
            let e = check_boot_info(&rak, other).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{other}");
        }
        // The same layout, so the same app window.
        assert_eq!(
            app_area("rak4631").unwrap(),
            app_area("rak3401-1w").unwrap()
        );
        assert_eq!(app_area("rak4631").unwrap().0, 0x26000);
        // An unknown id is accepted but not recognised, as for the other boards.
        let other = BootInfo {
            version: "UF2 Bootloader 1".into(),
            model: "Tracker 9000".into(),
            board_id: "Tracker-9000".into(),
            softdevice: None,
        };
        assert!(!check_boot_info(&other, "rak4631").unwrap());
    }

    #[test]
    fn the_two_heltec_boards_share_a_family_but_not_their_own_ids() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.6.1".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        // No T096 bootloader has been seen: a plain Heltec id is accepted for both Heltec boards
        // (the explicit board name and `--serial` are the guard), and the other families refuse it.
        let plain = info("", "Heltec nRF52840");
        assert!(check_boot_info(&plain, "heltec-t096").unwrap());
        assert!(check_boot_info(&plain, "heltec-t1").unwrap());
        // A T096 id is the T096's and refused for the T1.
        for t096 in [
            info("", "Heltec_T096_nRF52840"),
            info("Heltec Mesh Node T096", ""),
        ] {
            assert!(check_boot_info(&t096, "heltec-t096").unwrap());
            let e = check_boot_info(&t096, "heltec-t1").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard);
            assert!(e.to_string().contains("heltec-t096"), "{e}");
        }
        // A T1 id (the stock one, the OTAFIX bootloader's `Heltec-T1`, `mesh-node-t1`, the
        // model line) is the T1's and refused for the T096.
        for t1 in [
            info("", "Heltec_T1_nRF52840"),
            info("m", "Heltec-T1"),
            info("", "mesh-node-t1"),
            info("Heltec Mesh Node T1", ""),
        ] {
            assert!(check_boot_info(&t1, "heltec-t1").unwrap(), "{t1:?}");
            let e = check_boot_info(&t1, "heltec-t096").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{t1:?}");
            assert!(e.to_string().contains("heltec-t1,"), "{e}");
        }
        for id in [
            "Heltec_T096_nRF52840",
            "Heltec_T1_nRF52840",
            "Heltec nRF52840",
        ] {
            for other in [
                "xiao-nrf52840",
                "rak3401-1w",
                "rak4631",
                "lilygo-techo",
                "seeed-t1000e",
            ] {
                let e = check_boot_info(&info("", id), other).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::OtherBoard, "{id} as {other}");
            }
        }
        // A RAK id is refused for the T096.
        let rak = info("WisBlock RAK4631", "WisBlock-RAK4631-Board");
        let e = check_boot_info(&rak, "heltec-t096").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::OtherBoard);
        // The same layout as the T1, so the same app window.
        assert_eq!(
            app_area("heltec-t096").unwrap(),
            app_area("heltec-t1").unwrap()
        );
        assert_eq!(app_area("heltec-t096").unwrap().0, 0x26000);
    }

    #[test]
    fn the_xiao_and_the_t1000e_refuse_each_others_bootloader() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.6.1".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        // What the Seeed-shipped T1000-E bootloader reports (it also says `Seeed`, which is the
        // XIAO's family word, at the same app base 0x27000).
        let t1000e = info("Seeed T1000-E for Meshtastic", "nRF52840-T1000-E-v1");
        assert!(check_boot_info(&t1000e, "seeed-t1000e").unwrap());
        let e = check_boot_info(&t1000e, "xiao-nrf52840").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::OtherBoard);
        assert!(e.to_string().contains("seeed-t1000e"), "{e}");
        // Either line alone is enough.
        for one in [
            info("Seeed T1000-E for Meshtastic", ""),
            info("", "nRF52840-T1000-E-v1"),
            info("", "T1000-E"),
        ] {
            assert!(check_boot_info(&one, "seeed-t1000e").unwrap(), "{one:?}");
            let e = check_boot_info(&one, "xiao-nrf52840").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{one:?}");
        }
        // The XIAO's ids are refused for the T1000-E, `Seeed` and all.
        for xiao in [
            info("Seeed XIAO nRF52840 Sense", "Seeed_XIAO_nRF52840_Sense"),
            info("Seeed XIAO nRF52840", ""),
            info("", "Seeed_XIAO_nRF52840"),
        ] {
            assert!(check_boot_info(&xiao, "xiao-nrf52840").unwrap(), "{xiao:?}");
            let e = check_boot_info(&xiao, "seeed-t1000e").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{xiao:?}");
            assert!(e.to_string().contains("xiao-nrf52840"), "{e}");
        }
        // An id that names both is nobody's.
        let both = info("Seeed XIAO nRF52840", "T1000-E");
        for b in ["xiao-nrf52840", "seeed-t1000e"] {
            let e = check_boot_info(&both, b).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{b}");
        }
        // Every other family refuses a T1000-E id, and the T1000-E refuses theirs.
        for other in [
            "heltec-t1",
            "heltec-t096",
            "rak3401-1w",
            "rak4631",
            "lilygo-techo",
        ] {
            let e = check_boot_info(&t1000e, other).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{other}");
        }
        let rak = info("WisBlock RAK4631", "WisBlock-RAK4631-Board");
        assert_eq!(
            check_boot_info(&rak, "seeed-t1000e").unwrap_err().kind(),
            ErrorKind::OtherBoard
        );
        // `t1000` is matched at the start of a word only, and an unknown id is not recognised.
        assert!(!check_boot_info(&info("xt1000", "Tracker"), "seeed-t1000e").unwrap());
        // The same app window as the XIAO's.
        assert_eq!(
            app_area("seeed-t1000e").unwrap(),
            app_area("xiao-nrf52840").unwrap()
        );
        assert_eq!(app_area("seeed-t1000e").unwrap().0, 0x27000);
    }

    #[test]
    fn the_wio_l1_and_the_wismesh_tag_are_named_by_their_own_ids_only() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.9.2".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        const L1: &str = "seeed-wio-tracker-l1";
        const TAG: &str = "rak-wismesh-tag";
        let l1 = info("Seeed TRACKER L1", "TRACKER L1");
        let tag = info("WisMesh Tag", "WisMesh-Tag");
        for (own, drive) in [(L1, &l1), (TAG, &tag)] {
            assert!(check_boot_info(drive, own).unwrap(), "{own}");
            // Either field alone is enough.
            assert!(check_boot_info(&info(&drive.model, ""), own).unwrap());
            assert!(check_boot_info(&info("", &drive.board_id), own).unwrap());
            // Every other board refuses the id, though `TRACKER L1` comes with `Seeed` and the
            // Tag's drive is labelled RAK4631.
            for other in NRF52_BOARDS.into_iter().filter(|b| *b != own) {
                for d in [drive, &info(&drive.model, ""), &info("", &drive.board_id)] {
                    let e = check_boot_info(d, other).unwrap_err();
                    assert_eq!(e.kind(), ErrorKind::OtherBoard, "{own} as {other}");
                    assert!(e.to_string().contains(own), "{own} as {other}: {e}");
                }
            }
        }
        // A factory Tag has the RAK4631's bootloader: accepted, with a warning. Never for the L1.
        for (model, id) in [
            ("WisBlock RAK4631", "WisBlock-RAK4631-Board"),
            ("", "WisBlock-RAK4631-Board"),
            ("WisMesh Tag", "WisBlock-RAK4631-Board"),
        ] {
            let d = info(model, id);
            assert!(check_boot_info(&d, TAG).unwrap(), "{model} / {id}");
            let e = check_boot_info(&d, L1).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{model} / {id}");
        }
        let w = shared_bootloader_warning(TAG, &info("WisBlock RAK4631", "WisBlock-RAK4631-Board"))
            .unwrap();
        assert!(w.contains("RAK4631") && w.contains("WisMesh Tag"), "{w}");
        // The RAK4631 gets the reverse warning on that identity only.
        let stock = info("WisBlock RAK4631", "WisBlock-RAK4631-Board");
        let w = shared_bootloader_warning("rak4631", &stock).unwrap();
        assert!(w.contains("WisMesh Tag"), "{w}");
        assert!(shared_bootloader_warning("rak4631", &info("RAK4631", "RAK4631-R")).is_none());
        // An id that names the unsupported 1W is refused for the L1 (the last one is what an
        // upgraded 1W reports).
        for id in [
            "TRACKER L1 1W",
            "TRACKER L1-1W",
            "Seeed Tracker L1 Pro 1W",
            "nRF52840-WioTracker-L1-Pro-1W",
        ] {
            let e = check_boot_info(&info("Seeed TRACKER L1", id), L1).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{id}");
        }
        // The ids of the other boards are refused for both.
        for (model, id) in [
            ("RAK4631 WisBlock", "RAK4631-R"),
            ("WisBlock RAK3401", "WisBlock-RAK3401-Board"),
            ("Seeed XIAO nRF52840", "nRF52840-SeeedXiao-v1"),
            ("Seeed Solar Node P1", "nRF52840-SeeedSenseCAPSolarP1-v1"),
            ("Seeed T1000-E for Meshtastic", "nRF52840-T1000-E-v1"),
            ("Heltec Mesh Node T1", "Heltec-T1"),
            ("HT-n5262", "HT-n5262"),
            ("", "HT-n5262G"),
            ("LilyGo T-Echo", "nRF52840-TEcho-v1"),
        ] {
            for target in [L1, TAG] {
                let e = check_boot_info(&info(model, id), target).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::OtherBoard, "{id} as {target}");
            }
        }
        // A drive that mixes its own id with another board's is refused.
        for (target, model, id) in [
            (L1, "Seeed XIAO nRF52840", "TRACKER L1"),
            (L1, "Seeed TRACKER L1", "nRF52840-SeeedXiao-v1"),
            (L1, "Seeed TRACKER L1", "nRF52840-T1000-E-v1"),
            (TAG, "WisMesh Tag", "WisBlock-RAK3401-Board"),
            (TAG, "WisMesh Tag", "TRACKER L1"),
        ] {
            let e = check_boot_info(&info(model, id), target).unwrap_err();
            assert_eq!(
                e.kind(),
                ErrorKind::OtherBoard,
                "{model} / {id} as {target}"
            );
        }
        // Ids that only start like these, or name a family, are nobody's: unknown.
        for (target, id) in [
            (L1, "TRACKER L10"),
            (L1, "Tracker"),
            (TAG, "WisMesh-Tag2"),
            (TAG, "WisMesh-Pocket"),
        ] {
            assert!(!check_boot_info(&info("", id), target).unwrap(), "{id}");
        }
        // The L1 is warned about the unsupported 1W on every drive; a Tag with its own id is not.
        let w = shared_bootloader_warning(L1, &l1).unwrap();
        assert!(w.contains("1W"), "{w}");
        assert!(shared_bootloader_warning(TAG, &tag).is_none());
        assert_eq!(app_area(L1).unwrap(), app_area(XIAO).unwrap());
        assert_eq!(app_area(TAG).unwrap(), app_area("rak4631").unwrap());
    }

    #[test]
    fn the_thinknode_m1_is_named_by_its_own_id_only() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.9.2".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        const M1: &str = "elecrow-thinknode-m1";
        for own in [
            info("ELECROW ThinkNodeM1", "nRF52840-ThinkNodeM1-v1"),
            info("", "nRF52840-ThinkNodeM1-v1"),
        ] {
            assert!(check_boot_info(&own, M1).unwrap());
            for b in NRF52_BOARDS.into_iter().filter(|b| *b != M1) {
                let e = check_boot_info(&own, b).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::OtherBoard, "{b}");
                assert!(
                    e.to_string().contains("that is a elecrow-thinknode-m1"),
                    "{b}"
                );
            }
        }
        // The M3 and the M6 are refused, also when the other field names the M1.
        for (model, id) in [
            ("ELECROW ThinkNode-M3", "nRF52840-ThinkNode-M3-v1"),
            ("ELECROW ThinkNodeM6", "nRF52840-ThinkNodeM6-v1"),
            ("ELECROW ThinkNodeM1", "nRF52840-ThinkNode-M3-v1"),
            ("ELECROW ThinkNodeM6", "nRF52840-ThinkNodeM1-v1"),
        ] {
            let e = check_boot_info(&info(model, id), M1).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{model} {id}");
        }
        // Other boards' ids are refused; the unknown stock id and near names are only unknown.
        for (model, id) in [
            ("LilyGo T-Echo", "nRF52840-TEcho-v1"),
            ("Lilygo", "T-Echo-Lite-nRF52840"),
            ("WisBlock RAK4631", "WisBlock-RAK4631-Board"),
        ] {
            assert!(check_boot_info(&info(model, id), M1).is_err(), "{id}");
        }
        for id in ["ELECROWBOOT", "nRF52840-ThinkNodeM1-v2", "ThinkNodeM10"] {
            assert!(!check_boot_info(&info("", id), M1).unwrap(), "{id}");
        }
    }

    #[test]
    fn the_two_techos_never_take_each_others_bootloader() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.6.1".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        const TECHO: &str = "lilygo-techo";
        const LITE: &str = "lilygo-techo-lite";
        let refused = |i: &BootInfo, board: &str, is: &str| {
            let e = check_boot_info(i, board).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{i:?} as {board}");
            assert!(
                e.to_string().contains(&format!("that is a {is}, not")),
                "{e}"
            );
        };
        // The Lite's stock bootloader, as its INFO_UF2.TXT reads, and with either field missing.
        for i in [
            info("Lilygo", "T-Echo-Lite-nRF52840"),
            info("", "T-Echo-Lite-nRF52840"),
            info("LilyGo T-Echo Lite", ""),
            info("", "nRF52840-TEchoLite-v1"),
        ] {
            assert!(check_boot_info(&i, LITE).unwrap(), "{i:?}");
            for b in NRF52_BOARDS.into_iter().filter(|b| *b != LITE) {
                refused(&i, b, LITE);
            }
        }
        // A real T-Echo's.
        for i in [
            info("LilyGo T-Echo", "nRF52840-TEcho-v1"),
            info("LilyGo T-Echo", "LilyGo-T-Echo-v1"),
            info("Lilygo", "nRF52840-TEcho-v1"),
            info("LilyGo T-Echo", ""),
            info("", "LilyGo_T-Echo_nRF52840"),
            info("LilyGo T-Echo", "Lite-nRF52840"),
        ] {
            assert!(check_boot_info(&i, TECHO).unwrap(), "{i:?}");
            for b in NRF52_BOARDS.into_iter().filter(|b| *b != TECHO) {
                refused(&i, b, TECHO);
            }
        }
        // One field each: neither board takes it.
        let mixed = info("LilyGo T-Echo", "T-Echo-Lite-nRF52840");
        refused(&mixed, TECHO, LITE);
        refused(&mixed, LITE, TECHO);
        // The maker alone: unknown for its own boards, refused for the others.
        let bare = info("Lilygo", "nRF52840-Mystery-v1");
        for b in NRF52_BOARDS {
            if b.starts_with("lilygo-") {
                assert!(!check_boot_info(&bare, b).unwrap(), "{b}");
            } else {
                refused(&bare, b, "LilyGo board");
            }
        }
    }

    #[test]
    fn the_thinknode_m3_is_named_by_its_own_id_only() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.9.2".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        const M3: &str = "elecrow-thinknode-m3";
        let own = info("ELECROW ThinkNode-M3", "nRF52840-ThinkNode-M3-v1");
        let model_only = info(&own.model, "");
        let id_only = info("", &own.board_id);
        for drive in [&own, &model_only, &id_only] {
            assert!(check_boot_info(drive, M3).unwrap(), "{drive:?}");
            for other in NRF52_BOARDS.into_iter().filter(|b| *b != M3) {
                let e = check_boot_info(drive, other).unwrap_err();
                assert_eq!(e.kind(), ErrorKind::OtherBoard, "{other}");
                assert!(e.to_string().contains(M3), "{other}: {e}");
            }
        }
        assert!(shared_bootloader_warning(M3, &own).is_none());
        // The sibling ThinkNodes are refused, also when the other field names the M3.
        for (model, id) in [
            ("ELECROW ThinkNodeM1", "nRF52840-ThinkNodeM1-v1"),
            ("ELECROW ThinkNodeM6", "nRF52840-ThinkNodeM6-v1"),
            ("", "nRF52840-ThinkNodeM1-v1"),
            ("ELECROW ThinkNodeM6", ""),
            ("ELECROW ThinkNode-M3", "nRF52840-ThinkNodeM1-v1"),
            ("ELECROW ThinkNodeM6", "nRF52840-ThinkNode-M3-v1"),
        ] {
            let e = check_boot_info(&info(model, id), M3).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{model} / {id}");
        }
        // Other boards' ids are refused for the M3.
        for id in [
            "WisBlock-RAK4631-Board",
            "nRF52840-SeeedXiao-v1",
            "HT-n5262",
            "TRACKER L1",
            "WisMesh-Tag",
            "nRF52840-T1000-E-v1",
        ] {
            let e = check_boot_info(&info("", id), M3).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{id}");
        }
        // Whatever the stock bootloader says, and ids that only start like the M3's, are unknown.
        for id in ["ELECROWBOOT", "nRF52840-ThinkNode-M3-v2", "ThinkNode-M30"] {
            assert!(!check_boot_info(&info("", id), M3).unwrap(), "{id}");
        }
        assert_eq!(app_area(M3).unwrap(), app_area("rak4631").unwrap());
    }

    #[test]
    fn the_t114_is_named_by_its_whole_heltec_id() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.9.0".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        // What Heltec's T114 bootloader (0.9.0) reports.
        let t114 = info("HT-n5262", "HT-n5262");
        assert!(check_boot_info(&t114, "heltec-t114").unwrap());
        for one in [info("HT-n5262", ""), info("", "HT-n5262"), info("", "T114")] {
            assert!(check_boot_info(&one, "heltec-t114").unwrap(), "{one:?}");
        }
        // Every other board refuses it, the two other Heltec boards included.
        for other in NRF52_BOARDS.into_iter().filter(|b| *b != "heltec-t114") {
            let e = check_boot_info(&t114, other).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{other}");
            assert!(e.to_string().contains("heltec-t114"), "{other}: {e}");
        }
        // An id that names the T114 in words is refused for the T1 and the T096, though it says
        // Heltec.
        let named = info("Heltec T114", "");
        for other in ["heltec-t1", "heltec-t096"] {
            let e = check_boot_info(&named, other).unwrap_err();
            assert!(e.to_string().contains("heltec-t114"), "{other}: {e}");
        }
        // Heltec ids that only start with the T114's are not the T114's.
        for near in ["HT-n5262-e213", "HT-n52620", "xHT-n5262"] {
            assert!(
                !check_boot_info(&info("", near), "heltec-t114").unwrap(),
                "{near}"
            );
        }
        // The T096's `HT-n5262G` is a hard refusal for the T114 and the T1, and the T096's own.
        for other in ["heltec-t114", "heltec-t1"] {
            let e = check_boot_info(&info("HT-n5262G", "HT-n5262G"), other).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{other}");
            assert!(e.to_string().contains("heltec-t096"), "{other}: {e}");
        }
        assert!(check_boot_info(&info("", "HT-n5262G"), "heltec-t096").unwrap());
        // A drive that mixes the T114's id with the T096's is refused for both, whichever field
        // holds which.
        for (model, id) in [
            ("HT-n5262", "HT-n5262G"),
            ("HT-n5262G", "HT-n5262"),
            ("Heltec T114", "HT-n5262G"),
            ("T114", "HT-n5262G"),
        ] {
            let e = check_boot_info(&info(model, id), "heltec-t114").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{model} {id}");
            assert!(e.to_string().contains("heltec-t096"), "{model} {id}: {e}");
        }
        for (model, id) in [("HT-n5262G", "HT-n5262"), ("HT-n5262", "HT-n5262G")] {
            let e = check_boot_info(&info(model, id), "heltec-t096").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{model} {id}");
            assert!(e.to_string().contains("heltec-t114"), "{model} {id}: {e}");
        }
        // Not whole-word: not the T096's.
        assert!(!check_boot_info(&info("", "HT-n5262GX"), "heltec-t096").unwrap());
        // `Heltec T114` is the T114's, though `heltec t1` (a T1 id) starts it.
        assert!(check_boot_info(&named, "heltec-t114").unwrap());
        // The T1's and the T096's ids, and a plain Heltec id (the T1 family), are refused for the
        // T114.
        for (id, named) in [
            ("Heltec_T096_nRF52840", "heltec-t096"),
            ("Heltec-T1", "heltec-t1"),
            ("mesh-node-t1", "heltec-t1"),
            ("Heltec nRF52840", "heltec-t1"),
        ] {
            let e = check_boot_info(&info("", id), "heltec-t114").unwrap_err();
            assert!(e.to_string().contains(named), "{id}: {e}");
        }
        // A T1 id is refused for the T114 even when the other field names the T114.
        for (model, id) in [
            ("Heltec T114", "Heltec-T1"),
            ("Heltec-T1", "Heltec T114"),
            ("T114", "mesh-node-t1"),
            ("Heltec T114", "mesh node t1"),
        ] {
            let e = check_boot_info(&info(model, id), "heltec-t114").unwrap_err();
            assert_eq!(e.kind(), ErrorKind::OtherBoard, "{model} {id}");
            assert!(e.to_string().contains("heltec-t1"), "{model} {id}: {e}");
        }
        // A valid `Heltec T114` model with the plain T114 id is still the T114's.
        assert!(check_boot_info(&info("Heltec T114", "HT-n5262"), "heltec-t114").unwrap());
        // The T1's layout: S140 6.1.1, app at 0x26000.
        assert_eq!(
            app_area("heltec-t114").unwrap(),
            app_area("heltec-t1").unwrap()
        );
    }

    #[test]
    fn the_solar_node_shares_the_xiao_identity_but_not_its_own() {
        let info = |model: &str, id: &str| BootInfo {
            version: "UF2 Bootloader 0.6.2".into(),
            model: model.into(),
            board_id: id.into(),
            softdevice: None,
        };
        // A XIAO bootloader (the Adafruit `xiao_nrf52840_ble` board) is accepted for both.
        let xiao = info("Seeed XIAO nRF52840", "nRF52840-SeeedXiao-v1");
        assert!(check_boot_info(&xiao, "seeed-sensecap-solar").unwrap());
        assert!(check_boot_info(&xiao, "xiao-nrf52840").unwrap());
        // An id that says Solar is the Solar Node's only.
        let solar = info("Seeed SenseCAP Solar", "");
        assert!(check_boot_info(&solar, "seeed-sensecap-solar").unwrap());
        for other in ["xiao-nrf52840", "seeed-t1000e"] {
            let e = check_boot_info(&solar, other).unwrap_err();
            assert!(
                e.to_string().contains("seeed-sensecap-solar"),
                "{other}: {e}"
            );
        }
        // The T1000-E's id is refused for the Solar Node, and so are the other families.
        let t1000e = info("Seeed T1000-E for Meshtastic", "nRF52840-T1000-E-v1");
        let e = check_boot_info(&t1000e, "seeed-sensecap-solar").unwrap_err();
        assert!(e.to_string().contains("seeed-t1000e"), "{e}");
        for id in [
            "WisBlock-RAK4631-Board",
            "HT-n5262",
            "Heltec-T1",
            "LilyGo-T-Echo-v1",
        ] {
            let r = check_boot_info(&info("", id), "seeed-sensecap-solar");
            assert_eq!(r.unwrap_err().kind(), ErrorKind::OtherBoard, "{id}");
        }
        // The XIAO's layout: S140 7.3.0, app at 0x27000.
        assert_eq!(
            app_area("seeed-sensecap-solar").unwrap(),
            app_area("xiao-nrf52840").unwrap()
        );
    }

    #[test]
    fn other_families_are_refused_for_every_board() {
        let ids = [
            ("xiao-nrf52840", "Seeed_XIAO_nRF52840_Sense"),
            ("heltec-t1", "mesh-node-t1"),
            ("rak3401-1w", "RAK4631-R"),
            ("lilygo-techo", "LilyGo-T-Echo-v1"),
            ("seeed-t1000e", "nRF52840-T1000-E-v1"),
            ("heltec-t114", "HT-n5262"),
            ("seeed-wio-tracker-l1", "TRACKER L1"),
            ("rak-wismesh-tag", "WisMesh-Tag"),
            ("elecrow-thinknode-m3", "nRF52840-ThinkNode-M3-v1"),
            ("elecrow-thinknode-m1", "nRF52840-ThinkNodeM1-v1"),
            ("lilygo-techo-lite", "T-Echo-Lite-nRF52840"),
        ];
        for (own, id) in ids {
            let info = BootInfo {
                version: "UF2 Bootloader 0.6.1".into(),
                model: String::new(),
                board_id: id.into(),
                softdevice: None,
            };
            for (target, _) in ids {
                let r = check_boot_info(&info, target);
                if target == own {
                    assert!(r.unwrap(), "{own} as {target}");
                } else {
                    assert!(r.is_err(), "{own} id as {target}");
                }
            }
        }
    }

    fn app(len: usize) -> Vec<u8> {
        let size = (APP_LIMIT - BASE) as usize;
        (0..size)
            .map(|i| if i < len { (i % 251) as u8 } else { 0xFF })
            .collect()
    }

    fn current_of(app: &[u8], base: u32) -> Vec<u8> {
        let mut blocks: Vec<(u32, [u8; PAYLOAD])> = Vec::new();
        for a in (0x1000..0xEA000u32).step_by(PAYLOAD) {
            let mut d = [0xFFu8; PAYLOAD];
            if a >= base && a < APP_LIMIT {
                let at = (a - base) as usize;
                d.copy_from_slice(&app[at..at + PAYLOAD]);
            } else {
                d[0] = 1;
            }
            blocks.push((a, d));
        }
        uf2::encode(&blocks, 0x239A_0029)
    }

    #[test]
    fn current_uf2_gives_an_exact_size_app_bin() {
        let a = app(5000);
        let got = app_from_current_uf2(XIAO, &current_of(&a, BASE)).unwrap();
        assert_eq!(got.len(), (APP_LIMIT - BASE) as usize);
        assert_eq!(got, a);
        // Heltec's app starts one page lower.
        let t1 = app_from_current_uf2("heltec-t1", &current_of(&app(10), BASE)).unwrap();
        assert_eq!(t1.len(), (APP_LIMIT - 0x26000) as usize);
        assert_eq!(t1[0x1000..], app(10)[..]);
    }

    #[test]
    fn current_uf2_refuses_bad_boards_and_short_files() {
        let a = app(10);
        let cur = current_of(&a, BASE);
        for b in ["rak3112", "xiao-nrf54l15", "", "nope"] {
            assert_eq!(
                app_from_current_uf2(b, &cur).unwrap_err().kind(),
                ErrorKind::Layout
            );
        }
        assert!(app_from_current_uf2(XIAO, &cur[..cur.len() - 512]).is_err());
        assert!(app_from_current_uf2(XIAO, &[]).is_err());
        assert!(app_from_current_uf2(XIAO, b"not a uf2 file").is_err());
        // Missing blocks inside the app area.
        let one = uf2::encode(&[(BASE, [1; PAYLOAD])], 1);
        assert!(
            app_from_current_uf2(XIAO, &one)
                .unwrap_err()
                .to_string()
                .contains("short")
        );
    }

    #[test]
    fn bond_window_from_current_uf2() {
        const BOND: u32 = 0xD_0000;
        let list = |ranges: &[(u32, u32)]| -> Vec<(u32, [u8; PAYLOAD])> {
            ranges
                .iter()
                .flat_map(|(lo, hi)| (*lo..*hi).step_by(PAYLOAD))
                .map(|a| (a, [(a >> 8) as u8; PAYLOAD]))
                .collect()
        };
        let blocks = |lo: u32, hi: u32, fam: u32| uf2::encode(&list(&[(lo, hi)]), fam);
        // A stock bootloader's family id works; blocks around the window are dropped.
        let cur = uf2::encode(
            &list(&[(0x1000, 0x2000), (BOND - 0x1000, BOND + 0x4000 + 0x1000)]),
            0x239a_0071,
        );
        let bond = bond_from_current_uf2("heltec-t1", &cur).unwrap();
        assert_eq!(bond.len(), 0x4000);
        assert_eq!(bond[0], (BOND >> 8) as u8);
        assert_eq!(bond[PAYLOAD], ((BOND + 256) >> 8) as u8);
        // Every nRF52840 board has the same window.
        for b in [
            "xiao-nrf52840",
            "rak3401-1w",
            "rak4631",
            "lilygo-techo",
            "heltec-t096",
            "seeed-t1000e",
            "seeed-sensecap-solar",
            "heltec-t114",
            "seeed-wio-tracker-l1",
            "rak-wismesh-tag",
            "elecrow-thinknode-m3",
            "elecrow-thinknode-m1",
            "lilygo-techo-lite",
        ] {
            assert_eq!(bond_from_current_uf2(b, &cur).unwrap(), bond);
        }
        // Short, absent, mixed families, nothing, junk, wrong board.
        let short = blocks(BOND, BOND + 0x4000 - 0x100, 1);
        assert_eq!(
            bond_from_current_uf2("heltec-t1", &short)
                .unwrap_err()
                .kind(),
            ErrorKind::Uf2
        );
        let app_only = blocks(0x26000, BOND, 1);
        assert_eq!(
            bond_from_current_uf2("heltec-t1", &app_only)
                .unwrap_err()
                .kind(),
            ErrorKind::Uf2
        );
        let mut mixed = blocks(BOND, BOND + 0x4000, 1);
        // Change the family of the last block (offset 28 of the block).
        let at = mixed.len() - 512 + 28;
        mixed[at] ^= 1;
        assert!(bond_from_current_uf2("heltec-t1", &mixed).is_err());
        assert!(bond_from_current_uf2("heltec-t1", &[]).is_err());
        assert!(bond_from_current_uf2("heltec-t1", b"junk").is_err());
        for b in ["xiao-nrf54l15", "xiao-esp32s3", "nope"] {
            assert_eq!(
                bond_from_current_uf2(b, &cur).unwrap_err().kind(),
                ErrorKind::Layout
            );
        }
    }

    #[test]
    fn classification() {
        let mut maint = app(0);
        maint[..PAYLOAD].fill(7);
        let maint_uf2 = uf2::encode(&[(BASE, [7; PAYLOAD])], uf2::FAMILY);
        let wipe_uf2 = uf2::encode(&[(BASE, [9; PAYLOAD])], uf2::FAMILY);
        let known = Known {
            maint: Some(&maint_uf2),
            wipe: Some(&wipe_uf2),
            marker: Some(b"EmberMesh"),
        };
        let c = |a: &[u8]| classify_app(XIAO, a, &known).unwrap();
        assert_eq!(c(&app(0)), AppKind::Blank);
        assert_eq!(c(&maint), AppKind::Maint);
        let mut wipe = app(0);
        wipe[..PAYLOAD].fill(9);
        assert_eq!(c(&wipe), AppKind::Wipe);
        let mut em = app(100);
        em[300..309].copy_from_slice(b"EmberMesh");
        assert_eq!(c(&em), AppKind::Embermesh);
        assert_eq!(c(&app(100)), AppKind::Foreign);
        // Nothing is called EmberMesh without a marker.
        assert_eq!(
            classify_app(XIAO, &em, &Known::default()).unwrap(),
            AppKind::Foreign
        );
        // An empty marker matches nothing.
        let k = Known {
            marker: Some(b""),
            ..Known::default()
        };
        assert_eq!(classify_app(XIAO, &em, &k).unwrap(), AppKind::Foreign);
    }

    #[test]
    fn classification_refuses_wrong_sizes_boards_and_tools() {
        let known = Known::default();
        let e = classify_app(XIAO, &[0xFF; 10], &known).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Size);
        assert!(classify_app(XIAO, &[], &known).is_err());
        assert!(classify_app("rak3112", &app(1), &known).is_err());
        let bad = Known {
            maint: Some(b"junk"),
            ..Known::default()
        };
        assert!(classify_app(XIAO, &app(1), &bad).is_err());
        // A tool block outside the app area is not "held".
        let high = uf2::encode(&[(0x1000, [1; PAYLOAD])], uf2::FAMILY);
        let k = Known {
            maint: Some(&high),
            ..Known::default()
        };
        assert_eq!(classify_app(XIAO, &app(1), &k).unwrap(), AppKind::Foreign);
        let _ = vec![0u8; 0];
    }
}
