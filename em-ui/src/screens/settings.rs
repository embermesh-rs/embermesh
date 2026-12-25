//! The Settings section: a scrolling menu of pages (28 px rows with a summary on each), and the
//! pages themselves, built from the node's settings ([`crate::model::UiNode::setting`]).
//!
//! The menu: "Restart to apply (n)" while saved changes wait for a restart, then Device, Radio,
//! Bluetooth, Mesh, Location, Display, Sound, Storage (a link to the Storage section), Keys and the
//! Danger zone. A page the node has nothing for is left out. (A WiFi page will go right after
//! Bluetooth once the T-Deck supports it.)
//!
//! A page is a list of rows: group headers, read-only facts (20 px) and focusable rows (28 px,
//! also their touch targets). A focusable row opens its editor ([`crate::screens::editor`]),
//! flips a toggle in place, runs an action, or links to another page. A row whose dependency is
//! not met (retry wait while flood retries are off, the GPS rows while the GPS is off) is greyed
//! and says why; the fixed latitude and longitude show only while the advert location is Fixed.
//! A setting that needs a restart has a "restart" tag; one saved and waiting for the restart
//! shows its new value with a "pending" tag. Pages with explanations keep a two-line help strip
//! for the focused row at the bottom.

use alloc::vec::Vec;

use heapless::String as HString;

use crate::app::Ui;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{
    BatterySource, Condition, GpsStatus, NodeStatus, NotReadable, RadioState, SettingId,
    SettingState, SettingValue, StorageJob, StorageState, StorageStatus,
};
use crate::paint::Paint;
use crate::setting;
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTACTS, CONTENT, DIM, ERROR, FOCUS, SURFACE, TEXT, TEXT2};
use crate::widgets;

/// Height of a menu row: also its touch target.
pub const MENU_ROW_H: u16 = 28;
/// Menu rows visible at once.
pub const MENU_ROWS: usize = (CONTENT.h / MENU_ROW_H) as usize;
/// Height of a focusable page row: also its touch target.
pub const ROW_H: u16 = 28;
/// Height of a read-only page row.
pub const INFO_H: u16 = 20;
/// Height of a group header.
pub const HEADER_H: u16 = 18;
/// Height of the help strip.
pub const HELP_H: u16 = 28;
/// The help strip at the bottom of the content area.
pub const HELP: Rect = Rect::new(0, CONTENT.y + CONTENT.h - HELP_H, 320, HELP_H);
/// Rows a drag moves per this many pixels.
pub const DRAG_ROW_H: u16 = 20;

/// A page of the Settings section.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    /// Name, firmware, key, battery, GPS.
    Device,
    /// Preset, custom radio, TX power, radio facts.
    Radio,
    /// The advanced radio settings (from the Radio page).
    RadioAdvanced,
    /// Bluetooth on/off, name, PIN.
    Bluetooth,
    /// Contacts and messages.
    Mesh,
    /// Location sharing, telemetry, GPS.
    Location,
    /// Screen timeout, brightness, wake.
    Display,
    /// The volume of apps.
    Sound,
    /// Opens the Storage section.
    Storage,
    /// Keyboard, trackball and touch help.
    Keys,
    /// Restart, power off, factory reset.
    Danger,
}

impl Page {
    /// The pages of the menu, in order.
    pub const MENU: [Page; 10] = [
        Page::Device,
        Page::Radio,
        Page::Bluetooth,
        Page::Mesh,
        Page::Location,
        Page::Display,
        Page::Sound,
        Page::Storage,
        Page::Keys,
        Page::Danger,
    ];

    /// Title in the menu and the header.
    pub fn title(self) -> &'static str {
        match self {
            Page::Device => "Device",
            Page::Radio => "Radio",
            Page::RadioAdvanced => "Advanced",
            Page::Bluetooth => "Bluetooth",
            Page::Mesh => "Mesh",
            Page::Location => "Location",
            Page::Display => "Display",
            Page::Sound => "Sound",
            Page::Storage => "Storage",
            Page::Keys => "Keys",
            Page::Danger => "Danger zone",
        }
    }

    /// The page a back step returns to (`None`: the menu).
    pub fn parent(self) -> Option<Page> {
        match self {
            Page::RadioAdvanced => Some(Page::Radio),
            _ => None,
        }
    }

    /// The page keeps a help strip.
    pub fn has_help(self) -> bool {
        !matches!(self, Page::Keys | Page::Danger | Page::Storage)
    }
}

/// An entry of the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// "Restart to apply (n)".
    Restart(u8),
    /// A page.
    Page(Page),
}

/// The settings the node reported, by id (a cache the pages are built from).
pub type States = Vec<(SettingId, SettingState)>;

/// The state of `id` in `states`.
pub fn state(states: &States, id: SettingId) -> Option<&SettingState> {
    states.iter().find(|(i, _)| *i == id).map(|(_, s)| s)
}

