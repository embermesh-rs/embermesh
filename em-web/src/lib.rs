//! JS bindings of EmberMesh's safety-critical Rust, for the web flasher.
//!
//! The browser runs the same code as the firmware and `cargo xtask`: the foreign-image rules
//! (`em-flashrules`), the backup format (`em-backup`), the maint codec (`em-maint`), the OTA
//! package check (`embermesh::ota_image`) and the manifest signature. The TypeScript types are
//! in the custom section below and equal `flasher/src/wasm/types.ts`.
//!
//! Every input is untrusted. No export panics on any input: sizes are bounded by the crates
//! underneath, numbers are checked to be integers in range, and a failure throws
//! `{ code, message }` (an `Error` with a `code`), where `code` is a stable `E_*` string.

// The parameters of the exports are named as in the TypeScript declarations (camelCase), because
// wasm-bindgen copies the Rust names into the generated .d.ts.
#![allow(non_snake_case)]

use em_age::{AgeError, DEFAULT_MAX_LOG_N};
use em_backup::archive::{pack_archive, unpack_archive};
use em_backup::drive::{
    AppKind, BootInfo, Known, app_from_current_uf2, bond_from_current_uf2, check_boot_info,
    classify_app, parse_boot_info,
};
use em_backup::envelope::{EnvelopeParams, HEADER_LEN, envelope_header, envelope_parse};
use em_backup::gdfu::{gdfu_after_check, gdfu_check};
use em_backup::layout::Space;
use em_backup::manifest::board_text as make_board_text;
use em_backup::otafix::{Pinned, otafix_after_check, otafix_check};
use em_flashrules::{
    AppBoard, BoardGate, Chip, Code, Confirm, EmbeddedPsram, Finding, Format, NodeFacts,
    PsramCheck, Step, TableKind, Verdict, check, esp_app_board, esp_board_gate, esp_psram_check,
    esp_release_layout, esp_table_kind, psram_twin,
};
use em_maint::Receiver;
use em_maint::args::Info;
use js_sys::{Object, Reflect, Uint8Array};
use wasm_bindgen::prelude::*;
use zeroize::Zeroizing;

pub mod board_page;
mod error;
mod js;
mod rules;

use board_page::{BoardPage, BoardPorts, BootloaderHints, UsbFilter};
pub use error::WebError;
use js::{
    array, bytes, get_bytes, get_number, get_string, number, obj, region, set, take_bytes, to_bytes,
};
use rules::{canonical_board, canonical_layout, uint};

#[wasm_bindgen(typescript_custom_section)]
const TYPES: &str = r#"
export interface EmError {
  code: string;
  message: string;
}

export type Chip = "ESP32-S3" | "nRF52840" | "nRF54L15";
export interface Region {
  addr: number;
  len: number;
}
export type BackupFileName = "lfs.bin" | "bond.bin" | "app.bin" | "ext.bin" | "full.bin";
export interface BackupFile {
  name: BackupFileName;
  space: "flash" | "qspi" | "esp-flash" | "rram";
  addr: number;
  size: number;
}
export type BoardReleaseStatus = "released" | "untested" | "unreleased";

/** A USB id the browser's port chooser filters on; `pid` null: any product of that vendor. */
export interface UsbFilter { vid: number; pid: number | null }
export interface BoardPorts {
  /** The running app's port. */
  app: UsbFilter[];
  /** The port in the bootloader. */
  bootloader: UsbFilter[];
  /** Ids that only ever mean the bootloader's serial-only DFU mode. */
  serialOnly: UsbFilter[];
  /** The maint tool's port. */
  maint: UsbFilter[];
}
/** How to bring an nRF52840 board's bootloader up by hand. */
export interface BootloaderHints {
  /** The reset control as a noun phrase; null: the board has none. */
  reset: string | null;
  /** No reset button: how to open the bootloader, imperative phrase, no full stop. */
  enter: string | null;
  /** No reset button: how to force a restart, imperative phrase, no parentheses, no full stop. */
  restart: string | null;
  /** OTAFIX Bluetooth DFU name. */
  bleName: string | null;
  /** OTAFIX drive label. */
  drive: string | null;
  /** The vendor bootloader's drive label where it differs. */
  stockDrive: string | null;
  /** Extra sentences when the drive's Board-ID is unknown. */
  unknownIdNote: string | null;
}
export interface BoardPage {
  /** The name a person knows the board by. */
  title: string;
  maker: string;
  /** Other search words, space separated, "" for none. */
  aliases: string;
  check: string | null;
  antenna: string | null;
  /** The board has a built-in screen that EmberMesh does not support yet: what the person sees. */
  screen: string | null;
  connect: string | null;
  downloadMode: string | null;
  /** All empty for nRF54L15 (WebUSB probe). */
  ports: BoardPorts;
  /** nRF52840 only, null elsewhere. */
  hints: BootloaderHints | null;
  /** The OTAFIX update passed on the bench on this board. */
  otafixTested: boolean;
  /** The GDFU install passed on the bench on this board. */
  gdfuTested: boolean;
}

export interface BoardInfo {
  name: string;
  alias: string;
  chip: Chip;
  flashSize: number;
  app: Region;
  data: Region[];
  ext: Region | null;
  backupFiles: BackupFile[];
  status: BoardReleaseStatus;
  /** How the board's USB port reaches the chip; null for the nRF boards (no ESP32-S3). */
  usb: "usb-serial-jtag" | "uart-bridge" | null;
  /** USB vendor and product ids of the port in `usb` (the bridge's, or the chip's own). */
  usbIds: { vid: number; pid: number }[];
  /** Bytes of PSRAM inside the chip's package, as the board's chip variant has it; null when the board does not declare it. */
  embeddedPsram: number | null;
  /** The start of the project name in the app descriptor of this board's images; null for a board whose images carry no marker. */
  appMarker: string | null;
  /** What the flasher shows for the board. */
  page: BoardPage;
}

export type Format = "EspMerged" | "EspApp" | "Uf2" | "IntelHex" | "Elf" | "RawBin";
export type Step =
  | { kind: "write"; addr: number; from: number; len: number }
  | { kind: "eraseOtadata"; addr: number; len: number }
  | { kind: "program"; format: Format; spans: Region[] };
export interface Finding {
  code: string;
  detail: string;
}
export interface Verdict {
  format: Format | null;
  plan: { format: Format; steps: Step[]; touches: Region[] } | null;
  needsNodeTable: boolean;
  confirm: ("ReplaceBootloader" | "BoardUnverified")[];
  warnings: Finding[];
  refusals: Finding[];
}
export type TableKind = { kind: "ours" } | { kind: "foreign"; why: string } | { kind: "blank" };
/** What an ESP32-S3 app's descriptor says about its board; `board` is the canonical name. */
export type EspAppBoard =
  | { kind: "none" }
  | { kind: "unmarked" }
  | { kind: "marked"; alias: string; board: string };
/** The board gate for an image onto a node whose table is ours: go on, go on only with a current backup of the node, or the refusal code. */
export type EspBoardGate = "pass" | "needs-backup" | "E_ESP_OTHER_BOARD";
/** The chip's embedded PSRAM against the board's. In a contradiction, `alsoLooksLike` is a second board with the same chip as `looksLike`, which the eFuse cannot tell apart; name both. */
export type EspPsramCheck =
  | { kind: "notChecked" }
  | { kind: "match"; found: string }
  | { kind: "unread"; expected: string }
  | { kind: "contradiction"; expected: string; found: string; looksLike: string | null; alsoLooksLike: string | null };
export interface EspReleaseLayout {
  boot: Region;
  appSlot: Region;
  appInMerged: Region;
  otadata: Region;
}

