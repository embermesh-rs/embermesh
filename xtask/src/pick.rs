//! Finding the connected boards and letting the user choose one.
//!
//! `cargo xtask flash | backup | restore | recover` need `--serial`. In an interactive terminal,
//! when it is missing, this module lists the boards that are plugged in and asks which one. A
//! board is addressed by its USB serial number (nRF52840), its probe selector `VID:PID:SERIAL`
//! (nRF54L15) or its MAC (ESP32-S3), the same values `--serial` takes, and never by a
//! `/dev/ttyACMn` name. Without a terminal (CI, a pipe) nothing here runs and the commands keep
//! their old behaviour.
//!
//! The boards are found by reading the USB device list in sysfs and the names under
//! `/dev/serial/by-id`. No port is opened and no tool is run. What a board *is* can only be told
//! as far as USB says it: the vendor and product ids and the product strings. EmberMesh firmware
//! on every nRF52840 board shows the same ids, and every ESP32-S3 board shows the chip's own
//! USB-Serial-JTAG ids, so those are known by chip only; the board still comes from the command
//! line (or the menu), and the list says so.

use std::fs;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::Path;

use crate::backup::esp32s3::{mac_arg, mac_colon};
use crate::backup::probe::DEFAULT_PROBE;
use crate::flash::{SERIAL_DIR, drive_serial, names, valid_probe, valid_serial};
use crate::table::{Board, Chip};
use crate::{Error, Result};

/// Where the kernel lists the USB devices.
const SYSFS_USB: &str = "/sys/bus/usb/devices";

/// A USB device as sysfs describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDev {
    /// Vendor id.
    pub vid: u16,
    /// Product id.
    pub pid: u16,
    /// Manufacturer string; empty when the device has none.
    pub manufacturer: String,
    /// Product string; empty when the device has none.
    pub product: String,
    /// Serial number string; empty when the device has none.
    pub serial: String,
}

/// What state a detected board is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// EmberMesh firmware is running.
    App,
    /// The Adafruit UF2 bootloader (a drive appears).
    Bootloader,
    /// A debug probe (SWD), which says nothing about the firmware on the target.
    Probe,
    /// The chip's own USB-Serial-JTAG port, with any firmware or none.
    Jtag,
}

impl Mode {
    const fn text(self) -> &'static str {
        match self {
            Mode::App => "EmberMesh firmware running",
            Mode::Bootloader => "UF2 bootloader",
            Mode::Probe => "debug probe",
            Mode::Jtag => "USB-Serial-JTAG",
        }
    }
}

/// One way to recognise a board from its USB strings.
struct Rule {
    vid: u16,
    /// `None`: any product id.
    pid: Option<u16>,
    /// Must occur in the manufacturer string, ignoring case; empty matches any.
    manufacturer: &'static str,
    /// Must occur in the product string, ignoring case; empty matches any.
    product: &'static str,
    chip: Chip,
    /// The boards this identity can be. One entry means the board type is known.
    boards: &'static [Board],
    mode: Mode,
}

/// The nRF52840 boards: they all show the same USB identity.
const NRF52_BOARDS: &[Board] = &[
    Board::Xiao,
    Board::HeltecT1,
    Board::Rak3401,
    Board::Techo,
    Board::Rak4631,
    Board::HeltecT096,
    Board::SeeedT1000e,
    Board::SeeedSensecapSolar,
    Board::HeltecT114,
    Board::SeeedWioTrackerL1,
    Board::RakWismeshTag,
];

/// The ESP32-S3 boards: they all show the chip's USB-Serial-JTAG identity.
/// The Heltec V3 is not among them: its USB port is a CP2102 UART bridge with another identity.
const ESP_BOARDS: &[Board] = &[
    Board::XiaoEsp32s3,
    Board::Rak3112,
    Board::LilygoTdeck,
    Board::HeltecV4,
    Board::HeltecV4R8,
    Board::LilygoTbeam1w,
];

/// The XIAO nRF54L15 boards behind the XIAO's on-board CMSIS-DAP probe.
const NRF54_BOARDS: &[Board] = &[Board::Xiao54, Board::Xiao54Lr2021];

/// Everything xtask can recognise, in order. A firmware that is not EmberMesh (ZephCore uses the
/// same vendor id with another manufacturer string) matches nothing and is shown as unknown.
const RULES: &[Rule] = &[
    Rule {
        vid: 0x2FE3,
        pid: None,
        manufacturer: "EmberMesh",
        product: "",
        chip: Chip::Nrf52840,
        boards: NRF52_BOARDS,
        mode: Mode::App,
    },
    Rule {
        vid: 0x239A,
        pid: None,
        manufacturer: "Adafruit",
        // The product string of the Adafruit bootloader, as in its `/dev/disk/by-id` drive name.
        product: "nRF UF2",
        chip: Chip::Nrf52840,
        boards: NRF52_BOARDS,
        mode: Mode::Bootloader,
    },
    Rule {
        vid: 0x2886,
        pid: Some(0x0066),
        manufacturer: "",
        product: "nrf54",
        chip: Chip::Nrf54l15,
        boards: NRF54_BOARDS,
        mode: Mode::Probe,
    },
    Rule {
        vid: 0x303A,
        pid: Some(0x1001),
        manufacturer: "",
        product: "",
        chip: Chip::Esp32s3,
        boards: ESP_BOARDS,
        mode: Mode::Jtag,
    },
];

fn contains_ci(hay: &str, needle: &str) -> bool {
    needle.is_empty()
        || hay
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
}