/// What a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A group header.
    Header,
    /// A label and a value, read-only.
    Info,
    /// Free text.
    Note,
    /// A warning line.
    Warn,
    /// A setting: opens its editor, flips, or runs.
    Setting(SettingId),
    /// The custom radio editor.
    CustomRadio,
    /// Another page.
    Link(Page),
    /// Shows the PIN for a few seconds.
    ShowPin,
    /// The restart question for the waiting changes.
    RestartApply,
}

impl Kind {
    /// The row takes the focus.
    pub fn focusable(self) -> bool {
        matches!(
            self,
            Kind::Setting(_)
                | Kind::CustomRadio
                | Kind::Link(_)
                | Kind::ShowPin
                | Kind::RestartApply
        )
    }

    /// The row's height.
    pub fn height(self) -> u16 {
        match self {
            Kind::Header => HEADER_H,
            Kind::Info | Kind::Note | Kind::Warn => INFO_H,
            _ => ROW_H,
        }
    }
}

/// A tag at the right of a row's label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    /// None.
    None,
    /// Changing it needs a restart.
    Restart,
    /// A new value is saved and waits for the restart.
    Pending,
}

/// One row of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfoRow {
    /// Row type.
    pub kind: Kind,
    /// Label or header text.
    pub label: &'static str,
    /// Value text.
    pub value: HString<48>,
    /// Draw the value in the mono face.
    pub mono: bool,
    /// The restart / pending tag.
    pub tag: Tag,
    /// Why the row cannot be used now (greyed), if it cannot.
    pub disabled: Option<&'static str>,
    /// A toggle: draw a check box with the value.
    pub toggle: Option<bool>,
}

impl InfoRow {
    fn new(kind: Kind, label: &'static str, value: HString<48>) -> Self {
        InfoRow {
            kind,
            label,
            value,
            mono: false,
            tag: Tag::None,
            disabled: None,
            toggle: None,
        }
    }

    /// The help strip text for this row.
    pub fn help(&self) -> Option<&'static str> {
        match self.kind {
            _ if self.disabled.is_some() => self.disabled,
            Kind::Setting(id) => setting::help(id),
            Kind::CustomRadio => {
                Some("Type the frequency and pick the bandwidth, SF and CR yourself.")
            }
            Kind::Link(Page::RadioAdvanced) => {
                Some("Airtime, path hash, receive gain, duty cycle, listen before talk.")
            }
            Kind::Link(Page::Storage) => Some("Write a backup to the SD card before you erase."),
            Kind::ShowPin => Some("Shows the PIN for 10 seconds."),
            Kind::RestartApply => Some("Restart the node to apply the saved changes."),
            _ => None,
        }
    }
}

fn info(label: &'static str, value: HString<48>) -> InfoRow {
    InfoRow::new(Kind::Info, label, value)
}

fn header(label: &'static str) -> InfoRow {
    InfoRow::new(Kind::Header, label, HString::new())
}

fn note(label: &'static str) -> InfoRow {
    InfoRow::new(Kind::Note, label, HString::new())
}

/// The state in one or two words, without a percentage.
pub fn storage_state_word(st: &StorageStatus) -> &'static str {
    match st.state {
        StorageState::NoCard => "No card",
        StorageState::Starting => "Starting",
        StorageState::NeedsConsent => "Not set up",
        StorageState::Ready if st.full => "Full",
        StorageState::NotReadable(NotReadable::Full) => "Full",
        StorageState::Ready => "Ready",
        StorageState::Lost => "Card lost",
        StorageState::NotWritable => "Not writable",
        StorageState::NotReadable(_) => "Not usable",
        StorageState::Working { what, .. } => match what {
            StorageJob::Opening => "Opening",
            StorageJob::Backup => "Backing up",
            StorageJob::DeleteOld => "Deleting",
        },
    }
}

/// The state line of the card, with a percentage while a job runs.
pub fn storage_state_text(st: &StorageStatus) -> HString<48> {
    match st.state {
        StorageState::Working { pct, .. } => fmt!(48, "{} {pct}%", storage_state_word(st)),
        _ => fmt!(48, "{}", storage_state_word(st)),
    }
}

/// True when the card is in use, so its numbers mean something.
pub fn storage_in_use(st: &StorageStatus) -> bool {
    matches!(st.state, StorageState::Ready | StorageState::Working { .. })
}

/// True when the node has a pairing PIN to show.
pub fn has_pin(s: &NodeStatus) -> bool {
    s.ble.pin.is_some()
}

/// Overwrites the value of a shown PIN row with NULs (best effort: the row is about to be
/// dropped).
pub fn wipe_pin(rows: &mut [InfoRow]) {
    for r in rows
        .iter_mut()
        .filter(|r| r.kind == Kind::Setting(SettingId::BlePin) || r.label == "PIN")
    {
        let n = r.value.len();
        r.value.clear();
        for _ in 0..n {
            let _ = r.value.push('\0');
        }
        core::hint::black_box(&r.value);
        r.value.clear();
    }
}