export interface OtaInfo {
  board: string;
  role: string;
  version: string;
  bodyOffset: 160;
  bodyLen: number;
}

export interface OtaInspect {
  board: string;
  role: string;
  version: string;
  bodyOffset: 160;
  bodyLen: number;
  sha256: string;
  unsigned: boolean;
}

export interface BootInfo {
  version: string;
  model: string;
  boardId: string;
  softdevice?: string | null;
}

export interface OtafixPinned {
  name: string;
  version: string;
  boardId: string;
  replacesBoardIds?: string[];
  softdevice: string;
}

export interface OtafixPlan {
  stock: boolean;
  from: string;
  to: string;
  appBase: number;
}

export interface GdfuPlan {
  from: string;
  to: string;
  appBase: number;
  /** The installed bootloader is not GDFU. */
  switching: boolean;
  /** The same version is installed again (to change the radio band). */
  reinstall: boolean;
}

export type MaintCmd = 1 | 2 | 3 | 4 | 5;
export type MaintRegion = 1 | 2 | 3;
export interface MaintChecked {
  deviceId: string;
  board: string;
  files: { file: BackupFileName; region: MaintRegion; len: number }[];
  writeDisabled: boolean;
  wdtMs: number;
}

export interface BackupMeta {
  board: string;
  chip: Chip;
  source: string;
  device: string | null;
  files: BackupFileName[];
}
export interface EnvelopeParams {
  kdf: 1;
  mKib: number;
  t: number;
  p: number;
  salt: Uint8Array;
  iv: Uint8Array;
}
"#;

type Out<T> = Result<T, WebError>;

// ---- boards ----

fn space_name(s: Space) -> &'static str {
    match s {
        Space::Rram => "rram",
        Space::Flash => "flash",
        Space::Qspi => "qspi",
        Space::EspFlash => "esp-flash",
        // A stock image is not read from the board: it is not a backup file.
        Space::Stock => "stock",
    }
}

/// The release status of every board, by canonical name: `released`, `untested` (released, marked
/// untested: not tested on hardware or not soaked yet) or `unreleased` (development and test
/// only). It repeats `Board::status` in `xtask/src/table.rs`; an xtask test keeps the two equal.
pub const BOARD_STATUS: &[(&str, &str)] = &[
    ("xiao-nrf52840", "released"),
    ("heltec-t1", "released"),
    ("rak3401-1w", "released"),
    ("lilygo-techo", "released"),
    ("xiao-nrf54l15", "released"),
    ("ablabs-xiao-nrf54l15-lr2021", "unreleased"),
    ("xiao-esp32s3", "released"),
    ("rak3112", "untested"),
    ("rak4631", "released"),
    ("lilygo-tdeck", "released"),
    ("heltec-t096", "released"),
    ("heltec-v3", "untested"),
    ("heltec-v4", "untested"),
    ("heltec-v4r8", "untested"),
    ("seeed-t1000e", "released"),
    ("lilygo-tbeam-1w", "released"),
    ("seeed-sensecap-solar", "untested"),
    ("heltec-t114", "untested"),
    ("seeed-wio-tracker-l1", "untested"),
    ("rak-wismesh-tag", "untested"),
    ("station-g2", "untested"),
    ("lilygo-tbeam-supreme", "untested"),
    ("elecrow-thinknode-m3", "untested"),
    ("elecrow-thinknode-m1", "untested"),
    ("lilygo-techo-lite", "untested"),
];

/// How a board's USB port reaches its chip, and what else the flasher may check about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardUsb {
    /// `usb-serial-jtag` (the ESP32-S3's own port) or `uart-bridge` (a USB-UART chip in front of
    /// UART0); `None` for a board that is not an ESP32-S3.
    pub kind: Option<&'static str>,
    /// The `(vendor id, product id)` pairs the port shows.
    pub ids: &'static [(u16, u16)],
    /// Bytes of PSRAM inside the chip's package; `None` when not declared for the board.
    pub embedded_psram: Option<u32>,
}

/// The ESP32-S3's own USB-Serial-JTAG, the same id in ROM download mode and in the app.
/// Source: Espressif; fw-nrf/tools/tests/test_tools.py "303a:1001".
const JTAG: &[(u16, u16)] = &[(0x303A, 0x1001)];
/// The CP2102 USB-UART bridge on the Heltec V3 (many other devices have it too).
/// Source: Silicon Labs CP210x default id.
const CP210X: &[(u16, u16)] = &[(0x10C4, 0xEA60)];

/// The USB facts of the board `name` (canonical name). An unknown name and the nRF boards have
/// none.
pub fn board_usb(name: &str) -> BoardUsb {
    const MIB: u32 = 1024 * 1024;
    let (kind, ids, embedded_psram) = match name {
        // ESP32-S3FN8: no PSRAM.
        "heltec-v3" => (Some("uart-bridge"), CP210X, Some(0)),
        // ESP32-S3R2: 2 MB quad PSRAM.
        "heltec-v4" => (Some("usb-serial-jtag"), JTAG, Some(2 * MIB)),
        // ESP32-S3R8: 8 MB octal PSRAM.
        "heltec-v4r8" => (Some("usb-serial-jtag"), JTAG, Some(8 * MIB)),
        // ESP32-S3R8 and ESP32-S3FN16R8: 8 MB octal PSRAM.
        "xiao-esp32s3" | "lilygo-tdeck" => (Some("usb-serial-jtag"), JTAG, Some(8 * MIB)),
        // ESP32-S3-WROOM-1 N16R8 (an ESP32-S3R8): 8 MB octal PSRAM. EmberMesh runs the chip's
        // own USB-Serial-JTAG; stock MeshCore shows another product on the same port.
        "lilygo-tbeam-1w" => (Some("usb-serial-jtag"), JTAG, Some(8 * MIB)),
        // ESP32-S3-WROOM-1 N16R8: 8 MB octal PSRAM.
        "station-g2" => (Some("usb-serial-jtag"), JTAG, Some(8 * MIB)),
        // ESP32-S3FN8: no embedded PSRAM (its 8 MB PSRAM is external).
        "lilygo-tbeam-supreme" => (Some("usb-serial-jtag"), JTAG, Some(0)),
        // The RAK3112's PSRAM is not confirmed: not declared, not checked.
        "rak3112" => (Some("usb-serial-jtag"), JTAG, None),
        _ => (None, &[][..], None),
    };
    BoardUsb {
        kind,
        ids,
        embedded_psram,
    }
}

/// The release status of the board `name` (see [`BOARD_STATUS`]); `None` for an unknown name.
pub fn board_status(name: &str) -> Option<&'static str> {
    BOARD_STATUS
        .iter()
        .find_map(|&(n, status)| (n == name).then_some(status))
}

fn usb_filters(ids: &[UsbFilter]) -> js_sys::Array {
    array(ids.iter().map(|f| {
        let o = obj();
        set(&o, "vid", f.vid);
        set(&o, "pid", f.pid.map_or(JsValue::NULL, JsValue::from));
        o
    }))
}

fn board_ports(p: &BoardPorts) -> Object {
    let o = obj();
    set(&o, "app", usb_filters(p.app));
    set(&o, "bootloader", usb_filters(p.bootloader));
    set(&o, "serialOnly", usb_filters(p.serial_only));
    set(&o, "maint", usb_filters(p.maint));
    o
}

/// A string, or `null`.
fn text_or_null(t: Option<&str>) -> JsValue {
    t.map_or(JsValue::NULL, JsValue::from_str)
}