fn rule_for(d: &UsbDev) -> Option<&'static Rule> {
    RULES.iter().find(|r| {
        r.vid == d.vid
            && r.pid.is_none_or(|p| p == d.pid)
            && contains_ci(&d.manufacturer, r.manufacturer)
            && contains_ci(&d.product, r.product)
    })
}

/// A string from a USB device is untrusted: show printable ASCII only, and not too much of it.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .take(48)
        .collect()
}

/// A connected board that xtask recognises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The value `--serial` takes for it: the USB serial (nRF52840), `VID:PID:SERIAL` (nRF54L15)
    /// or the MAC (ESP32-S3).
    pub value: String,
    /// The USB serial number or MAC alone, for display.
    pub serial: String,
    /// The chip.
    pub chip: Chip,
    /// The boards it can be; one entry means the type is known.
    pub boards: &'static [Board],
    /// What state it is in.
    pub mode: Mode,
    /// The product string, cleaned.
    pub product: String,
    /// The `/dev/serial/by-id` name of its port, if it has one.
    pub port: Option<String>,
}

/// A connected device that is not offered, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Other(pub String);

/// Everything found on the USB bus.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    /// The boards xtask recognises, ordered by chip and serial.
    pub boards: Vec<Candidate>,
    /// Serial ports of anything else, and devices that cannot be told apart.
    pub other: Vec<Other>,
}

/// The chip as the user knows it.
pub const fn chip_name(c: Chip) -> &'static str {
    match c {
        Chip::Nrf52840 => "nRF52840",
        Chip::Nrf54l15 => "nRF54L15",
        Chip::Esp32s3 => "ESP32-S3",
    }
}

/// The part of a by-id name before its interface suffix (`-if00`).
fn port_stem(name: &str) -> &str {
    match name.rsplit_once("-if") {
        Some((stem, n)) if n.len() == 2 && n.bytes().all(|b| b.is_ascii_digit()) => stem,
        _ => name,
    }
}

/// Whether the by-id `name` belongs to the device with this USB `serial`.
fn names_serial(name: &str, serial: &str) -> bool {
    let stem = port_stem(name).to_ascii_uppercase();
    stem.strip_suffix(&serial.to_ascii_uppercase())
        .is_some_and(|head| head.ends_with('_'))
}

/// The by-id port of the device with `serial`: its `-if00` name, else the lowest name.
pub fn port_of(by_id: &[String], serial: &str) -> Option<String> {
    let mut same: Vec<&String> = by_id.iter().filter(|n| names_serial(n, serial)).collect();
    same.sort();
    same.iter()
        .find(|n| n.ends_with("-if00"))
        .or(same.first())
        .map(|n| (*n).clone())
}

/// The `--serial` value for a recognised device, or `None` when its serial is no use as one.
fn serial_value(d: &UsbDev, chip: Chip) -> Option<(String, String)> {
    match chip {
        Chip::Nrf52840 => valid_serial(&d.serial).then(|| (d.serial.clone(), d.serial.clone())),
        Chip::Nrf54l15 => {
            let v = format!("{:04x}:{:04x}:{}", d.vid, d.pid, d.serial);
            valid_probe(&v).then(|| (v, d.serial.clone()))
        }
        Chip::Esp32s3 => mac_arg(&d.serial).ok().map(|m| {
            let mac = mac_colon(&m);
            (mac.clone(), mac)
        }),
    }
}

/// Sorts the USB devices and the by-id names into boards and the rest. Pure: the caller reads
/// sysfs and the directory.
#[cfg(test)]
pub fn scan(devs: &[UsbDev], by_id: &[String]) -> Scan {
    scan_with(devs, by_id, None)
}

/// Whether `s` is only printable ASCII (a by-id name that is safe to print).
fn plain(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_graphic())
}

/// [`scan`], and with `drives` (the names under `/dev/disk/by-id`) a UF2 bootloader counts only
/// when its drive is there: the drive name carries the same serial.
pub fn scan_with(devs: &[UsbDev], by_id: &[String], drives: Option<&[String]>) -> Scan {
    let mut found: Vec<Candidate> = Vec::new();
    let mut other: Vec<Other> = Vec::new();
    let mut serials: Vec<String> = Vec::new();
    // Serials of devices no rule recognises: a board that shares one with them is ambiguous.
    let mut foreign: Vec<&str> = Vec::new();
    for d in devs {
        let Some(rule) = rule_for(d) else {
            if !d.serial.is_empty() {
                foreign.push(&d.serial);
            }
            continue;
        };
        serials.push(d.serial.clone());
        if rule.mode == Mode::Bootloader
            && let Some(drives) = drives
            && !drives
                .iter()
                .any(|n| drive_serial(n).is_some_and(|s| s.eq_ignore_ascii_case(&d.serial)))
        {
            other.push(Other(format!(
                "{}: a UF2 bootloader without its drive",
                clean(&d.serial)
            )));
            continue;
        }
        match serial_value(d, rule.chip) {
            Some((value, serial)) => found.push(Candidate {
                // A name with anything but printable ASCII is not shown.
                port: port_of(by_id, &d.serial).filter(|p| plain(p)),
                value,
                serial,
                chip: rule.chip,
                boards: rule.boards,
                mode: rule.mode,
                product: clean(&d.product),
            }),
            None => other.push(Other(format!(
                "{:04x}:{:04x} {}: its serial number is not usable as --serial",
                d.vid,
                d.pid,
                clean(&d.product)
            ))),
        }
    }
    // Two devices that give the same serial (in any letter case), or a board that shares its
    // serial with a device xtask does not recognise, cannot be told apart: offer neither.
    let dup: Vec<String> = found
        .iter()
        .filter(|c| {
            found
                .iter()
                .filter(|o| o.serial.eq_ignore_ascii_case(&c.serial))
                .count()
                > 1
                || foreign.iter().any(|f| f.eq_ignore_ascii_case(&c.serial))
        })
        .map(|c| c.serial.clone())
        .collect();
    for v in &dup {
        let line = format!("{v}: two devices report this serial");
        if !other.contains(&Other(line.clone())) {
            other.push(Other(line));
        }
    }
    found.retain(|c| !dup.iter().any(|d| d.eq_ignore_ascii_case(&c.serial)));
    found.sort_by(|a, b| (a.chip as u8, &a.value).cmp(&(b.chip as u8, &b.value)));
    // Serial ports of devices no rule recognises (stock firmware, ZephCore, adapters).
    let mut stems: Vec<&str> = by_id
        .iter()
        .filter(|n| !serials.iter().any(|s| names_serial(n, s)))
        .map(|n| port_stem(n))
        .collect();
    stems.sort_unstable();
    stems.dedup();
    other.extend(
        stems
            .into_iter()
            .map(|s| Other(format!("unknown: {}", clean(s)))),
    );
    Scan {
        boards: found,
        other,
    }
}