fn radio_state_word(s: RadioState) -> &'static str {
    match s {
        RadioState::Starting => "Starting",
        RadioState::Ok => "Running",
        RadioState::TxOff => "TX off",
        RadioState::Fault => "Error",
    }
}

fn shown_value(st: &SettingState) -> &SettingValue {
    st.pending.as_ref().unwrap_or(&st.value)
}

fn value_text(states: &States, id: SettingId) -> Option<HString<40>> {
    let st = state(states, id)?;
    Some(setting::format_value(id, &st.desc.kind, shown_value(st)))
}

/// The one-line summary of a menu entry.
pub fn entry_summary(e: Entry, s: &NodeStatus, st: &StorageStatus, states: &States) -> HString<48> {
    match e {
        Entry::Restart(_) => fmt!(48, "Restart now"),
        Entry::Page(p) => match p {
            Page::Device => fmt!(48, "{} \u{b7} {}", s.name, format::version(s.firmware)),
            Page::Radio | Page::RadioAdvanced => {
                match crate::presets::label(&crate::screens::edit::params_of(s)) {
                    Some(n) => fmt!(48, "{n}"),
                    None => fmt!(
                        48,
                        "{} MHz \u{b7} SF{}",
                        format::mhz(s.radio.freq_khz),
                        s.radio.sf
                    ),
                }
            }
            Page::Bluetooth => {
                let link = if !s.ble.enabled {
                    "Off"
                } else if s.ble.connected {
                    "Connected"
                } else {
                    "On"
                };
                match s.ble.bonded {
                    Some(true) => fmt!(48, "{link} \u{b7} Paired"),
                    _ => fmt!(48, "{link}"),
                }
            }
            Page::Mesh => match state(states, SettingId::ManualAdd).map(shown_value) {
                Some(SettingValue::Bool(true)) => fmt!(48, "Add by hand"),
                Some(_) => match value_text(states, SettingId::AutoAddTypes) {
                    Some(t) => fmt!(48, "Auto-add: {t}"),
                    None => fmt!(48, "Auto-add"),
                },
                None => HString::new(),
            },
            Page::Location => match value_text(states, SettingId::AdvertLocation) {
                Some(t) => fmt!(48, "Advert: {t}"),
                None => HString::new(),
            },
            Page::Display => {
                let t = value_text(states, SettingId::ScreenTimeout);
                let b = value_text(states, SettingId::Brightness);
                match (t, b) {
                    (Some(t), Some(b)) => fmt!(48, "{t} \u{b7} {b}"),
                    (Some(t), None) => fmt!(48, "{t}"),
                    (None, Some(b)) => fmt!(48, "{b}"),
                    (None, None) => HString::new(),
                }
            }
            Page::Sound => match value_text(states, SettingId::AppVolume) {
                Some(t) => fmt!(48, "App volume: {t}"),
                None => HString::new(),
            },
            Page::Storage => storage_state_text(st),
            Page::Keys => fmt!(48, "Keyboard, trackball, touch"),
            Page::Danger => fmt!(48, "Restart, power off, erase"),
        },
    }
}

/// Whether the other setting a row depends on meets its condition.
fn condition_met(states: &States, other: SettingId, cond: Condition) -> bool {
    let Some(st) = state(states, other) else {
        return true;
    };
    match (cond, shown_value(st)) {
        (Condition::NonZero, SettingValue::Bool(b)) => *b,
        (Condition::NonZero, SettingValue::Int(v)) => *v != 0,
        (Condition::Equals(x), SettingValue::Int(v)) => *v == x,
        (Condition::Equals(x), SettingValue::Bool(b)) => i32::from(*b) == x,
        _ => true,
    }
}

/// Why a row is greyed when its dependency is not met.
fn dependency_reason(id: SettingId) -> &'static str {
    match id {
        SettingId::FloodRetryWait => "Turn flood retries on first.",
        SettingId::GpsInterval | SettingId::GpsFirstFix | SettingId::GpsStandby => {
            "Turn the GPS on first."
        }
        SettingId::FixedLat | SettingId::FixedLon => "Set Advert location to Fixed first.",
        SettingId::TimeZone => "Set Time zone to Manual offset first.",
        _ => "Not available now.",
    }
}

/// The row of setting `id`, if the node has it (unsupported FEM gain is left out).
fn setting_row(states: &States, id: SettingId) -> Option<InfoRow> {
    let st = state(states, id)?;
    let d = &st.desc;
    if id == SettingId::FemRxGain && !d.supported {
        return None;
    }
    let shown = shown_value(st);
    let mut r = InfoRow::new(
        if d.read_only {
            Kind::Info
        } else {
            Kind::Setting(id)
        },
        setting::label(id),
        fmt!(48, "{}", setting::format_value(id, &d.kind, shown)),
    );
    if let SettingValue::Bool(b) = shown {
        r.toggle = Some(*b);
    }
    r.tag = if st.pending.is_some() {
        Tag::Pending
    } else if d.restart {
        Tag::Restart
    } else {
        Tag::None
    };
    if !d.supported {
        r.disabled = Some(if d.reason.is_empty() {
            "Not available on this node."
        } else {
            d.reason
        });
    } else if let Some((other, cond)) = d.enabled_when
        && !condition_met(states, other, cond)
    {
        r.disabled = Some(dependency_reason(id));
    }
    Some(r)
}