fn bootloader_hints(h: &BootloaderHints) -> Object {
    let o = obj();
    set(&o, "reset", text_or_null(h.reset));
    set(&o, "enter", text_or_null(h.enter));
    set(&o, "restart", text_or_null(h.restart));
    set(&o, "bleName", text_or_null(h.ble_name));
    set(&o, "drive", text_or_null(h.drive));
    set(&o, "stockDrive", text_or_null(h.stock_drive));
    set(&o, "unknownIdNote", text_or_null(h.unknown_id_note));
    o
}

fn board_page_value(p: &BoardPage) -> Object {
    let o = obj();
    set(&o, "title", p.title);
    set(&o, "maker", p.maker);
    set(&o, "aliases", p.aliases);
    set(&o, "check", text_or_null(p.check));
    set(&o, "antenna", text_or_null(p.antenna));
    set(&o, "screen", text_or_null(p.screen));
    set(&o, "connect", text_or_null(p.connect));
    set(&o, "downloadMode", text_or_null(p.download_mode));
    set(&o, "ports", board_ports(&p.ports));
    set(
        &o,
        "hints",
        p.hints
            .map_or(JsValue::NULL, |h| bootloader_hints(&h).into()),
    );
    set(&o, "otafixTested", p.otafix_tested);
    set(&o, "gdfuTested", p.gdfu_tested);
    o
}

/// Every board: name, alias, chip, flash size, app window, data windows, external flash, the
/// files a backup of it holds and what the flasher shows for it. The single source of the site's
/// boards.
#[wasm_bindgen(unchecked_return_type = "BoardInfo[]")]
pub fn boards() -> JsValue {
    let list = em_flashrules::BOARDS.iter().map(|b| {
        let o = obj();
        set(&o, "name", b.name);
        set(&o, "alias", b.alias);
        set(&o, "chip", b.chip.as_str());
        set(&o, "flashSize", b.flash_size);
        set(&o, "app", region(b.app.addr, b.app.len));
        set(
            &o,
            "data",
            array(b.data.iter().map(|r| region(r.addr, r.len))),
        );
        set(
            &o,
            "ext",
            b.ext
                .map_or(JsValue::NULL, |r| region(r.addr, r.len).into()),
        );
        let files = em_backup::layout::layout(b.name)
            .into_iter()
            .flat_map(|l| l.regions())
            .filter_map(|f| {
                let size = f.size?;
                let o = obj();
                set(&o, "name", f.name);
                set(&o, "space", space_name(f.space));
                set(&o, "addr", f.addr);
                set(&o, "size", size);
                Some(o)
            });
        set(&o, "backupFiles", array(files));
        let usb = board_usb(b.name);
        set(&o, "usb", usb.kind.map_or(JsValue::NULL, JsValue::from_str));
        set(
            &o,
            "usbIds",
            array(usb.ids.iter().map(|&(vid, pid)| {
                let o = obj();
                set(&o, "vid", vid);
                set(&o, "pid", pid);
                o
            })),
        );
        set(
            &o,
            "embeddedPsram",
            usb.embedded_psram.map_or(JsValue::NULL, JsValue::from),
        );
        set(
            &o,
            "appMarker",
            b.marker_prefix.map_or(JsValue::NULL, JsValue::from_str),
        );
        // Every board has a page (a test checks it), so there is no generic one to fall back to.
        if let Some(p) = board_page::page(b.name) {
            set(&o, "page", board_page_value(p));
        }
        // A board missing from the table is withheld, never shown as released.
        set(&o, "status", board_status(b.name).unwrap_or("unreleased"));
        o
    });
    array(list).into()
}

// ---- em-flashrules ----

fn format_name(f: Format) -> &'static str {
    match f {
        Format::EspMerged => "EspMerged",
        Format::EspApp => "EspApp",
        Format::Uf2 => "Uf2",
        Format::IntelHex => "IntelHex",
        Format::Elf => "Elf",
        Format::RawBin => "RawBin",
    }
}

fn finding(f: &Finding) -> Object {
    let o = obj();
    set(&o, "code", f.code.as_str());
    set(&o, "detail", f.detail.as_str());
    o
}

fn step(s: &Step) -> Object {
    let o = obj();
    match s {
        Step::WriteBytes { addr, from, len } => {
            set(&o, "kind", "write");
            set(&o, "addr", *addr);
            set(&o, "from", *from);
            set(&o, "len", *len);
        }
        Step::EraseOtadata { addr, len } => {
            set(&o, "kind", "eraseOtadata");
            set(&o, "addr", *addr);
            set(&o, "len", *len);
        }
        Step::Program { format, spans } => {
            set(&o, "kind", "program");
            set(&o, "format", format_name(*format));
            set(
                &o,
                "spans",
                array(spans.iter().map(|r| region(r.addr, r.len))),
            );
        }
    }
    o
}

fn verdict(v: &Verdict) -> Object {
    let o = obj();
    set(
        &o,
        "format",
        v.format.map_or(JsValue::NULL, |f| format_name(f).into()),
    );
    let plan = v.plan.as_ref().map_or(JsValue::NULL, |p| {
        let o = obj();
        set(&o, "format", format_name(p.format));
        set(&o, "steps", array(p.steps.iter().map(step)));
        set(
            &o,
            "touches",
            array(p.touches.iter().map(|r| region(r.addr, r.len))),
        );
        o.into()
    });
    set(&o, "plan", plan);
    set(&o, "needsNodeTable", v.needs_node_table);
    set(
        &o,
        "confirm",
        array(v.confirm.iter().map(|c| match c {
            Confirm::ReplaceBootloader => "ReplaceBootloader",
            Confirm::BoardUnverified => "BoardUnverified",
        })),
    );
    set(&o, "warnings", array(v.warnings.iter().map(finding)));
    set(&o, "refusals", array(v.refusals.iter().map(finding)));
    o
}

/// Judges a foreign image for a board (`cargo xtask flash --foreign` rules). `espTable` is the
/// node's 0x1000 bytes at 0x8000, for an ESP32-S3 app image.
#[wasm_bindgen(js_name = checkForeign, unchecked_return_type = "Verdict")]
pub fn check_foreign(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] image: &[u8],
    espTable: Option<js_sys::Uint8Array>,
) -> Out<JsValue> {
    let spec = canonical_board(board)?;
    let table = espTable.map(|t| t.to_vec());
    let facts = NodeFacts {
        esp_table: table.as_deref(),
    };
    Ok(verdict(&check(spec, image, &facts)).into())
}

/// Whether an ESP32-S3 partition table (0x1000 bytes at 0x8000) is EmberMesh's own for the board.
#[wasm_bindgen(js_name = espTableKind, unchecked_return_type = "TableKind")]
pub fn esp_table_kind_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] table: &[u8],
) -> Out<JsValue> {
    let spec = canonical_board(board)?;
    let o = obj();
    match esp_table_kind(spec, table) {
        TableKind::Ours => set(&o, "kind", "ours"),
        TableKind::Blank => set(&o, "kind", "blank"),
        TableKind::Foreign(why) => {
            set(&o, "kind", "foreign");
            set(&o, "why", why);
        }
    }
    Ok(o.into())
}

/// Where the parts of a merged ESP32-S3 release go on the flash. Throws unless the image's
/// partition table is EmberMesh's own for the board.
#[wasm_bindgen(js_name = espReleaseLayout, unchecked_return_type = "EspReleaseLayout")]
pub fn esp_release_layout_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] merged: &[u8],
) -> Out<JsValue> {
    let spec = canonical_board(board)?;
    let l = esp_release_layout(spec, merged).map_err(|c: Code| {
        WebError::new(
            c.as_str(),
            format!("not a merged EmberMesh release for {board}"),
        )
    })?;
    let o = obj();
    set(&o, "boot", region(l.boot.addr, l.boot.len));
    set(&o, "appSlot", region(l.app_slot.addr, l.app_slot.len));
    set(
        &o,
        "appInMerged",
        region(l.app_in_merged.addr, l.app_in_merged.len),
    );
    set(&o, "otadata", region(l.otadata.addr, l.otadata.len));
    Ok(o.into())
}