/// Reads the USB devices under `dir` (sysfs layout). An entry that cannot be read is skipped.
pub fn read_usb(dir: &Path) -> Vec<UsbDev> {
    let text = |p: &Path| {
        fs::read_to_string(p)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    let hex = |p: &Path| u16::from_str_radix(&text(p), 16).ok();
    let mut devs: Vec<(String, UsbDev)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let e = e.ok()?;
            let name = e.file_name().into_string().ok()?;
            // Interfaces (`1-2:1.0`) have no ids of their own.
            if name.contains(':') {
                return None;
            }
            let p = e.path();
            Some((
                name,
                UsbDev {
                    vid: hex(&p.join("idVendor"))?,
                    pid: hex(&p.join("idProduct"))?,
                    manufacturer: text(&p.join("manufacturer")),
                    product: text(&p.join("product")),
                    serial: text(&p.join("serial")),
                },
            ))
        })
        .collect();
    devs.sort_by(|a, b| a.0.cmp(&b.0));
    devs.into_iter().map(|(_, d)| d).collect()
}

/// What the board is, as far as USB says.
pub fn type_text(c: &Candidate) -> String {
    match c.boards {
        [one] => format!("{} ({})", one, chip_name(c.chip)),
        _ => format!(
            "{}, board type unknown (USB cannot tell it)",
            chip_name(c.chip)
        ),
    }
}

/// The boards `c` can be, minus those that refuse its probe (the LR2021 carrier never takes the
/// xiao54 default probe).
pub fn boards_for(c: &Candidate) -> Vec<Board> {
    c.boards
        .iter()
        .copied()
        .filter(|b| !refuses_default_probe(*b, &c.value))
        .collect()
}

fn refuses_default_probe(b: Board, value: &str) -> bool {
    b.requires_probe_serial() && value.eq_ignore_ascii_case(DEFAULT_PROBE)
}

/// What a command on `board` is offered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Offer {
    /// The boards that can be `board`, in the order they are numbered.
    pub offered: Vec<Candidate>,
    /// Everything else that was found, one line each, with the reason.
    pub not_offered: Vec<String>,
}

/// The boards of `scan` that can be `board`, and a line for each device left out.
pub fn offer_for(scan: &Scan, board: Board) -> Offer {
    let mut o = Offer::default();
    for c in &scan.boards {
        if c.chip != board.chip() || !c.boards.contains(&board) {
            o.not_offered.push(format!(
                "{}  {} ({}): not a {} board",
                c.serial,
                clean(&c.product),
                chip_name(c.chip),
                board
            ));
        } else if refuses_default_probe(board, &c.value) {
            o.not_offered.push(format!(
                "{}  {}: the default probe of xiao-nrf54l15, never used for {}",
                c.serial, c.product, board
            ));
        } else {
            o.offered.push(c.clone());
        }
    }
    o.not_offered.extend(scan.other.iter().map(|x| x.0.clone()));
    o
}

/// What to do with `--serial` after the user has chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not interactive: leave the command as it is.
    Skip,
    /// The user chose the default probe (xiao54 only); leave `--serial` unset.
    UseDefault,
    /// The `--serial` value of the chosen board.
    Serial(String),
}

impl Outcome {
    /// Applies the choice to a `--serial` value.
    pub fn apply(self, serial: &mut Option<String>) {
        if let Outcome::Serial(s) = self {
            *serial = Some(s);
        }
    }
}

/// One numbered entry of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A connected board.
    Board(Candidate),
    /// The default probe of the xiao54 (`NRF54_PROBE` or the built-in one).
    DefaultProbe(String),
}

/// What the user typed at a numbered prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// The zero-based index of the entry.
    Pick(usize),
    /// `q`: leave without doing anything.
    Quit,
}