fn push_setting(v: &mut Vec<InfoRow>, states: &States, id: SettingId) {
    if let Some(r) = setting_row(states, id) {
        v.push(r);
    }
}

/// The GPS rows of the Device page: the state, and the last position once there has been a fix.
fn gps_rows(g: &GpsStatus, v: &mut Vec<InfoRow>) {
    let live = g.on && g.fix;
    v.push(info(
        "GPS",
        if !g.found {
            fmt!(48, "Not found")
        } else if !g.on {
            fmt!(48, "Off")
        } else if live {
            fmt!(48, "Fix \u{b7} {} satellites", g.sats)
        } else if g.sats > 0 {
            fmt!(48, "Searching \u{b7} {} satellites", g.sats)
        } else {
            fmt!(48, "Searching")
        },
    ));
    if !g.found {
        return;
    }
    if let Some((lat, lon)) = g.position_e6 {
        v.push(info(
            if live { "Position" } else { "Last position" },
            fmt!(48, "{}, {}", format::degrees(lat), format::degrees(lon)),
        ));
    }
}

/// What a page needs to be built.
pub struct PageCtx<'a> {
    /// Node status.
    pub status: &'a NodeStatus,
    /// The node's settings.
    pub states: &'a States,
    /// The PIN is shown.
    pub reveal: bool,
    /// Saved changes wait for a restart.
    pub restart_pending: bool,
}