/// The canonical name of the ESP32-S3 board `board`.
fn esp_board(board: &str) -> Out<&'static em_flashrules::BoardSpec> {
    let spec = canonical_board(board)?;
    if spec.chip != Chip::Esp32s3 {
        return Err(WebError::input(format!("{board} is not an ESP32-S3 board")));
    }
    Ok(spec)
}

/// The JS value of what an app descriptor says about its board.
fn app_board_value(a: AppBoard<'_>) -> Object {
    let o = obj();
    match a {
        AppBoard::None => set(&o, "kind", "none"),
        AppBoard::Unmarked => set(&o, "kind", "unmarked"),
        AppBoard::Marked(alias) => {
            set(&o, "kind", "marked");
            set(&o, "alias", alias);
            // Every marker is a board's alias (or name); a legacy marker maps to its board too.
            let name = em_flashrules::board(alias).map_or(alias, |b| b.name);
            set(&o, "board", name);
        }
    }
    o
}

/// Which board the app descriptor at the start of an ESP32-S3 app (`head`: the first bytes of
/// the slot the bootloader starts, at least 0x70) marks. Never throws: a short or hostile
/// buffer is `{ kind: "none" }` or `{ kind: "unmarked" }`.
#[wasm_bindgen(js_name = espAppBoard, unchecked_return_type = "EspAppBoard")]
pub fn esp_app_board_js(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] head: &[u8],
) -> JsValue {
    app_board_value(esp_app_board(head)).into()
}

/// The words of the board gate's verdict.
pub fn board_gate_word(g: Result<BoardGate, Code>) -> &'static str {
    match g {
        Ok(BoardGate::Pass) => "pass",
        Ok(BoardGate::NeedsBackup) => "needs-backup",
        Err(c) => c.as_str(),
    }
}

/// The board gate (`cargo xtask flash`'s) for an image for `board` onto a node of ours (its
/// partition table is ours for `board`: `espTableKind` said `ours`) whose active app starts with
/// `head`: `"pass"`, `"needs-backup"` (go on only with a current backup of the node) or the
/// refusal code `"E_ESP_OTHER_BOARD"` (refused, backup or not). Throws `E_BOARD_UNKNOWN` for an
/// unknown board and `E_INPUT` for a board that is not an ESP32-S3.
#[wasm_bindgen(js_name = espBoardGate, unchecked_return_type = "EspBoardGate")]
pub fn esp_board_gate_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] head: &[u8],
) -> Out<String> {
    let spec = esp_board(board)?;
    Ok(board_gate_word(esp_board_gate(spec, esp_app_board(head))).to_owned())
}

/// The eFuse reading of [`esp_psram_check_js`]: both words, or `None` (unread) when `word5` is
/// absent. A missing word is never read as zero bits, which would decode as "no PSRAM".
///
/// # Errors
///
/// `E_INPUT` for a word that is not an integer from 0 to 2^32 - 1.
pub fn psram_reading(word4: f64, word5: Option<f64>) -> Out<Option<EmbeddedPsram>> {
    let w4 = uint("word4", word4, u64::from(u32::MAX))?;
    let Some(w5) = word5 else {
        return Ok(None);
    };
    let w5 = uint("word5", w5, u64::from(u32::MAX))?;
    // `uint` bounded both by u32::MAX.
    Ok(Some(EmbeddedPsram::from_efuse(w4 as u32, w5 as u32)))
}

/// Judges the chip's embedded PSRAM, from eFuse block 1 words 4 and 5 (`0x60007054` and
/// `0x60007058`), for `board`. Leave `word5` out (`undefined` or `null`) when it was not read:
/// the result is then `unread` (warn and go on), never a reading of "no PSRAM". `contradiction`
/// refuses. Throws `E_BOARD_UNKNOWN` for an unknown board, `E_INPUT` for a board that is not an
/// ESP32-S3 or a word that is not a 32-bit unsigned integer.
#[wasm_bindgen(js_name = espPsramCheck, unchecked_return_type = "EspPsramCheck")]
pub fn esp_psram_check_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "number")] word4: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "number | undefined")] word5: &JsValue,
) -> Out<JsValue> {
    let spec = esp_board(board)?;
    let w4 = number("word4", word4)?;
    let w5 = if word5.is_undefined() || word5.is_null() {
        None
    } else {
        Some(number("word5", word5)?)
    };
    let found = psram_reading(w4, w5)?;
    let o = obj();
    match esp_psram_check(spec, found) {
        PsramCheck::NotChecked => set(&o, "kind", "notChecked"),
        PsramCheck::Match => {
            set(&o, "kind", "match");
            // A match always has a reading.
            set(&o, "found", found.map_or("", EmbeddedPsram::label));
        }
        PsramCheck::Unread { expected } => {
            set(&o, "kind", "unread");
            set(&o, "expected", expected.label());
        }
        PsramCheck::Contradiction {
            expected,
            found,
            looks_like,
        } => {
            set(&o, "kind", "contradiction");
            set(&o, "expected", expected.label());
            set(&o, "found", found.label());
            set(
                &o,
                "looksLike",
                looks_like.map_or(JsValue::NULL, JsValue::from_str),
            );
            set(
                &o,
                "alsoLooksLike",
                psram_twin(found).map_or(JsValue::NULL, JsValue::from_str),
            );
        }
    }
    Ok(o.into())
}

// ---- OTA package and manifest ----

/// Checks an ESP32-S3 OTA package as the device does, under the OTA public key. `role` is the
/// xtask role name.
#[wasm_bindgen(js_name = verifyOta, unchecked_return_type = "OtaInfo")]
pub fn verify_ota(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] pkg: &[u8],
    board: &str,
    role: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] otaPubkey: &[u8],
) -> Out<JsValue> {
    let c = rules::verify_ota(pkg, board, role, otaPubkey)?;
    let o = obj();
    set(&o, "board", c.board);
    set(&o, "role", c.role);
    set(&o, "version", c.version);
    set(&o, "bodyOffset", ota_image_header_len());
    set(&o, "bodyLen", c.body_len);
    Ok(o.into())
}

/// Checks an ESP32-S3 OTA package for `board` and `role` (the xtask role name) without its
/// signature, which the device checks itself: for a page that sends a local file to a device.
#[wasm_bindgen(js_name = inspectOta, unchecked_return_type = "OtaInspect")]
pub fn inspect_ota(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] pkg: &[u8],
    board: &str,
    role: &str,
) -> Out<JsValue> {
    let i = rules::inspect_ota(pkg, board, role)?;
    let o = obj();
    set(&o, "board", i.checked.board);
    set(&o, "role", i.checked.role);
    set(&o, "version", i.checked.version);
    set(&o, "bodyOffset", ota_image_header_len());
    set(&o, "bodyLen", i.checked.body_len);
    set(&o, "sha256", i.sha256);
    set(&o, "unsigned", i.unsigned);
    Ok(o.into())
}

const fn ota_image_header_len() -> u32 {
    embermesh::ota_image::HEADER_LEN as u32
}

/// Whether `sig` (64 bytes) is `pubkey`'s Ed25519 signature of the manifest bytes under the
/// manifest domain. A key that cannot verify gives `false`; wrong lengths throw. The site calls
/// it once per key of its key set.
#[wasm_bindgen(js_name = verifyManifest)]
pub fn verify_manifest(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] pubkey: &[u8],
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] manifest: &[u8],
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] sig: &[u8],
) -> Out<bool> {
    rules::verify_manifest(pubkey, manifest, sig)
}