/// Reads a choice among `n` numbered entries (`1..=n`), or `q`.
///
/// # Errors
///
/// What to tell the user when the text is not a number in range.
pub fn parse_choice(line: &str, n: usize) -> std::result::Result<Choice, String> {
    let t = line.trim();
    if t.eq_ignore_ascii_case("q") || t.eq_ignore_ascii_case("quit") {
        return Ok(Choice::Quit);
    }
    match t.parse::<usize>() {
        Ok(i) if (1..=n).contains(&i) => Ok(Choice::Pick(i - 1)),
        _ if n == 1 => Err("type 1, or q to quit".to_owned()),
        _ => Err(format!("type a number from 1 to {n}, or q to quit")),
    }
}

/// Whether the user said yes. Only `y` and `yes` count; an empty line is no.
pub fn parse_yes(line: &str) -> bool {
    let t = line.trim();
    t.eq_ignore_ascii_case("y") || t.eq_ignore_ascii_case("yes")
}

/// The terminal, or a stand-in in tests.
pub struct Io<'a> {
    /// Where answers come from.
    pub input: &'a mut dyn BufRead,
    /// Where prompts go.
    pub out: &'a mut dyn Write,
}

/// How often a bad answer is asked again.
const TRIES: usize = 3;

/// The most bytes of one answer.
const MAX_LINE: u64 = 4096;

fn cancelled() -> Error {
    Error::from("cancelled; nothing was written")
}

impl Io<'_> {
    fn line(&mut self) -> Result<String> {
        let mut s = String::new();
        // 4 KiB is far more than any answer; a longer line is refused, not read in pieces.
        let n = (&mut *self.input).take(MAX_LINE).read_line(&mut s)?;
        if n as u64 == MAX_LINE && !s.ends_with('\n') {
            return Err(Error::from("the answer is too long; nothing was written"));
        }
        if n == 0 {
            return Err(Error::from(
                "input closed before an answer; nothing was written",
            ));
        }
        Ok(s)
    }

    /// Prints `text`.
    pub fn say(&mut self, text: &str) -> Result<()> {
        self.out.write_all(text.as_bytes())?;
        Ok(())
    }

    /// Asks for a number among `n` entries, again on a bad answer.
    ///
    /// # Errors
    ///
    /// `q`, closed input, or three bad answers.
    pub fn choose(&mut self, prompt: &str, n: usize) -> Result<usize> {
        for _ in 0..TRIES {
            self.say(prompt)?;
            self.out.flush()?;
            match parse_choice(&self.line()?, n) {
                Ok(Choice::Pick(i)) => return Ok(i),
                Ok(Choice::Quit) => return Err(cancelled()),
                Err(why) => self.say(&format!("  {why}\n"))?,
            }
        }
        Err(Error::from("no valid answer; nothing was written"))
    }

    /// Asks a yes/no question; the default is no.
    ///
    /// # Errors
    ///
    /// Closed input.
    pub fn confirm(&mut self, question: &str) -> Result<bool> {
        self.say(&format!("{question} [y/N] "))?;
        self.out.flush()?;
        Ok(parse_yes(&self.line()?))
    }
}

/// Set (to anything) to turn off the picker and the menu, as `CI` does.
pub const NO_PROMPT_ENV: &str = "EMBERMESH_NO_PROMPT";

/// Whether to prompt: a terminal on both stdin and stdout, and neither `CI` nor
/// `EMBERMESH_NO_PROMPT` set to a value.
pub fn interactive_from(
    stdin_tty: bool,
    stdout_tty: bool,
    ci: Option<&str>,
    no_prompt: Option<&str>,
) -> bool {
    stdin_tty && stdout_tty && ci.is_none_or(str::is_empty) && no_prompt.is_none_or(str::is_empty)
}

/// Whether this process may prompt.
pub fn interactive() -> bool {
    interactive_from(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::env::var("CI").ok().as_deref(),
        std::env::var(NO_PROMPT_ENV).ok().as_deref(),
    )
}

/// The numbered list, and the devices that were left out.
pub fn render_list(title: &str, items: &[Item], not_offered: &[String]) -> String {
    let mut s = format!("{title}\n");
    for (i, item) in items.iter().enumerate() {
        match item {
            Item::Board(c) => {
                s += &format!(
                    "  {}) {}  {}, {}\n       type: {}\n",
                    i + 1,
                    c.serial,
                    c.product,
                    c.mode.text(),
                    type_text(c)
                );
                if let Some(p) = &c.port {
                    s += &format!("       port: {SERIAL_DIR}/{p}\n");
                }
            }
            Item::DefaultProbe(sel) => {
                s += &format!(
                    "  {}) the default probe {sel} (what this command used before it asked)\n",
                    i + 1
                );
            }
        }
    }
    if !not_offered.is_empty() {
        s += "Not offered:\n";
        for n in not_offered {
            s += &format!("  - {n}\n");
        }
    }
    s
}

/// The summary shown before anything is written: the action, the board as you named it, and the
/// board that was found.
pub fn render_summary(what: &str, board: Board, item: &Item) -> String {
    let mut s = format!(
        "About to {what}:\n  board     {board} ({})\n",
        chip_name(board.chip())
    );
    match item {
        Item::Board(c) => {
            s += &format!("  serial    {}\n", c.serial);
            if c.chip == Chip::Nrf54l15 {
                s += &format!("  probe     {}\n", c.value);
            }
            s += &format!(
                "  detected  {}, {}; {}\n",
                c.product,
                c.mode.text(),
                type_text(c)
            );
            if let Some(p) = &c.port {
                s += &format!("  port      {SERIAL_DIR}/{p}\n");
            }
            if c.boards.len() > 1 {
                s += &format!(
                    "  note      USB cannot tell the board type; `{board}` is what you named, so check it is right\n"
                );
            }
        }
        Item::DefaultProbe(sel) => {
            s += &format!("  probe     {sel} (the default probe)\n");
        }
    }
    s
}