/// Builds the rows of a page. [`Page::Storage`] is a link, not a page: it has no rows.
pub fn build(page: Page, cx: &PageCtx<'_>) -> Vec<InfoRow> {
    let (s, states) = (cx.status, cx.states);
    let has = |id| state(states, id).is_some();
    let mut v = Vec::with_capacity(16);
    match page {
        Page::Device => {
            if has(SettingId::Name) {
                push_setting(&mut v, states, SettingId::Name);
            } else {
                v.push(info("Name", fmt!(48, "{}", s.name)));
            }
            push_setting(&mut v, states, SettingId::BatteryAlert);
            v.push(info("Firmware", fmt!(48, "{}", s.firmware)));
            v.push(info("Build", fmt!(48, "{}", s.build)));
            let mut key = info("Public key", format::hex_groups::<48>(&s.pub_key[..8]));
            key.mono = true;
            v.push(key);
            v.push(info("Contacts", fmt!(48, "{} known", s.contacts_known)));
            match s.battery {
                Some(b) => {
                    v.push(info(
                        "Battery",
                        match b.source {
                            BatterySource::Cell => fmt!(48, "{} mV  {}%", b.mv, b.percent),
                            BatterySource::External => fmt!(48, "USB power"),
                            BatterySource::Settling => fmt!(48, "Settling"),
                        },
                    ));
                    v.push(info(
                        "Charging",
                        match b.charging {
                            Some(true) => fmt!(48, "Yes"),
                            Some(false) => fmt!(48, "No"),
                            None => fmt!(48, "Unknown"),
                        },
                    ));
                }
                None => v.push(info("Battery", fmt!(48, "Not available"))),
            }
            if let Some(g) = &s.gps {
                gps_rows(g, &mut v);
            }
        }
        Page::Radio => {
            let editable = has(SettingId::Radio);
            if editable {
                push_setting(&mut v, states, SettingId::Radio);
                let mut c = InfoRow::new(Kind::CustomRadio, "Custom radio", HString::new());
                c.tag = Tag::Restart;
                v.push(c);
            }
            push_setting(&mut v, states, SettingId::TxPower);
            if cx.restart_pending {
                v.push(InfoRow::new(
                    Kind::RestartApply,
                    "Restart",
                    fmt!(48, "Apply the changes now"),
                ));
            }
            v.push(header("Running now"));
            v.push(info(
                "State",
                fmt!(48, "{}", radio_state_word(s.radio.state)),
            ));
            v.push(info(
                "Frequency",
                fmt!(48, "{} MHz", format::mhz(s.radio.freq_khz)),
            ));
            v.push(info("Spreading", fmt!(48, "SF{}", s.radio.sf)));
            v.push(info(
                "Bandwidth",
                fmt!(48, "{} kHz", format::bw_khz(s.radio.bw_hz)),
            ));
            v.push(info("Coding rate", fmt!(48, "4/{}", s.radio.cr)));
            if !has(SettingId::TxPower) {
                v.push(info("TX power", fmt!(48, "{} dBm", s.radio.tx_dbm)));
            }
            if !editable && let Some(p) = &s.radio.preset {
                v.push(info("Preset", fmt!(48, "{p}")));
            }
            if ADVANCED.iter().any(|&id| has(id)) {
                v.push(InfoRow::new(
                    Kind::Link(Page::RadioAdvanced),
                    "Advanced...",
                    HString::new(),
                ));
            }
        }
        Page::RadioAdvanced => {
            for &id in ADVANCED {
                push_setting(&mut v, states, id);
            }
        }
        Page::Bluetooth => {
            push_setting(&mut v, states, SettingId::Bluetooth);
            push_setting(&mut v, states, SettingId::BleName);
            let pin_text = match s.ble.pin {
                None => fmt!(48, "Not set"),
                Some(p) if cx.reveal => fmt!(48, "{p:06}"),
                Some(_) => fmt!(48, "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"),
            };
            match setting_row(states, SettingId::BlePin) {
                Some(mut r) => {
                    r.value = pin_text;
                    v.push(r);
                }
                None => v.push(info("PIN", pin_text)),
            }
            if has_pin(s) {
                v.push(InfoRow::new(Kind::ShowPin, "Show PIN", HString::new()));
            }
            v.push(info(
                "Pairing",
                match s.ble.bonded {
                    Some(true) => fmt!(48, "Paired"),
                    Some(false) => fmt!(48, "Not paired"),
                    None => fmt!(48, "Unknown"),
                },
            ));
            v.push(info(
                "Link",
                if !s.ble.enabled {
                    fmt!(48, "Off")
                } else if s.ble.connected {
                    fmt!(48, "Connected")
                } else {
                    fmt!(48, "Idle")
                },
            ));
        }
        Page::Mesh => {
            let first = [
                SettingId::ManualAdd,
                SettingId::AutoAddTypes,
                SettingId::OverwriteOldest,
                SettingId::AutoAddMaxHops,
                SettingId::FindAllow,
                SettingId::ContactNotices,
            ];
            if first.iter().any(|&id| has(id)) {
                v.push(header("Adding contacts"));
                for id in first {
                    push_setting(&mut v, states, id);
                }
            }
            let second = [
                SettingId::FloodRetries,
                SettingId::FloodRetryWait,
                SettingId::DefaultFloodScope,
                SettingId::DataMessages,
                SettingId::MeshTimeSync,
                SettingId::TimeZoneName,
                SettingId::TimeZone,
            ];
            if second.iter().any(|&id| has(id)) {
                v.push(header("Messages"));
                for id in second {
                    push_setting(&mut v, states, id);
                }
            }
        }
        Page::Location => {
            let gps_found = s.gps.is_some_and(|g| g.found);
            let sharing = [
                SettingId::AdvertLocation,
                SettingId::FixedLat,
                SettingId::FixedLon,
                SettingId::SetLocationFromGps,
                SettingId::TelemetryBase,
                SettingId::TelemetryLocation,
                SettingId::TelemetryEnvironment,
            ];
            if sharing.iter().any(|&id| has(id)) {
                v.push(header("Sharing"));
                for id in sharing {
                    let Some(mut r) = setting_row(states, id) else {
                        continue;
                    };
                    match id {
                        // Only while Advert location is Fixed.
                        SettingId::FixedLat | SettingId::FixedLon if r.disabled.is_some() => {
                            continue;
                        }
                        SettingId::SetLocationFromGps => {
                            if !gps_found {
                                continue;
                            }
                            if !s.gps.is_some_and(|g| g.on && g.fix) && r.disabled.is_none() {
                                r.disabled = Some("No GPS fix yet. Try outdoors.");
                            }
                        }
                        _ => {}
                    }
                    v.push(r);
                }
            }
            if gps_found {
                let gps = [
                    SettingId::Gps,
                    SettingId::GpsInterval,
                    SettingId::GpsFirstFix,
                    SettingId::GpsStandby,
                ];
                if gps.iter().any(|&id| has(id)) {
                    v.push(header("GPS"));
                    for id in gps {
                        push_setting(&mut v, states, id);
                    }
                }
            }
        }
        Page::Display => {
            for id in [
                SettingId::ScreenTimeout,
                SettingId::Brightness,
                SettingId::WakeOnMessage,
            ] {
                push_setting(&mut v, states, id);
            }
        }
        Page::Sound => push_setting(&mut v, states, SettingId::AppVolume),
        Page::Storage => {}
        Page::Keys => {
            for n in KEYS {
                v.push(note(n));
            }
        }
        Page::Danger => {
            let mut w = InfoRow::new(
                Kind::Warn,
                "These act at once and cannot be undone.",
                HString::new(),
            );
            w.value.clear();
            v.push(w);
            push_setting(&mut v, states, SettingId::Restart);
            push_setting(&mut v, states, SettingId::PowerOff);
            if has(SettingId::FactoryReset) {
                v.push(InfoRow::new(
                    Kind::Link(Page::Storage),
                    "Back up to SD first",
                    HString::new(),
                ));
            }
            push_setting(&mut v, states, SettingId::FactoryReset);
        }
    }
    v
}