/// The 64 signature bytes in the text of a `.sig` file (what `cargo xtask sign-manifest`
/// writes): exactly 128 lowercase hex digits and at most one final `\n`. Throws `E_SIG` on
/// anything else.
#[wasm_bindgen(js_name = parseManifestSig)]
pub fn parse_manifest_sig(text: &str) -> Out<Vec<u8>> {
    rules::parse_manifest_sig(text)
}

// ---- nRF52 bootloader drive ----

/// Parses the text of `INFO_UF2.TXT`.
#[wasm_bindgen(js_name = parseBootInfo, unchecked_return_type = "BootInfo")]
pub fn parse_boot_info_js(text: &str) -> Out<JsValue> {
    let i = parse_boot_info(text)?;
    Ok(boot_info_to_js(&i).into())
}

fn boot_info_to_js(i: &BootInfo) -> Object {
    let o = obj();
    set(&o, "version", i.version.as_str());
    set(&o, "model", i.model.as_str());
    set(&o, "boardId", i.board_id.as_str());
    match &i.softdevice {
        Some(sd) => set(&o, "softdevice", sd.as_str()),
        None => set(&o, "softdevice", JsValue::NULL),
    }
    o
}

/// Checks the bootloader's description against the board: `"match"`, `"unknown"` (a Board-ID
/// this tool does not know), or throws `E_BOOT_OTHER_BOARD`.
#[wasm_bindgen(js_name = checkBootInfo, unchecked_return_type = "\"match\" | \"unknown\"")]
pub fn check_boot_info_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "BootInfo")] info: &JsValue,
) -> Out<String> {
    let layout = canonical_layout(board)?;
    let info = BootInfo {
        version: get_string(info, "version")?,
        model: get_string(info, "model")?,
        board_id: get_string(info, "boardId")?,
        softdevice: None,
    };
    Ok(if check_boot_info(&info, layout.board)? {
        "match"
    } else {
        "unknown"
    }
    .to_owned())
}

/// What to check before going on with `board` when the bootloader drive `info` describes may be
/// another board's too. `null` means that no warning is defined for this case, not that the identity
/// is unique: the RAK3401 and the RAK4631 share a stock bootloader, and the RAK3401 gets `null`. A
/// warning only: [`check_boot_info_js`] makes the refusals. Throws `E_BOARD_UNKNOWN` for an unknown board.
#[wasm_bindgen(js_name = sharedBootloaderWarning, unchecked_return_type = "string | null")]
pub fn shared_bootloader_warning_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "BootInfo")] info: &JsValue,
) -> Out<JsValue> {
    let spec = canonical_board(board)?;
    let info = BootInfo {
        version: get_string(info, "version")?,
        model: get_string(info, "model")?,
        board_id: get_string(info, "boardId")?,
        softdevice: None,
    };
    Ok(text_or_null(board_page::shared_bootloader_warning(
        spec.name, &info,
    )))
}

/// The board's `app.bin` (exact size) out of the bootloader's `CURRENT.UF2`.
#[wasm_bindgen(js_name = appFromCurrentUf2)]
pub fn app_from_current_uf2_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] current: &[u8],
) -> Out<Vec<u8>> {
    let layout = canonical_layout(board)?;
    Ok(app_from_current_uf2(layout.board, current)?)
}

/// The board's `bond.bin` (exact size) out of the bootloader's `CURRENT.UF2`; `E_UF2` when the
/// file does not cover the whole bond window.
#[wasm_bindgen(js_name = bondFromCurrentUf2)]
pub fn bond_from_current_uf2_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] current: &[u8],
) -> Out<Vec<u8>> {
    let layout = canonical_layout(board)?;
    Ok(bond_from_current_uf2(layout.board, current)?)
}

/// The most bytes of pinned JSON that are read.
const PINNED_MAX: usize = 16 * 1024;

/// The `bootloader` object of the release manifest, as JSON text.
fn pinned_from_json(text: &str) -> Out<Pinned> {
    if text.len() > PINNED_MAX {
        return Err(WebError::input("the pinned bootloader JSON is too long"));
    }
    let v = js_sys::JSON::parse(text)
        .map_err(|_| WebError::input("the pinned bootloader is not valid JSON"))?;
    let replaces = Reflect::get(&v, &JsValue::from_str("replacesBoardIds"))
        .ok()
        .filter(|r| !r.is_undefined() && !r.is_null());
    let replaces_board_ids = match replaces {
        None => Vec::new(),
        Some(r) => {
            let a = r
                .dyn_ref::<js_sys::Array>()
                .ok_or_else(|| WebError::input("replacesBoardIds must be an array"))?;
            // Bounded before it is copied; the checks refuse a list that is too long.
            a.iter()
                .take(64)
                .map(|e| {
                    e.as_string()
                        .ok_or_else(|| WebError::input("replacesBoardIds must hold strings"))
                })
                .collect::<Out<Vec<String>>>()?
        }
    };
    Ok(Pinned {
        name: get_string(&v, "name")?,
        version: get_string(&v, "version")?,
        board_id: get_string(&v, "boardId")?,
        replaces_board_ids,
        softdevice: get_string(&v, "softdevice")?,
    })
}

/// Decides whether the pinned OTAFIX bootloader (`pinnedJson`: the manifest's `bootloader`
/// object) may be installed on `board` over the one `infoText` (`INFO_UF2.TXT`) describes.
/// Throws `E_OTAFIX_BOARD`, `E_OTAFIX_VERSION`, `E_OTAFIX_NOT_NEWER`, `E_OTAFIX_SD`,
/// `E_OTAFIX_INPUT`, or `E_BOOT_INFO` / `E_LAYOUT`.
#[wasm_bindgen(js_name = otafixCheck, unchecked_return_type = "OtafixPlan")]
pub fn otafix_check_js(board: &str, infoText: &str, pinnedJson: &str) -> Out<JsValue> {
    let layout = canonical_layout(board)?;
    let info = parse_boot_info(infoText)?;
    let pinned = pinned_from_json(pinnedJson)?;
    let plan = otafix_check(layout.board, &info, &pinned)?;
    let o = obj();
    set(&o, "stock", plan.stock);
    set(&o, "from", plan.from.as_str());
    set(&o, "to", plan.to.as_str());
    set(&o, "appBase", plan.app_base);
    Ok(o.into())
}

/// Checks the `INFO_UF2.TXT` read after the update: it must show the pinned version and
/// Board-ID, else `E_OTAFIX_NOT_APPLIED`.
#[wasm_bindgen(js_name = otafixAfterCheck)]
pub fn otafix_after_check_js(infoText: &str, pinnedJson: &str) -> Out<()> {
    let info = parse_boot_info(infoText)?;
    let pinned = pinned_from_json(pinnedJson)?;
    Ok(otafix_after_check(&info, &pinned)?)
}

/// Decides whether the pinned GDFU bootloader (`pinnedJson`: the manifest's `bootloader`
/// object) may be installed on `board` over the one `infoText` (`INFO_UF2.TXT`) describes.
/// `reinstall` allows the installed version again, to change the radio band. Throws
/// `E_GDFU_INPUT`, `E_GDFU_BOARD`, `E_GDFU_SD`, `E_GDFU_NOT_NEWER`, `E_GDFU_VERSION`, or
/// `E_BOOT_INFO` / `E_LAYOUT`.
#[wasm_bindgen(js_name = gdfuCheck, unchecked_return_type = "GdfuPlan")]
pub fn gdfu_check_js(
    board: &str,
    infoText: &str,
    pinnedJson: &str,
    reinstall: bool,
) -> Out<JsValue> {
    let layout = canonical_layout(board)?;
    let info = parse_boot_info(infoText)?;
    let pinned = pinned_from_json(pinnedJson)?;
    let plan = gdfu_check(layout.board, &info, &pinned, reinstall)?;
    let o = obj();
    set(&o, "from", plan.from.as_str());
    set(&o, "to", plan.to.as_str());
    set(&o, "appBase", plan.app_base);
    set(&o, "switching", plan.switching);
    set(&o, "reinstall", plan.reinstall);
    Ok(o.into())
}