/// What a `backup`, `restore` or `recover` is about to do, for the summary: the backup directory
/// and, for `recover`, how far it erases.
pub fn backup_what(verb: &str, board: Board, dir: &Path) -> String {
    let mut s = format!(
        "{verb} {board} (backup directory {})",
        clean(&dir.display().to_string())
    );
    if verb == "recover" {
        s += match board.chip() {
            Chip::Nrf52840 => {
                ": rewrites the board from the backup; it never erases the whole chip"
            }
            Chip::Nrf54l15 => ": ERASES THE WHOLE CHIP, then writes the backup back",
            Chip::Esp32s3 => ": ERASES THE WHOLE FLASH, then writes the backup back",
        };
    }
    s
}

/// The default probe as `nrf54` would pick it.
fn default_probe_text() -> String {
    std::env::var("NRF54_PROBE")
        .ok()
        .filter(|v| valid_probe(v))
        .unwrap_or_else(|| DEFAULT_PROBE.to_owned())
}

/// Scans the machine: sysfs, `/dev/serial/by-id` and `/dev/disk/by-id`.
pub fn scan_system() -> Scan {
    scan_with(
        &read_usb(Path::new(SYSFS_USB)),
        &names(SERIAL_DIR),
        Some(&names(crate::flash::DISK_DIR)),
    )
}

/// Asks which connected board `what` is about, when this process is interactive. Returns
/// [`Outcome::Skip`] without a terminal, so the caller's behaviour is unchanged.
///
/// # Errors
///
/// No board of this type is connected, the user quits or declines, or input ends.
pub fn resolve(board: Board, what: &str) -> Result<Outcome> {
    if !interactive() {
        return Ok(Outcome::Skip);
    }
    let sc = scan_system();
    let stdin = std::io::stdin();
    let (mut input, mut out) = (stdin.lock(), std::io::stdout().lock());
    resolve_with(
        &mut Io {
            input: &mut input,
            out: &mut out,
        },
        board,
        what,
        &sc,
        &default_probe_text(),
    )
}

/// [`resolve`] on a given scan and terminal.
///
/// # Errors
///
/// As [`resolve`].
pub fn resolve_with(
    io: &mut Io<'_>,
    board: Board,
    what: &str,
    sc: &Scan,
    default_probe: &str,
) -> Result<Outcome> {
    let offer = offer_for(sc, board);
    let has_default = board.chip() == Chip::Nrf54l15 && !board.requires_probe_serial();
    let mut items: Vec<Item> = offer.offered.into_iter().map(Item::Board).collect();
    if items.is_empty() {
        if has_default {
            io.say(&format!(
                "No probe found for {board}; using the default probe {default_probe}.\n"
            ))?;
            return confirm_item(
                io,
                what,
                board,
                &Item::DefaultProbe(default_probe.to_owned()),
            );
        }
        let mut msg = format!(
            "no {} board found for {board}: plug it in (an nRF52840 shows up running EmberMesh \
             firmware or in its UF2 bootloader), or pass --serial",
            chip_name(board.chip())
        );
        for n in &offer.not_offered {
            msg += &format!("\n  not offered: {n}");
        }
        return Err(Error::from(msg));
    }
    if has_default {
        items.push(Item::DefaultProbe(default_probe.to_owned()));
    }
    io.say(&render_list(
        &format!("Boards found for {board}:"),
        &items,
        &offer.not_offered,
    ))?;
    let item = if items.len() == 1 {
        io.say("Only one matching board is connected.\n")?;
        items.swap_remove(0)
    } else {
        let i = io.choose(
            &format!("Which board? [1-{}, q to quit] ", items.len()),
            items.len(),
        )?;
        items.swap_remove(i)
    };
    confirm_item(io, what, board, &item)
}