/// The settings of the Advanced radio page.
pub const ADVANCED: &[SettingId] = &[
    SettingId::AirtimeFactor,
    SettingId::PathHashMode,
    SettingId::MultiAcks,
    SettingId::RxGainBoost,
    SettingId::FemRxGain,
    SettingId::RxDutyCycle,
    SettingId::CadAuto,
    SettingId::CadOffset,
    SettingId::CadProbeInterval,
    SettingId::CadBusyCap,
    SettingId::ClientRepeat,
];

const KEYS: &[&str] = &[
    "Trackball moves, click or Enter opens",
    "C O A R S E open the Home tiles",
    "Left or Backspace goes back",
    "Type on a recent item to reply",
    "Right on a recent item opens its chat",
    "Lists: type to filter, Space pages",
    ", and . change the list filter",
    "Touch: tap opens, drag scrolls",
    "In a chat, Enter on a message: details",
    "Up from the first row: the list filter",
    "Settings: Enter changes, flips a switch",
    "Numbers: Up/Down step, or type digits",
    "Hold + or - on the screen to repeat",
    "Pickers: type a letter to jump",
    "Lists: Bksp marks removed, Enter restores",
    "PIN: Tab shows or hides the digits",
];

/// True for a page with nothing on it for this node.
pub fn page_empty(page: Page, cx: &PageCtx<'_>) -> bool {
    match page {
        Page::Storage | Page::Keys | Page::Device | Page::Radio | Page::Bluetooth => false,
        _ => build(page, cx)
            .iter()
            .all(|r| !r.kind.focusable() && r.kind != Kind::Info),
    }
}

/// The menu entries for this node.
pub fn menu(cx: &PageCtx<'_>, pending: u8) -> Vec<Entry> {
    let mut v = Vec::with_capacity(Page::MENU.len() + 1);
    if cx.restart_pending {
        v.push(Entry::Restart(pending.max(1)));
    }
    for p in Page::MENU {
        if !page_empty(p, cx) {
            v.push(Entry::Page(p));
        }
    }
    v
}

/// The first focusable row at or after `from`.
pub fn first_focus(rows: &[InfoRow]) -> Option<usize> {
    rows.iter().position(|r| r.kind.focusable())
}

/// The focusable row after (`d` > 0) or before (`d` < 0) row `from`, if any.
pub fn next_focus(rows: &[InfoRow], from: usize, d: isize) -> Option<usize> {
    if d > 0 {
        (from + 1..rows.len()).find(|&i| rows[i].kind.focusable())
    } else {
        (0..from.min(rows.len()))
            .rev()
            .find(|&i| rows[i].kind.focusable())
    }
}

/// The band the rows of `page` use (above the help strip where there is one).
pub fn rows_area(page: Page) -> Rect {
    if page.has_help() {
        Rect::new(0, CONTENT.y, 320, CONTENT.h - HELP_H)
    } else {
        CONTENT
    }
}

/// The rows that fit from `top`: (row index, rectangle).
pub fn layout(rows: &[InfoRow], top: usize, area: Rect) -> Vec<(usize, Rect)> {
    let mut v = Vec::with_capacity(10);
    let mut y = area.y;
    for (i, r) in rows.iter().enumerate().skip(top) {
        let h = r.kind.height();
        if y + h > area.y + area.h {
            break;
        }
        v.push((i, Rect::new(0, y, 317, h)));
        y += h;
    }
    v
}

/// The largest scroll position: the last rows just fit.
pub fn max_top(rows: &[InfoRow], area: Rect) -> usize {
    let mut h = 0u16;
    let mut top = rows.len();
    while top > 0 {
        let rh = rows[top - 1].kind.height();
        if h + rh > area.h {
            break;
        }
        h += rh;
        top -= 1;
    }
    top
}

/// The scroll position that shows row `i` (keeping `top` when it already does). A header right
/// above the row comes into view with it.
pub fn top_for(rows: &[InfoRow], top: usize, i: usize, area: Rect) -> usize {
    let mut top = top.min(i);
    if i > 0 && top == i && rows[i - 1].kind == Kind::Header {
        top = i - 1;
    }
    while !layout(rows, top, area).iter().any(|&(k, _)| k == i) && top < i {
        top += 1;
    }
    top.min(max_top(rows, area).max(top.min(i)))
}

/// The focusable row under (`x`, `y`) on a page scrolled to `top`.
pub fn row_at(rows: &[InfoRow], top: usize, area: Rect, x: u16, y: u16) -> Option<usize> {
    layout(rows, top, area)
        .into_iter()
        .find(|&(i, r)| rows[i].kind.focusable() && r.contains(x as i32, y as i32))
        .map(|(i, _)| i)
}

/// The drawn rectangle of visible menu row `i`: also its touch target.
pub fn menu_row(i: usize) -> Rect {
    Rect::new(0, CONTENT.y + i as u16 * MENU_ROW_H, 317, MENU_ROW_H)
}