/// Checks the `INFO_UF2.TXT` read after a GDFU install: it must show the pinned version and
/// Board-ID, else `E_GDFU_NOT_APPLIED`.
#[wasm_bindgen(js_name = gdfuAfterCheck)]
pub fn gdfu_after_check_js(infoText: &str, pinnedJson: &str) -> Out<()> {
    let info = parse_boot_info(infoText)?;
    let pinned = pinned_from_json(pinnedJson)?;
    Ok(gdfu_after_check(&info, &pinned)?)
}

/// What an `app.bin` is. Without the tool images to compare against, only `"blank"` (erased) and
/// `"foreign"` come out of the bytes; the driver decides `"embermesh"` from the USB identity.
#[wasm_bindgen(js_name = classifyApp, unchecked_return_type = "\"embermesh\" | \"maint\" | \"wipe\" | \"foreign\" | \"blank\"")]
pub fn classify_app_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] app: &[u8],
) -> Out<String> {
    let layout = canonical_layout(board)?;
    let kind = classify_app(layout.board, app, &Known::default())?;
    Ok(match kind {
        AppKind::Embermesh => "embermesh",
        AppKind::Maint => "maint",
        AppKind::Wipe => "wipe",
        AppKind::Foreign => "foreign",
        AppKind::Blank => "blank",
    }
    .to_owned())
}

// ---- maint codec ----

/// A request frame of the maint protocol.
#[wasm_bindgen(js_name = maintEncode)]
pub fn maint_encode(
    #[wasm_bindgen(unchecked_param_type = "MaintCmd")] cmd: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "number")] seq: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] payload: &[u8],
) -> Out<Vec<u8>> {
    rules::maint_encode(number("cmd", cmd)?, number("seq", seq)?, payload)
}

/// The payload of a READ request.
#[wasm_bindgen(js_name = maintReadArgs)]
pub fn maint_read_args(
    #[wasm_bindgen(unchecked_param_type = "MaintRegion")] r: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "number")] offset: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "number")] len: &JsValue,
) -> Out<Vec<u8>> {
    rules::maint_read_args(
        number("r", r)?,
        number("offset", offset)?,
        number("len", len)?,
    )
}

/// The payload of a WRITE_SECTOR request.
#[wasm_bindgen(js_name = maintWriteArgs)]
pub fn maint_write_args(
    #[wasm_bindgen(unchecked_param_type = "MaintRegion")] r: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "number")] offset: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] sector: &[u8],
) -> Out<Vec<u8>> {
    rules::maint_write_args(number("r", r)?, number("offset", offset)?, sector)
}

/// The payload of a SHA256 request.
#[wasm_bindgen(js_name = maintShaArgs)]
pub fn maint_sha_args(
    #[wasm_bindgen(unchecked_param_type = "MaintRegion")] r: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "number")] offset: &JsValue,
    #[wasm_bindgen(unchecked_param_type = "number")] len: &JsValue,
) -> Out<Vec<u8>> {
    rules::maint_sha_args(
        number("r", r)?,
        number("offset", offset)?,
        number("len", len)?,
    )
}

/// Collects the bytes of the device's replies and yields the frames in them.
#[wasm_bindgen]
pub struct MaintReceiver {
    inner: Box<Receiver>,
}

impl Default for MaintReceiver {
    fn default() -> Self {
        Self::new()
    }
}

#[wasm_bindgen]
impl MaintReceiver {
    /// An empty receiver.
    #[wasm_bindgen(constructor)]
    pub fn new() -> MaintReceiver {
        MaintReceiver {
            inner: Box::new(Receiver::new()),
        }
    }

    /// Adds bytes; returns how many were taken (all of them while a bad frame is being
    /// discarded). Call `next` until it returns `null`, then push the rest.
    pub fn push(&mut self, #[wasm_bindgen(unchecked_param_type = "Uint8Array")] b: &[u8]) -> u32 {
        // At most MAX_FRAME (4110), so it fits.
        self.inner.push(b) as u32
    }

    /// The line was idle for the recovery gap: ends the discarding a bad frame began.
    pub fn gap(&mut self) {
        self.inner.gap();
    }

    /// Forgets everything held and wipes the buffer.
    pub fn clear(&mut self) {
        self.inner.clear();
        self.inner.wipe();
    }

    /// The next reply: `null` when more bytes are needed. Throws `E_MAINT_*` for a bad frame
    /// (the receiver then drops input until `gap`).
    #[wasm_bindgen(
        js_name = next,
        unchecked_return_type = "{ status: number; seq: number; payload: Uint8Array } | null"
    )]
    pub fn next_reply(&mut self) -> Out<JsValue> {
        match self.inner.next_response() {
            None => Ok(JsValue::NULL),
            Some(Err(e)) => Err(rules::maint_decode_error(e)),
            Some(Ok(r)) => {
                let o = obj();
                set(&o, "status", u32::from(r.status.code()));
                set(&o, "seq", u32::from(r.seq));
                set(&o, "payload", bytes(r.payload));
                Ok(o.into())
            }
        }
    }
}

/// Checks the payload of a maint INFO reply against the board's layout. If `expectDevice` is
/// given (16 hex digits) the device id must equal it.
#[wasm_bindgen(js_name = maintCheckInfo, unchecked_return_type = "MaintChecked")]
pub fn maint_check_info(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] infoPayload: &[u8],
    #[wasm_bindgen(unchecked_param_type = "string | null")] expectDevice: Option<String>,
) -> Out<JsValue> {
    let layout = canonical_layout(board)?;
    if let Some(d) = &expectDevice
        && !(d.len() == 16 && d.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(WebError::input(
            "expectDevice must be 16 hex digits or null",
        ));
    }
    let info = Info::decode(infoPayload)
        .map_err(|e| WebError::new("E_MAINT_INFO", format!("INFO reply: {e}")))?;
    let c =
        em_backup::maint::check_info(&info, layout.board, layout.files, expectDevice.as_deref())?;
    let o = obj();
    set(&o, "deviceId", c.device_id);
    set(&o, "board", c.board);
    set(
        &o,
        "files",
        array(c.files.iter().map(|f| {
            let o = obj();
            set(&o, "file", f.file);
            set(&o, "region", u32::from(f.region.code()));
            set(&o, "len", f.len);
            o
        })),
    );
    set(&o, "writeDisabled", c.write_disabled);
    set(&o, "wdtMs", c.wdt_ms);
    Ok(o.into())
}

// ---- backup archive ----

/// The text of `board.txt` for a backup.
#[wasm_bindgen(js_name = boardText)]
pub fn board_text(
    board: &str,
    source: &str,
    #[wasm_bindgen(unchecked_param_type = "string | null")] device: Option<String>,
) -> Out<String> {
    let layout = canonical_layout(board)?;
    Ok(make_board_text(layout, source, device.as_deref()))
}