fn confirm_item(io: &mut Io<'_>, what: &str, board: Board, item: &Item) -> Result<Outcome> {
    io.say(&render_summary(what, board, item))?;
    if !io.confirm("Proceed?")? {
        return Err(cancelled());
    }
    Ok(match item {
        Item::Board(c) => Outcome::Serial(c.value.clone()),
        Item::DefaultProbe(_) => Outcome::UseDefault,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(vid: u16, pid: u16, m: &str, p: &str, s: &str) -> UsbDev {
        UsbDev {
            vid,
            pid,
            manufacturer: m.into(),
            product: p.into(),
            serial: s.into(),
        }
    }

    fn ember(s: &str) -> UsbDev {
        dev(0x2FE3, 6, "EmberMesh", "EmberMesh Companion", s)
    }

    fn esp(mac: &str) -> UsbDev {
        dev(
            0x303A,
            0x1001,
            "Espressif",
            "USB JTAG/serial debug unit",
            mac,
        )
    }

    fn probe(s: &str) -> UsbDev {
        dev(
            0x2886,
            0x66,
            "Seeed Studio",
            "Seeed Studio XIAO nrf54 CMSIS-DAP",
            s,
        )
    }

    fn by_id() -> Vec<String> {
        [
            "usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if00",
            "usb-Espressif_USB_JTAG_serial_debug_unit_AA:BB:CC:DD:EE:01-if00",
            "usb-Seeed_Studio_Seeed_Studio_XIAO_nrf54_CMSIS-DAP_1A2B3C4D-if02",
            "usb-Seeed_Studio_Seeed_Studio_XIAO_nrf54_CMSIS-DAP_1A2B3C4D-if00",
            "usb-ZephCore_Node_FEDCBA9876543210-if00",
            "usb-ZephCore_Node_FEDCBA9876543210-if02",
        ]
        .map(String::from)
        .to_vec()
    }

    fn all() -> Scan {
        scan(
            &[
                ember("0123456789ABCDEF"),
                esp("aa:bb:cc:dd:ee:01"),
                probe("1A2B3C4D"),
                dev(0x1d6b, 2, "Linux", "root hub", ""),
                dev(0x2FE3, 6, "ZephCore", "Node", "FEDCBA9876543210"),
            ],
            &by_id(),
        )
    }

    #[test]
    fn devices_are_sorted_into_boards_and_unknowns() {
        let s = all();
        let v: Vec<_> = s.boards.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(
            v,
            [
                "0123456789ABCDEF",
                "2886:0066:1A2B3C4D",
                "AA:BB:CC:DD:EE:01"
            ]
        );
        // The foreign firmware's port is listed, once, as unknown; hubs are ignored.
        assert_eq!(
            s.other,
            [Other("unknown: usb-ZephCore_Node_FEDCBA9876543210".into())]
        );
        assert_eq!(
            s.boards[0].port.as_deref(),
            Some("usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if00")
        );
        // The probe's port is its -if00 name, not the UART's.
        assert!(s.boards[1].port.as_deref().unwrap().ends_with("-if00"));
        assert_eq!(s.boards[2].mode, Mode::Jtag);
    }

    #[test]
    fn the_board_type_is_only_claimed_when_usb_says_it() {
        let s = all();
        assert!(type_text(&s.boards[0]).contains("board type unknown"));
        assert!(type_text(&s.boards[2]).contains("board type unknown"));
        let one = Candidate {
            boards: &[Board::Xiao],
            ..s.boards[0].clone()
        };
        assert_eq!(type_text(&one), "xiao-nrf52840 (nRF52840)");
    }

    #[test]
    fn a_bootloader_drive_is_an_nrf52_board() {
        let s = scan(
            &[dev(
                0x239A,
                0x0029,
                "Adafruit",
                "nRF UF2",
                "0123456789ABCDEF",
            )],
            &[],
        );
        assert_eq!(s.boards.len(), 1);
        assert_eq!(s.boards[0].mode, Mode::Bootloader);
        assert!(s.boards[0].port.is_none());
        // Another Adafruit device is not a board.
        let s = scan(&[dev(0x239A, 0x8029, "Adafruit", "Feather", "0123")], &[]);
        assert!(s.boards.is_empty());
    }

    #[test]
    fn unusable_and_duplicate_serials_are_not_offered() {
        let s = scan(
            &[
                dev(0x2FE3, 6, "EmberMesh", "EmberMesh Companion", "../etc"),
                dev(0x2FE3, 6, "EmberMesh", "EmberMesh Companion", ""),
                esp("not a mac"),
                probe("A B"),
            ],
            &[],
        );
        assert!(s.boards.is_empty());
        assert_eq!(s.other.len(), 4);
        let s = scan(&[ember("AAAA1111BBBB2222"), ember("AAAA1111BBBB2222")], &[]);
        assert!(s.boards.is_empty());
        assert!(s.other[0].0.contains("two devices"), "{:?}", s.other);
    }

    #[test]
    fn untrusted_strings_are_cleaned() {
        assert_eq!(clean("a\x1b[2Jb\u{202e}c"), "a?[2Jb?c");
        assert_eq!(clean(&"x".repeat(100)).len(), 48);
        let s = scan(
            &[dev(
                0x2FE3,
                6,
                "EmberMesh",
                "evil\x1b[31m",
                "0123456789ABCDEF",
            )],
            &[],
        );
        assert!(!s.boards[0].product.contains('\x1b'));
    }

    #[test]
    fn offers_follow_the_chip_of_the_board() {
        let s = all();
        let o = offer_for(&s, Board::Xiao);
        assert_eq!(o.offered.len(), 1);
        assert_eq!(o.offered[0].value, "0123456789ABCDEF");
        assert!(
            o.not_offered
                .iter()
                .any(|n| n.contains("not a xiao-nrf52840"))
        );
        assert!(o.not_offered.iter().any(|n| n.starts_with("unknown:")));
        let o = offer_for(&s, Board::Rak3112);
        assert_eq!(o.offered[0].value, "AA:BB:CC:DD:EE:01");
        assert_eq!(offer_for(&s, Board::Xiao54).offered.len(), 1);
        assert_eq!(offer_for(&s, Board::Xiao54Lr2021).offered.len(), 1);
    }

    #[test]
    fn the_lr2021_carrier_never_gets_the_default_probe() {
        let s = scan(&[probe("69C403A1")], &[]);
        assert_eq!(s.boards[0].value, "2886:0066:69C403A1");
        assert!(s.boards[0].value.eq_ignore_ascii_case(DEFAULT_PROBE));
        let o = offer_for(&s, Board::Xiao54Lr2021);
        assert!(o.offered.is_empty());
        assert!(
            o.not_offered[0].contains("never used"),
            "{:?}",
            o.not_offered
        );
        assert_eq!(offer_for(&s, Board::Xiao54).offered.len(), 1);
        assert_eq!(boards_for(&s.boards[0]), [Board::Xiao54]);
        let s = scan(&[probe("11112222")], &[]);
        assert_eq!(boards_for(&s.boards[0]).len(), 2);
    }

    #[test]
    fn choices_parse() {
        assert_eq!(parse_choice("2\n", 3), Ok(Choice::Pick(1)));
        assert_eq!(parse_choice(" 1 ", 1), Ok(Choice::Pick(0)));
        assert_eq!(parse_choice("Q", 3), Ok(Choice::Quit));
        assert_eq!(parse_choice("quit", 3), Ok(Choice::Quit));
        for bad in ["", "0", "4", "-1", "two", "1 2", "+"] {
            assert!(parse_choice(bad, 3).is_err(), "{bad}");
        }
        assert!(parse_choice("2", 1).unwrap_err().contains("type 1"));
        assert!(parse_yes("y\n") && parse_yes("YES") && !parse_yes("") && !parse_yes("yep"));
        assert!(!parse_yes("n"));
    }

    #[test]
    fn only_a_terminal_without_ci_prompts() {
        assert!(interactive_from(true, true, None, None));
        assert!(interactive_from(true, true, Some(""), Some("")));
        assert!(!interactive_from(false, true, None, None));
        assert!(!interactive_from(true, false, None, None));
        assert!(!interactive_from(true, true, Some("true"), None));
        assert!(!interactive_from(true, true, None, Some("1")));
    }

    fn run(board: Board, answers: &str, sc: &Scan) -> (Result<Outcome>, String) {
        let mut input = answers.as_bytes();
        let mut out = Vec::new();
        let r = resolve_with(
            &mut Io {
                input: &mut input,
                out: &mut out,
            },
            board,
            "flash companion (xiao_nrf52840_companion)",
            sc,
            DEFAULT_PROBE,
        );
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn one_board_is_shown_and_confirmed() {
        let (r, out) = run(Board::Xiao, "y\n", &all());
        assert_eq!(r.unwrap(), Outcome::Serial("0123456789ABCDEF".into()));
        assert!(out.contains("Only one matching board"), "{out}");
        assert!(out.contains("serial    0123456789ABCDEF"), "{out}");
        assert!(out.contains("board     xiao-nrf52840"), "{out}");
        assert!(out.contains("/dev/serial/by-id/usb-EmberMesh"), "{out}");
        assert!(!out.contains("ttyACM"), "{out}");
        // Declining, or an empty line, writes nothing.
        for a in ["n\n", "\n"] {
            let (r, _) = run(Board::Xiao, a, &all());
            assert!(r.unwrap_err().to_string().contains("nothing was written"));
        }
    }

    #[test]
    fn several_boards_are_chosen_by_number() {
        let sc = scan(&[ember("AAAA1111BBBB2222"), ember("CCCC3333DDDD4444")], &[]);
        let (r, out) = run(Board::Xiao, "2\ny\n", &sc);
        assert_eq!(r.unwrap(), Outcome::Serial("CCCC3333DDDD4444".into()));
        assert!(out.contains("1) AAAA1111BBBB2222") && out.contains("2) CCCC3333DDDD4444"));
        // A bad answer asks again; three bad ones give up; q and closed input cancel.
        let (r, out) = run(Board::Xiao, "9\n1\ny\n", &sc);
        assert_eq!(r.unwrap(), Outcome::Serial("AAAA1111BBBB2222".into()));
        assert!(out.contains("type a number from 1 to 2"));
        assert!(run(Board::Xiao, "x\ny\nz\n", &sc).0.is_err());
        assert!(
            run(Board::Xiao, "q\n", &sc)
                .0
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
        assert!(
            run(Board::Xiao, "", &sc)
                .0
                .unwrap_err()
                .to_string()
                .contains("closed")
        );
        assert!(run(Board::Xiao, "1\n", &sc).0.is_err());
    }

    #[test]
    fn no_board_is_an_error_that_says_what_was_seen() {
        let (r, _) = run(Board::Xiao, "", &Scan::default());
        let e = r.unwrap_err().to_string();
        assert!(
            e.contains("no nRF52840 board found") && e.contains("--serial"),
            "{e}"
        );
        let sc = scan(&[esp("AA:BB:CC:DD:EE:01")], &[]);
        let e = run(Board::Xiao, "", &sc).0.unwrap_err().to_string();
        assert!(
            e.contains("AA:BB:CC:DD:EE:01") && e.contains("not a xiao-nrf52840"),
            "{e}"
        );
        // The LR2021 carrier has no default to fall back on.
        let e = run(Board::Xiao54Lr2021, "", &Scan::default())
            .0
            .unwrap_err()
            .to_string();
        assert!(e.contains("no nRF54L15 board found"), "{e}");
    }

    #[test]
    fn xiao54_keeps_its_default_probe() {
        // No probe attached: today's behaviour (the default probe), after a confirmation.
        let (r, out) = run(Board::Xiao54, "y\n", &Scan::default());
        assert_eq!(r.unwrap(), Outcome::UseDefault);
        assert!(out.contains("using the default probe"), "{out}");
        // A probe attached: it and the default are both offered.
        let sc = scan(&[probe("11112222")], &[]);
        let (r, out) = run(Board::Xiao54, "1\ny\n", &sc);
        assert_eq!(r.unwrap(), Outcome::Serial("2886:0066:11112222".into()));
        assert!(out.contains("2) the default probe"), "{out}");
        assert_eq!(
            run(Board::Xiao54, "2\ny\n", &sc).0.unwrap(),
            Outcome::UseDefault
        );
    }

    #[test]
    fn outcome_applies_to_serial() {
        let mut s = None;
        Outcome::Skip.apply(&mut s);
        Outcome::UseDefault.apply(&mut s);
        assert_eq!(s, None);
        Outcome::Serial("X".into()).apply(&mut s);
        assert_eq!(s.as_deref(), Some("X"));
    }

    #[test]
    fn port_names_match_the_whole_serial() {
        let names = vec!["usb-X_Y_0123456789ABCDEF-if00".to_owned()];
        assert!(port_of(&names, "0123456789ABCDEF").is_some());
        assert!(port_of(&names, "123456789ABCDEF").is_none());
        assert!(port_of(&names, "89ABCDEF").is_none());
    }

    #[test]
    fn sysfs_is_read_per_device() {
        let d = std::env::temp_dir().join(format!("xtask-pick-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let dev = d.join("1-2");
        fs::create_dir_all(&dev).unwrap();
        fs::create_dir_all(d.join("1-2:1.0")).unwrap();
        fs::create_dir_all(d.join("usb1")).unwrap();
        for (f, v) in [
            ("idVendor", "2fe3\n"),
            ("idProduct", "0006\n"),
            ("manufacturer", "EmberMesh\n"),
            ("product", "EmberMesh Companion\n"),
            ("serial", "0123456789ABCDEF\n"),
        ] {
            fs::write(dev.join(f), v).unwrap();
        }
        // An interface directory with ids is skipped; a directory without ids is too.
        fs::write(d.join("1-2:1.0/idVendor"), "2fe3\n").unwrap();
        let got = read_usb(&d);
        assert_eq!(got, [ember("0123456789ABCDEF")]);
        assert!(read_usb(&d.join("missing")).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn serials_that_differ_only_in_case_are_ambiguous() {
        let s = scan(&[ember("abcd1234abcd1234"), ember("ABCD1234ABCD1234")], &[]);
        assert!(s.boards.is_empty(), "{:?}", s.boards);
        assert!(s.other[0].0.contains("two devices"));
        let s = scan(
            &[
                probe("abcd1234"),
                dev(0x2886, 0x66, "Seeed", "XIAO nrf54 CMSIS-DAP", "ABCD1234"),
            ],
            &[],
        );
        assert!(s.boards.is_empty());
        // A device no rule knows, with the same serial, makes the board ambiguous too.
        let s = scan(
            &[
                ember("abcd1234abcd1234"),
                dev(0x1234, 1, "Other", "Thing", "ABCD1234ABCD1234"),
            ],
            &[],
        );
        assert!(s.boards.is_empty());
        let s = scan(&[ember("abcd1234abcd1234")], &[]);
        assert_eq!(s.boards.len(), 1);
    }

    #[test]
    fn a_port_name_with_odd_bytes_is_not_shown() {
        let names = vec!["usb-EmberMesh_X_0123456789ABCDEF-if00\x1b[2J".to_owned()];
        let s = scan(&[ember("0123456789ABCDEF")], &names);
        assert!(s.boards.is_empty() || s.boards[0].port.is_none());
        let s = scan(&[ember("0123456789ABCDEF")], &[]);
        assert!(s.boards[0].port.is_none());
    }

    #[test]
    fn a_bootloader_needs_the_uf2_product_and_its_drive() {
        let bl = dev(0x239A, 0x29, "Adafruit", "nRF UF2", "0123456789ABCDEF");
        let drive = vec!["usb-Adafruit_nRF_UF2_0123456789ABCDEF-0:0".to_owned()];
        assert_eq!(
            scan_with(std::slice::from_ref(&bl), &[], Some(&drive))
                .boards
                .len(),
            1
        );
        let none = scan_with(std::slice::from_ref(&bl), &[], Some(&[]));
        assert!(none.boards.is_empty() && none.other[0].0.contains("without its drive"));
        let imposter = dev(
            0x239A,
            0x29,
            "Adafruit",
            "Feather UF2 clone",
            "0123456789ABCDEF",
        );
        assert!(scan(&[imposter], &[]).boards.is_empty());
    }

    #[test]
    fn a_long_answer_is_refused() {
        let long = "y".repeat(5000);
        let mut input = long.as_bytes();
        let mut out = Vec::new();
        let r = Io {
            input: &mut input,
            out: &mut out,
        }
        .confirm("ok?");
        assert!(r.unwrap_err().to_string().contains("too long"));
    }

    #[test]
    fn backup_summaries_name_the_directory_and_the_erase() {
        let d = Path::new("/b/dir");
        let t = backup_what("recover", Board::Xiao54, d);
        assert!(
            t.contains("/b/dir") && t.contains("ERASES THE WHOLE CHIP"),
            "{t}"
        );
        assert!(backup_what("recover", Board::XiaoEsp32s3, d).contains("WHOLE FLASH"));
        let t = backup_what("recover", Board::Xiao, d);
        assert!(t.contains("never erases the whole chip"), "{t}");
        let t = backup_what("restore", Board::Xiao, d);
        assert!(t.contains("/b/dir") && !t.contains("ERASES"), "{t}");
    }

    #[test]
    fn the_list_never_shows_a_tty_name() {
        let s = all();
        let items: Vec<Item> = s.boards.iter().cloned().map(Item::Board).collect();
        let t = render_list("Boards:", &items, &["x".into()]);
        assert!(!t.contains("ttyACM") && t.contains("Not offered"));
    }
}