/// Paints the Settings menu.
pub fn paint_menu(ui: &Ui, p: &mut Paint<'_, '_>) {
    let Some(s) = ui.status.as_ref() else {
        return;
    };
    let entries = &ui.menu;
    let top = ui.menu_top;
    for i in 0..MENU_ROWS {
        let r = menu_row(i);
        let Some(&e) = entries.get(top + i) else {
            p.cell(
                r,
                |h| {
                    h.u8(0xF0);
                },
                |c| c.fill_rect(r, BG),
            );
            continue;
        };
        let focused = top + i == ui.settings_sel;
        let line = entry_summary(e, s, &ui.storage, &ui.settings_states);
        let (title, accent): (HString<32>, _) = match e {
            Entry::Restart(n) => (fmt!(32, "Restart to apply ({n})"), CONTACTS),
            Entry::Page(Page::Danger) => (fmt!(32, "Danger zone"), ERROR),
            Entry::Page(pg) => (fmt!(32, "{}", pg.title()), TEXT),
        };
        p.cell(
            r,
            |h| {
                h.str(&title).str(&line).bool(focused);
            },
            |c| {
                widgets::row_frame(c, r, focused, theme::SETTINGS);
                let y = r.y as i32;
                let hh = r.h as i32;
                let end = widgets::label(c, Face::Body, 12, y, hh, 170, &title, accent);
                let w = 300 - (end + 12);
                widgets::label_right(c, Face::Small, 298, y, hh, w, &line, TEXT2);
                widgets::label_right(
                    c,
                    Face::Body,
                    312,
                    y,
                    hh,
                    12,
                    ">",
                    if focused { TEXT } else { DIM },
                );
            },
        );
    }
    let rest = Rect::new(
        0,
        CONTENT.y + MENU_ROWS as u16 * MENU_ROW_H,
        317,
        CONTENT.h - MENU_ROWS as u16 * MENU_ROW_H,
    );
    p.cell(
        rest,
        |h| {
            h.u8(0xF1);
        },
        |c| c.fill_rect(rest, BG),
    );
    let sb = Rect::new(317, CONTENT.y, 3, CONTENT.h);
    let n = entries.len();
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(top);
        },
        |c| widgets::scrollbar(c, sb, n, top, MENU_ROWS, theme::SETTINGS),
    );
}

fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::Header => 0,
        Kind::Info => 1,
        Kind::Note => 2,
        Kind::Warn => 3,
        Kind::Setting(id) => 16 + id as u8,
        Kind::CustomRadio => 4,
        Kind::Link(p) => 96 + p as u8,
        Kind::ShowPin => 7,
        Kind::RestartApply => 8,
    }
}

/// Paints the rows of the open page and its help strip.
pub fn paint_page(ui: &Ui, p: &mut Paint<'_, '_>, page: Page) {
    let accent = theme::SETTINGS;
    let area = rows_area(page);
    let top = ui.info_top;
    let rows = &ui.info_rows;
    let laid = layout(rows, top, area);
    let mut used = area.y;
    for &(i, r) in &laid {
        let row = &rows[i];
        let focused = row.kind.focusable() && ui.info_sel == i;
        used = r.y + r.h;
        p.cell(
            r,
            |h| {
                h.u8(kind_code(row.kind))
                    .str(row.label)
                    .str(&row.value)
                    .bool(row.mono)
                    .bool(focused)
                    .u8(row.tag as u8)
                    .bool(row.disabled.is_some())
                    .u8(row.toggle.map_or(2, u8::from));
            },
            |c| paint_row(c, row, r, focused, accent),
        );
    }
    let rest = Rect::new(0, used, 317, (area.y + area.h).saturating_sub(used));
    p.cell(
        rest,
        |h| {
            h.u8(0xF2);
        },
        |c| c.fill_rect(rest, BG),
    );
    let sb = Rect::new(317, area.y, 3, area.h);
    let n = rows.len();
    let vis = laid.len();
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(top).usize(vis);
        },
        |c| widgets::scrollbar(c, sb, n, top, vis.max(1), accent),
    );
    if page.has_help() {
        let help = rows.get(ui.info_sel).and_then(InfoRow::help).unwrap_or("");
        let greyed = rows.get(ui.info_sel).is_some_and(|r| r.disabled.is_some());
        p.cell(
            HELP,
            |h| {
                h.str(help).bool(greyed);
            },
            |c| paint_help(c, help, greyed),
        );
    }
}

fn paint_help(c: &mut crate::Canvas<'_>, help: &str, greyed: bool) {
    c.fill_rect(HELP, BG);
    c.fill_rect(Rect::new(0, HELP.y, 320, 1), FOCUS);
    let f = Face::Small.font();
    let mut row = 0;
    let lh = 13;
    let col = if greyed { CONTACTS } else { TEXT2 };
    text::wrap(&f, help, 304, &mut |range| {
        if row < 2 {
            let base = text::baseline_in(&f, HELP.y as i32 + 1 + row * lh, lh);
            text::draw(c, &f, 8, base, &help[range], col);
        }
        row += 1;
    });
}