/// Packs a backup: `files` maps file names (`board.txt` and the board's files) to bytes. Adds
/// `.crc`, and checks names, sizes and `board.txt`. The copies of the files and the tar held in
/// this module's memory are zeroed before they are freed; a buffer that cannot be allocated
/// throws `E_NO_MEMORY`.
#[wasm_bindgen(js_name = packArchive)]
pub fn pack_archive_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Record<string, Uint8Array>")] files: &JsValue,
) -> Out<Uint8Array> {
    let layout = canonical_layout(board)?;
    if !files.is_object() {
        return Err(WebError::input("files must be an object"));
    }
    let keys = Object::keys(&Object::from(files.clone()));
    // A backup has a handful of files; the tar caps entries at 32 anyway.
    if keys.length() > em_backup::tar::MAX_ENTRIES as u32 {
        return Err(WebError::input("too many files"));
    }
    let mut owned: Vec<(String, Zeroizing<Vec<u8>>)> = Vec::new();
    owned
        .try_reserve_exact(keys.length() as usize)
        .map_err(|_| WebError::no_memory())?;
    for k in keys.iter() {
        let name = k
            .as_string()
            .ok_or_else(|| WebError::input("a file name is not a string"))?;
        let v = Reflect::get(files, &k).map_err(|_| WebError::input("cannot read a file"))?;
        owned.push((name.clone(), to_bytes(&v, &format!("file {name}"))?));
    }
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let tar = Zeroizing::new(pack_archive(layout, &refs)?);
    Ok(take_bytes(tar))
}

/// The error of a failed [`decrypt_backup`], with a stable code and a message for the user.
fn age_error(e: AgeError) -> WebError {
    match e {
        AgeError::Format => WebError::new(
            "E_AGE_FORMAT",
            "this is not an EmberMesh backup file (an age file encrypted to a passphrase)",
        ),
        AgeError::WorkFactor => WebError::new(
            "E_AGE_WORK_FACTOR",
            "this file asks for more memory than this page opens (scrypt work factor too high)",
        ),
        AgeError::BadPassphrase => WebError::new(
            "E_AGE_BAD_PASSPHRASE",
            "wrong passphrase: it does not open this file",
        ),
        AgeError::Corrupt => {
            WebError::new("E_AGE_CORRUPT", "the backup file is damaged or incomplete")
        }
        AgeError::Memory => WebError::no_memory(),
        // The writer's error; the reader never returns it. Not a panic, whatever happens.
        AgeError::Sink => WebError::new("E_AGE_INTERNAL", "could not read the backup file"),
    }
}

/// Opens a T-Deck backup file (age v1, one scrypt passphrase stanza, work factor up to 2^18)
/// and returns its payload (JSON Lines). The passphrase is taken by value and zeroed, and so
/// is the plaintext once copied out; the returned array is the caller's to drop.
/// Throws `E_AGE_FORMAT`, `E_AGE_WORK_FACTOR`, `E_AGE_BAD_PASSPHRASE`, `E_AGE_CORRUPT` or
/// `E_NO_MEMORY`.
#[wasm_bindgen(js_name = decryptBackup, unchecked_return_type = "Uint8Array")]
pub fn decrypt_backup(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] file: &[u8],
    passphrase: String,
) -> Out<Uint8Array> {
    let passphrase = Zeroizing::new(passphrase);
    let plain =
        em_age::decrypt(file, passphrase.as_bytes(), DEFAULT_MAX_LOG_N).map_err(age_error)?;
    Ok(take_bytes(plain))
}

/// Reads and checks a backup archive (a ustar tar) for the board. The tar is taken by value
/// and zeroed before it is freed, so the files (private keys) do not stay in this module's
/// memory.
#[wasm_bindgen(js_name = unpackArchive, unchecked_return_type = "{ meta: BackupMeta; files: Record<string, Uint8Array> }")]
pub fn unpack_archive_js(
    board: &str,
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] tar: Vec<u8>,
) -> Out<JsValue> {
    let tar = Zeroizing::new(tar);
    let layout = canonical_layout(board)?;
    let u = unpack_archive(layout, &tar)?;
    let meta = obj();
    set(&meta, "board", u.meta.board.as_str());
    set(&meta, "chip", u.meta.chip.as_str());
    set(&meta, "source", u.meta.source.as_str());
    set(
        &meta,
        "device",
        u.meta
            .device
            .as_deref()
            .map_or(JsValue::NULL, JsValue::from_str),
    );
    // `files` of BackupMeta names the backup files; board.txt and a stock image are not.
    const NAMES: [&str; 5] = ["lfs.bin", "bond.bin", "app.bin", "ext.bin", "full.bin"];
    set(
        &meta,
        "files",
        array(
            u.meta
                .files
                .iter()
                .filter(|f| NAMES.contains(&f.as_str()))
                .map(String::as_str),
        ),
    );
    let files = obj();
    for (name, data) in &u.files {
        set(&files, name, bytes(data));
    }
    let o = obj();
    set(&o, "meta", meta);
    set(&o, "files", files);
    Ok(o.into())
}

// ---- envelope ----

/// The 48 bytes of an envelope header (also the AAD of the encryption) for `p`.
#[wasm_bindgen(js_name = envelopeHeader)]
pub fn envelope_header_js(
    #[wasm_bindgen(unchecked_param_type = "EnvelopeParams")] p: &JsValue,
) -> Out<Vec<u8>> {
    if get_number(p, "kdf")? != 1.0 {
        return Err(WebError::input("kdf must be 1"));
    }
    let max = u64::from(u32::MAX);
    let salt: [u8; 16] = get_bytes(p, "salt")?
        .as_slice()
        .try_into()
        .map_err(|_| WebError::input("salt must be 16 bytes"))?;
    let iv: [u8; 12] = get_bytes(p, "iv")?
        .as_slice()
        .try_into()
        .map_err(|_| WebError::input("iv must be 12 bytes"))?;
    let params = EnvelopeParams {
        m_kib: uint("mKib", get_number(p, "mKib")?, max)? as u32,
        t: uint("t", get_number(p, "t")?, max)? as u32,
        p: uint("p", get_number(p, "p")?, max)? as u32,
        salt,
        iv,
    };
    Ok(envelope_header(&params)?.to_vec())
}