fn paint_row(
    c: &mut crate::Canvas<'_>,
    row: &InfoRow,
    r: Rect,
    focused: bool,
    accent: embedded_graphics_core::pixelcolor::Rgb565,
) {
    c.fill_rect(r, BG);
    let y = r.y as i32;
    let h = r.h as i32;
    match row.kind {
        Kind::Header => {
            widgets::label(c, Face::Small, 8, y + 4, h - 4, 300, row.label, accent);
            c.fill_rect(Rect::new(8, r.y + r.h - 1, 304, 1), SURFACE);
        }
        Kind::Info => {
            let lw = (text::width(&Face::Body.font(), row.label) as i32).min(190);
            widgets::label(c, Face::Body, 8, y, h, lw, row.label, TEXT2);
            let face = if row.mono { Face::Mono } else { Face::Body };
            let x = (8 + lw + 12).max(132);
            widgets::label(c, face, x, y, h, 312 - x, &row.value, TEXT);
        }
        Kind::Note => {
            widgets::label(c, Face::Small, 8, y, h, 300, row.label, TEXT2);
        }
        Kind::Warn => {
            widgets::label(c, Face::Body, 8, y, h, 300, row.label, CONTACTS);
        }
        _ => {
            if focused {
                c.fill_rect(r, FOCUS);
                c.fill_rect(Rect::new(0, r.y, 3, r.h), theme::HOME);
            }
            let off = row.disabled.is_some();
            let danger = matches!(
                row.kind,
                Kind::Setting(SettingId::FactoryReset | SettingId::PowerOff)
            );
            let label_col = if off {
                DIM
            } else if danger {
                ERROR
            } else {
                TEXT
            };
            let end = widgets::label(c, Face::Body, 10, y, h, 176, row.label, label_col);
            let tag = match row.tag {
                Tag::Pending => Some(("pending", CONTACTS)),
                Tag::Restart => Some(("restart", DIM)),
                Tag::None => None,
            };
            let mut vx = end + 8;
            if let Some((t, col)) = tag {
                vx = widgets::label(c, Face::Small, end + 6, y + 1, h, 60, t, col) + 8;
            }
            let chevron = row.toggle.is_none() && !matches!(row.kind, Kind::ShowPin);
            let right = if chevron { 300 } else { 312 };
            let vcol = if off { DIM } else { TEXT2 };
            match row.toggle {
                Some(on) => {
                    let s = if on { "On" } else { "Off" };
                    let w = text::width(&Face::Body.font(), s) as i32;
                    widgets::label_right(
                        c,
                        Face::Body,
                        right,
                        y,
                        h,
                        40,
                        s,
                        if off { DIM } else { TEXT },
                    );
                    widgets::checkbox(
                        c,
                        right - w - 18,
                        y + 8,
                        on,
                        if off { DIM } else { theme::HOME },
                    );
                }
                None => {
                    widgets::label_right(
                        c,
                        Face::Body,
                        right,
                        y,
                        h,
                        (right - vx).max(0),
                        &row.value,
                        vcol,
                    );
                }
            }
            if chevron {
                widgets::label_right(
                    c,
                    Face::Body,
                    312,
                    y,
                    h,
                    10,
                    ">",
                    if focused { TEXT } else { DIM },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_clears_only_the_pin_row() {
        let mut rows = alloc::vec![
            info("Name", fmt!(48, "Zed")),
            info("PIN", fmt!(48, "123456"))
        ];
        wipe_pin(&mut rows);
        assert_eq!(rows[0].value.as_str(), "Zed");
        assert!(rows[1].value.is_empty());
    }

    #[test]
    fn menu_rows_are_28_px_targets_inside_the_content_area() {
        assert_eq!(menu_row(0).y, CONTENT.y);
        assert!(menu_row(MENU_ROWS - 1).bottom() <= CONTENT.bottom());
        const { assert!(MENU_ROW_H >= 28 && ROW_H >= 28) };
        assert_eq!(HELP.bottom(), CONTENT.bottom());
    }

    #[test]
    fn layout_scrolls_to_show_a_row_with_its_header() {
        let mut rows = Vec::new();
        rows.push(header("A"));
        for _ in 0..10 {
            rows.push(InfoRow::new(
                Kind::Setting(SettingId::Gps),
                "x",
                HString::new(),
            ));
        }
        rows.push(header("B"));
        rows.push(InfoRow::new(
            Kind::Setting(SettingId::Name),
            "y",
            HString::new(),
        ));
        let area = rows_area(Page::Mesh);
        let last = rows.len() - 1;
        let top = top_for(&rows, 0, last, area);
        let l = layout(&rows, top, area);
        assert!(l.iter().any(|&(i, _)| i == last));
        assert!(l.iter().all(|&(_, r)| r.bottom() <= area.bottom()));
        assert_eq!(
            top_for(&rows, top, 1, area),
            0,
            "the header above comes with it"
        );
        assert!(max_top(&rows, area) <= top);
        assert_eq!(next_focus(&rows, 0, 1), Some(1));
        assert_eq!(next_focus(&rows, 10, 1), Some(12), "headers are skipped");
        assert_eq!(next_focus(&rows, 1, -1), None);
    }
}