/// The parameters in the header of an envelope file; the ciphertext starts at
/// `ciphertextOffset` (48).
#[wasm_bindgen(js_name = envelopeParse, unchecked_return_type = "EnvelopeParams & { ciphertextOffset: 48 }")]
pub fn envelope_parse_js(
    #[wasm_bindgen(unchecked_param_type = "Uint8Array")] file: &[u8],
) -> Out<JsValue> {
    let p = envelope_parse(file)?;
    let o = obj();
    set(&o, "kdf", 1u32);
    set(&o, "mKib", p.m_kib);
    set(&o, "t", p.t);
    set(&o, "p", p.p);
    set(&o, "salt", bytes(&p.salt));
    set(&o, "iv", bytes(&p.iv));
    set(&o, "ciphertextOffset", HEADER_LEN as u32);
    Ok(o.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_board_gate_words_are_the_declared_ones() {
        assert_eq!(board_gate_word(Ok(BoardGate::Pass)), "pass");
        assert_eq!(board_gate_word(Ok(BoardGate::NeedsBackup)), "needs-backup");
        assert_eq!(
            board_gate_word(Err(Code::EspOtherBoard)),
            "E_ESP_OTHER_BOARD"
        );
    }

    #[test]
    fn a_missing_word5_is_unread_never_absent() {
        // Word 4 all zero would decode as "no PSRAM" with any word 5; without word 5 it is unread.
        assert_eq!(psram_reading(0.0, None), Ok(None));
        assert_eq!(
            psram_reading(0.0, Some(0.0)),
            Ok(Some(EmbeddedPsram::Absent))
        );
        assert_eq!(
            psram_reading(f64::from(0x108u32), Some(0.0)),
            Ok(Some(EmbeddedPsram::Octal8M))
        );
        assert_eq!(
            psram_reading(f64::from(u32::MAX), Some(f64::from(u32::MAX))),
            Ok(Some(EmbeddedPsram::Unknown(7)))
        );
        // Word 4 is checked even when word 5 is missing.
        for bad in [-1.0, 0.5, f64::NAN, f64::INFINITY, 4_294_967_296.0] {
            assert_eq!(psram_reading(bad, None).unwrap_err().code, "E_INPUT");
            assert_eq!(psram_reading(0.0, Some(bad)).unwrap_err().code, "E_INPUT");
        }
    }

    #[test]
    fn decrypt_backup_opens_a_reference_file_and_maps_errors() {
        let file = include_bytes!("../../em-age/tests/fixtures/age-go-logn10.age");
        let pass = "em-age-fixture-passphrase";
        let plain = em_age::decrypt(file, pass.as_bytes(), DEFAULT_MAX_LOG_N).unwrap();
        assert!(plain.starts_with(b"em-age interop fixture\n"));

        let wrong = em_age::decrypt(file, b"nope", DEFAULT_MAX_LOG_N).unwrap_err();
        assert_eq!(age_error(wrong).code, "E_AGE_BAD_PASSPHRASE");
        let junk = em_age::decrypt(b"not age", b"x", DEFAULT_MAX_LOG_N).unwrap_err();
        assert_eq!(age_error(junk).code, "E_AGE_FORMAT");
        let mut cut = file.to_vec();
        cut.truncate(cut.len() - 5);
        let e = em_age::decrypt(&cut, pass.as_bytes(), DEFAULT_MAX_LOG_N).unwrap_err();
        assert_eq!(age_error(e).code, "E_AGE_CORRUPT");
        let big = include_bytes!("../../em-age/tests/fixtures/age-go-logn18.age");
        let e = em_age::decrypt(big, pass.as_bytes(), 10).unwrap_err();
        assert_eq!(age_error(e).code, "E_AGE_WORK_FACTOR");
        assert_eq!(age_error(AgeError::Memory).code, "E_NO_MEMORY");
        assert_eq!(age_error(AgeError::Sink).code, "E_AGE_INTERNAL");
    }

    #[test]
    fn every_board_has_a_release_status() {
        for b in em_flashrules::BOARDS {
            let s = board_status(b.name)
                .unwrap_or_else(|| panic!("{} has no entry in BOARD_STATUS", b.name));
            assert!(
                matches!(s, "released" | "untested" | "unreleased"),
                "{}",
                b.name
            );
        }
        assert_eq!(BOARD_STATUS.len(), em_flashrules::BOARDS.len());
        assert_eq!(board_status("nope"), None);
    }

    #[test]
    fn usb_facts_follow_the_chip_and_the_heltec_boards() {
        for b in em_flashrules::BOARDS {
            let u = board_usb(b.name);
            // Only the ESP32-S3 boards have a USB link to describe, and each has its ids.
            assert_eq!(
                u.kind.is_some(),
                b.chip == em_flashrules::Chip::Esp32s3,
                "{}",
                b.name
            );
            assert_eq!(u.ids.is_empty(), u.kind.is_none(), "{}", b.name);
            // A marked board declares its PSRAM too, so the flasher can check the chip.
            if b.marker_prefix.is_some() && b.name.starts_with("heltec") {
                assert!(u.embedded_psram.is_some(), "{}", b.name);
            }
            // The PSRAM declared here is the one the flash rules check the chip's eFuse against.
            use em_flashrules::EmbeddedPsram as P;
            let rules = em_flashrules::expected_psram(b).map(|p| match p {
                P::Absent => 0,
                P::Quad2M => 2 << 20,
                P::Octal8M => 8 << 20,
                other => panic!("{}: {other:?}", b.name),
            });
            assert_eq!(u.embedded_psram, rules, "{}", b.name);
        }
        let v3 = board_usb("heltec-v3");
        assert_eq!(
            (v3.kind, v3.ids, v3.embedded_psram),
            (Some("uart-bridge"), &[(0x10C4, 0xEA60)][..], Some(0))
        );
        let v4 = board_usb("heltec-v4");
        assert_eq!(
            (v4.kind, v4.ids, v4.embedded_psram),
            (
                Some("usb-serial-jtag"),
                &[(0x303A, 0x1001)][..],
                Some(2 << 20)
            )
        );
        assert_eq!(board_usb("heltec-v4r8").embedded_psram, Some(8 << 20));
        let tbeam = board_usb("lilygo-tbeam-1w");
        assert_eq!(
            (tbeam.kind, tbeam.ids, tbeam.embedded_psram),
            (
                Some("usb-serial-jtag"),
                &[(0x303A, 0x1001)][..],
                Some(8 << 20)
            )
        );
        for (name, psram) in [("station-g2", 8 << 20), ("lilygo-tbeam-supreme", 0)] {
            let u = board_usb(name);
            assert_eq!(
                (u.kind, u.ids, u.embedded_psram),
                (
                    Some("usb-serial-jtag"),
                    &[(0x303A, 0x1001)][..],
                    Some(psram)
                )
            );
        }
        assert_eq!(board_usb("rak3112").kind, Some("usb-serial-jtag"));
        assert_eq!(board_usb("xiao-nrf52840").kind, None);
        assert_eq!(board_usb("nope"), board_usb("heltec-t1"));
    }

    #[test]
    fn every_board_has_a_backup_layout_with_the_same_chip() {
        for b in em_flashrules::BOARDS {
            let l = em_backup::layout::layout(b.name)
                .unwrap_or_else(|| panic!("{} has no backup layout", b.name));
            assert_eq!(l.chip, b.chip.as_str(), "{}", b.name);
        }
        assert_eq!(
            em_flashrules::BOARDS.len(),
            em_backup::layout::LAYOUTS.len()
        );
    }

    #[test]
    fn data_windows_equal_the_backup_files() {
        for b in em_flashrules::BOARDS {
            let l = em_backup::layout::layout(b.name).unwrap();
            let bond = l.file("bond.bin").unwrap();
            let lfs = l.file("lfs.bin").unwrap();
            assert_eq!(
                (b.data[0].addr, Some(b.data[0].len)),
                (bond.addr, bond.size)
            );
            assert_eq!((b.data[1].addr, Some(b.data[1].len)), (lfs.addr, lfs.size));
            assert_eq!(b.ext.is_some(), l.file("ext.bin").is_some(), "{}", b.name);
        }
    }

    #[test]
    fn otafix_app_base_equals_the_boards_app_base() {
        // `otafix_check` reads the base from the backup layout; it must be em-flashrules' one.
        let i = em_backup::drive::BootInfo {
            version: "UF2 Bootloader 0.6.1".into(),
            model: "m".into(),
            board_id: "stock".into(),
            softdevice: None,
        };
        for b in em_flashrules::BOARDS
            .iter()
            .filter(|b| b.chip == em_flashrules::Chip::Nrf52840)
        {
            let sd = if b.app.addr == 0x26000 {
                "S140 6.1.1"
            } else {
                "S140 7.3.0"
            };
            let p = Pinned {
                name: "OTAFIX".into(),
                version: "0.9.2-OTAFIX2.3".into(),
                board_id: "new".into(),
                replaces_board_ids: vec!["stock".into()],
                softdevice: sd.into(),
            };
            assert_eq!(otafix_check(b.name, &i, &p).unwrap().app_base, b.app.addr);
        }
    }

    #[test]
    fn ota_header_offset_is_160() {
        assert_eq!(ota_image_header_len(), 160);
    }
}
