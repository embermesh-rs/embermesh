//! The T1's on-screen pages, drawn into a 1 bpp [`FrameBuf`]: no hardware, host tested.
//!
//! Layout and wording follow ZephCore's mono UI (`helpers/ui-button/ui_pages.c`): a top bar (node
//! name left, clock and battery percent right), a row of page dots, a separator line, then the
//! page's rows centred in what is left. Companion pages: Messages, Recent, Radio, Traffic,
//! Bluetooth, Advert, GPS, Buzzer, LEDs, Msg wake (TFT only), Sensors, Offgrid, DFU, Shutdown
//! (ZephCore's list without the WiFi page, with Msg wake added); every other role: Status, Radio, Shutdown.

use core::fmt::Write as _;

use heapless::{String, Vec};

use super::font5x7::CELL_W;
use super::mono::{FrameBuf, HEIGHT, WIDTH};
use super::theme::{self, Color, DIM, ERROR, FAINT, INFO, OK, TX, WARN, WHITE};

/// The e-paper build (200x200 or 192x176): body text is drawn at double size where it fits.
const EPD: bool = cfg!(feature = "epd");
/// Row pitch of the content area.
const LINE_H: usize = if EPD { 24 } else { 12 };
/// Top of the page dots.
const DOTS_Y: usize = 10;
/// The separator line under the dots.
const SEP_Y: usize = if EPD { 15 } else { 16 };
/// First content row.
const CONTENT_Y: usize = if EPD { 22 } else { 20 };
/// Height of the content area.
const CONTENT_H: usize = HEIGHT - CONTENT_Y;
/// Characters of text that fit a row.
pub const COLS: usize = WIDTH / CELL_W;
/// A clock below this is "not set" (1 Jan 2025, ZephCore's sanity bound).
pub const CLOCK_MIN: u32 = 1_735_689_600;

/// A page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// Unread count, link to the app, offgrid state, uptime.
    Messages,
    /// Recently heard contacts.
    Recent,
    /// LoRa parameters, noise floor and packet counts.
    Radio,
    /// Packet counts.
    Traffic,
    /// BLE state and switch.
    Bluetooth,
    /// Send an advert.
    Advert,
    /// GPS state and switch (see [`GpsControl`]).
    Gps,
    /// Buzzer on or off.
    Buzzer,
    /// LEDs on or off.
    Leds,
    /// Whether a message turns the screen on (a TFT build only).
    MsgWake,
    /// Environment sensors (none yet) and the battery.
    Sensors,
    /// Off-grid mode (client repeat), with a confirming second press.
    Offgrid,
    /// Reboot into the BLE DFU bootloader.
    Dfu,
    /// Power off.
    Shutdown,
    /// Repeater-style status: role, uptime, clock, battery.
    Status,
}

const COMPANION: &[Page] = &[
    Page::Messages,
    Page::Recent,
    Page::Radio,
    Page::Traffic,
    Page::Bluetooth,
    Page::Advert,
    Page::Gps,
    Page::Buzzer,
    Page::Leds,
    #[cfg(not(feature = "epd"))]
    Page::MsgWake,
    Page::Sensors,
    Page::Offgrid,
    Page::Dfu,
    Page::Shutdown,
];
const COMPANION_QUIET: &[Page] = &[
    Page::Messages,
    Page::Recent,
    Page::Radio,
    Page::Traffic,
    Page::Bluetooth,
    Page::Advert,
    Page::Gps,
    Page::Leds,
    #[cfg(not(feature = "epd"))]
    Page::MsgWake,
    Page::Sensors,
    Page::Offgrid,
    Page::Dfu,
    Page::Shutdown,
];
const SERVER: [Page; 3] = [Page::Status, Page::Radio, Page::Shutdown];

/// The pages of a node, in navigation order (ZephCore `active_pages`). A companion on a board
/// without a buzzer (`buzzer` false) has no Buzzer page.
pub fn pages(companion: bool, buzzer: bool) -> &'static [Page] {
    match (companion, buzzer) {
        (true, true) => COMPANION,
        (true, false) => COMPANION_QUIET,
        (false, _) => &SERVER,
    }
}

/// Which transport the app is connected over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    /// No app.
    #[default]
    None,
    /// BLE.
    Ble,
    /// USB serial.
    Usb,
}

/// A destructive action waiting for its confirming second press.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Confirm {
    /// Nothing pending.
    #[default]
    None,
    /// Off-grid mode toggle.
    Offgrid,
    /// DFU reboot.
    Dfu,
    /// Power off.
    Shutdown,
}

/// What the GPS is doing (ZephCore `gps_state`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpsState {
    /// Powered down.
    #[default]
    Off,
    /// Asleep between fix cycles.
    Standby,
    /// Searching for satellites.
    Acquiring,
}

/// What the GPS page shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpsStatus {
    /// A GNSS receiver was detected (false: the page says so and the toggle does nothing).
    pub available: bool,
    /// The receiver is switched on.
    pub enabled: bool,
    /// What it is doing.
    pub state: GpsState,
    /// Satellites in view.
    pub sats: u8,
    /// Seconds since the last fix, if there was one.
    pub last_fix_age_s: Option<u32>,
    /// Seconds until the next search while in standby (0: none planned).
    pub next_search_s: u32,
    /// The last solution was a satellite fix.
    pub fix: bool,
    /// Last known latitude, micro-degrees (0 with `lon_e6` 0: no position yet).
    pub lat_e6: i32,
    /// Last known longitude, micro-degrees.
    pub lon_e6: i32,
    /// UNIX seconds of the last fix (0: none; below [`CLOCK_MIN`]: not a real date).
    pub utc: u32,
}

/// Builds the page's status from what the GPS task publishes (`em_app::gps::state` and
/// `GpsHandle::info`), with the position cut to the 4 decimals the page shows and the time to
/// the minute, so an unchanged picture compares equal and a jittering fix does not redraw every
/// second. A receiver that is not there gives the empty status. `last_fix_age_s` is `None`
/// before the first validated fix.
pub fn gps_status_from(
    available: bool,
    st: &em_app::gps::GpsState,
    duty: GpsState,
    last_fix_age_s: Option<u32>,
    next_search_s: u32,
) -> GpsStatus {
    if !available {
        return GpsStatus::default();
    }
    GpsStatus {
        available: true,
        enabled: st.on,
        state: if st.on { duty } else { GpsState::Off },
        sats: st.sats,
        last_fix_age_s,
        next_search_s,
        fix: st.on && st.fix,
        lat_e6: st.lat_e6 / 100 * 100,
        lon_e6: st.lon_e6 / 100 * 100,
        utc: st.utc / 60 * 60,
    }
}

/// What the GPS driver gives the UI. The driver registers one with the display
/// (`display::register_gps`); until then [`NoGps`] answers.
pub trait GpsControl: Sync {
    /// The current state, for the GPS page (read about once a second while the screen is on).
    fn status(&self) -> GpsStatus;
    /// Switches the receiver on or off (the page's press and the four-tap shortcut call it, only
    /// when `status().available`). The UI persists the choice in the prefs itself.
    fn set_enabled(&self, on: bool);
}

/// The stand-in until a GPS driver registers: no receiver.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoGps;

impl GpsControl for NoGps {
    fn status(&self) -> GpsStatus {
        GpsStatus::default()
    }
    fn set_enabled(&self, _on: bool) {}
}

/// What never changes while running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// Node name (boot).
    pub name: String<32>,
    /// Role label.
    pub role: &'static str,
    /// Board label.
    pub board: &'static str,
    /// Firmware version, `v1.19.0.1`.
    pub version: &'static str,
}

/// One recently heard contact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentRow {
    /// Name (15 characters at most).
    pub name: String<16>,
    /// Seconds since heard.
    pub age_s: u32,
}

/// Everything the pages show that can change. Times are pre-quantised by the caller so that
/// equal values mean an identical picture (uptime to the minute, ages to 5 s, clock to the minute).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Live {
    /// Battery, millivolts (0 = unknown).
    pub battery_mv: u16,
    /// Battery, percent.
    pub battery_pct: u8,
    /// USB power is present. The battery sense then reads the charger rail, so the readouts say
    /// "USB" in place of a voltage or percentage.
    pub usb: bool,
    /// Uptime, seconds.
    pub uptime_s: u32,
    /// Wall clock, UNIX seconds (below [`CLOCK_MIN`] = not set).
    pub rtc: u32,
    /// Messages waiting for the app.
    pub unread: u16,
    /// Where the app is connected.
    pub link: Link,
    /// Offgrid mode is active.
    pub offgrid: bool,
    /// Recently heard contacts, newest first.
    pub recent: Vec<RecentRow, 4>,
    /// Frequency, kHz.
    pub freq_khz: u32,
    /// Bandwidth, tenths of kHz.
    pub bw_x10: u32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate denominator.
    pub cr: u8,
    /// TX power, dBm.
    pub tx_dbm: i8,
    /// A BLE link is up.
    pub ble_link: bool,
    /// The passkey, while a pairing is displaying it.
    pub pairing_pin: Option<u32>,
    /// The buzzer is audible.
    pub buzzer_on: bool,
    /// The LEDs are disabled.
    pub leds_off: bool,
    /// A message does not turn the screen on.
    pub msg_wake_off: bool,
    /// An advert was just sent (`true` = flood), shown for two seconds.
    pub advert_sent: Option<bool>,
    /// "Light on message" was just switched (the new state), shown briefly.
    pub msg_light: Option<bool>,
    /// A confirmation is pending.
    pub confirm: Confirm,
    /// The radio's transmit gate is closed (no preset configured, or a change awaits a reboot).
    pub tx_off: bool,
    /// BLE is switched on.
    pub ble_on: bool,
    /// Off-grid mode can be entered on this band.
    pub offgrid_avail: bool,
    /// The GPS.
    pub gps: GpsStatus,
    /// The radio counters are valid (a server role has none).
    pub has_radio_stats: bool,
    /// Frames received.
    pub rx: u32,
    /// Frames sent.
    pub tx: u32,
    /// Receive errors.
    pub rx_err: u32,
    /// Noise floor, dBm.
    pub noise_floor: i16,
    /// LoRa sync word.
    pub sync_word: u8,
    /// LoRa preamble length, symbols.
    pub preamble: u16,
    /// Display offset from UTC, minutes (the clock itself stays UTC).
    pub tz_min: i16,
    /// What last set the clock: `L`, `A`, `M` or `G` (`\0`: unknown, no tag shown).
    pub time_tag: char,
}

/// Everything a drawn frame is made from besides the fixed [`Info`] and page list: the page shown
/// and its [`Live`] values. [`render`] reads nothing else, so equal frames are identical pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The page index.
    pub idx: usize,
    /// What the page shows.
    pub live: Live,
}

/// Whether the panel must be redrawn: `next` differs from the frame on it (`None`: unknown).
/// The page index is part of the frame: a page change alone must redraw (it once did not, so a
/// press only appeared on screen at the next press).
pub fn needs_redraw(drawn: Option<&Frame>, next: &Frame) -> bool {
    drawn != Some(next)
}

/// Draws the coloured `parts` as one centred line at `y`. Parts of different colours must be
/// separated by a blank cell (a space at the end of the first or the start of the next): colour
/// is per 4x4 tile, and a cell is 6 wide.
fn centered_parts(fb: &mut FrameBuf, y: usize, parts: &[(&str, Color)]) {
    let n = parts
        .iter()
        .map(|(s, _)| s.chars().count())
        .sum::<usize>()
        .min(COLS);
    // On the e-paper a row that fits at double size is drawn at double size (ZephCore's T-Echo
    // uses a 10x16 font); a longer one stays at 6x8.
    let scale = if EPD && n * CELL_W * 2 <= WIDTH { 2 } else { 1 };
    let w = n * CELL_W * scale;
    let y = if scale == 2 {
        y
    } else {
        y + 4 * usize::from(EPD)
    };
    let mut x = WIDTH.saturating_sub(w) / 2;
    for &(s, c) in parts {
        fb.pen(c);
        x = fb.text(x, y, s, scale);
    }
}

/// Draws row `i` of `n` centred rows in white.
fn row(fb: &mut FrameBuf, i: usize, n: usize, s: &str) {
    rowc(fb, i, n, s, WHITE);
}

/// Draws row `i` of `n` centred rows in colour `c`.
fn rowc(fb: &mut FrameBuf, i: usize, n: usize, s: &str, c: Color) {
    row_parts(fb, i, n, &[(s, c)]);
}

/// Draws row `i` of `n` centred rows from coloured parts (see [`centered_parts`]).
fn row_parts(fb: &mut FrameBuf, i: usize, n: usize, parts: &[(&str, Color)]) {
    let top = CONTENT_Y + CONTENT_H.saturating_sub(n * LINE_H) / 2;
    centered_parts(fb, top + i * LINE_H, parts);
}

fn uptime(s: &mut String<32>, up: u32) {
    // A full buffer only truncates the text.
    let _ = write!(
        s,
        "Up: {}d {}h {}m",
        up / 86_400,
        up % 86_400 / 3600,
        up % 3600 / 60
    );
}

/// `HH:MM` of the local clock (UTC shifted by `tz_min`), or `None` if it is not set. The offset
/// is applied here and nowhere else: the clock itself is never shifted.
fn clock(rtc: u32, tz_min: i16) -> Option<(u8, u8)> {
    (rtc > CLOCK_MIN).then(|| {
        let local = (i64::from(rtc) + i64::from(tz_min) * 60).rem_euclid(86_400);
        // Below 24 and 60.
        ((local / 3600) as u8, (local % 3600 / 60) as u8)
    })
}

/// The zone of the displayed digits: `UTC`, `UTC+2`, `UTC-3:30`, `UTC+1245` (8 characters at most;
/// ZephCore `tz_offset_format_label`).
fn tz_label(s: &mut String<32>, tz_min: i16) {
    let a = tz_min.unsigned_abs();
    let sign = if tz_min < 0 { '-' } else { '+' };
    // A full buffer only truncates the label.
    let _ = if a == 0 {
        write!(s, "UTC")
    } else if a.is_multiple_of(60) {
        write!(s, "UTC{sign}{}", a / 60)
    } else if a / 60 < 10 {
        write!(s, "UTC{sign}{}:{:02}", a / 60, a % 60)
    } else {
        write!(s, "UTC{sign}{:02}{:02}", a / 60, a % 60)
    };
}

/// A packet count: `limit` and above shortened to `12k` / `3M`.
fn count(s: &mut String<32>, n: u32, limit: u32) {
    let _ = if n < limit {
        write!(s, "{n}")
    } else if n < 1_000_000 {
        write!(s, "{}k", n / 1000)
    } else {
        write!(s, "{}M", n / 1_000_000)
    };
}

/// A duration as `1h05m`, `3m20s` or `45s`.
fn duration(s: &mut String<32>, secs: u32) {
    let _ = if secs >= 3600 {
        write!(s, "{}h{:02}m", secs / 3600, secs % 3600 / 60)
    } else if secs >= 60 {
        write!(s, "{}m{:02}s", secs / 60, secs % 60)
    } else {
        write!(s, "{secs}s")
    };
}

fn age(s: &mut String<8>, secs: u32) {
    let _ = if secs < 60 {
        write!(s, "{secs}s")
    } else if secs < 3600 {
        write!(s, "{}m", secs / 60)
    } else if secs < 86_400 {
        write!(s, "{}h", secs / 3600)
    } else {
        write!(s, "{}d", secs / 86_400)
    };
}

/// Whole seconds shown for the find-me alert with `left_ms` left (rounded up, so the last
/// second reads 1 and 0 means over).
pub const fn find_secs(left_ms: u32) -> u32 {
    left_ms.div_ceil(1000)
}

/// Draws the full-screen find-me alert: "FIND ME", the seconds left (`None`: not shown, for a
/// panel drawn once) and "press to stop".
pub fn render_find(fb: &mut FrameBuf, secs: Option<u32>) {
    let (big, small) = if EPD { (4, 2) } else { (3, 1) };
    let centre = |fb: &mut FrameBuf, y: usize, text: &str, scale: usize| {
        let x = WIDTH.saturating_sub(text.len() * CELL_W * scale) / 2;
        fb.text(x, y, text, scale);
    };
    fb.clear();
    fb.pen(ERROR);
    centre(fb, HEIGHT / 8 + 2, "FIND ME", big);
    if let Some(secs) = secs {
        let mut s: String<16> = String::new();
        // Overflow only truncates the row.
        let _ = write!(s, "{secs} s left");
        fb.pen(WHITE);
        centre(
            fb,
            HEIGHT * 5 / 8 - 14 * (small - 1),
            &s,
            small + usize::from(EPD),
        );
    }
    fb.pen(DIM);
    centre(fb, HEIGHT - 10 * small - 4, "press to stop", small);
}

/// Draws page number `idx` of `pages` (the top bar and dots included) over a cleared buffer; a
/// pairing in progress replaces the page with the passkey.
pub fn render(fb: &mut FrameBuf, info: &Info, live: &Live, pages: &[Page], idx: usize) {
    fb.clear();
    top_bar(fb, info, live);
    dots(fb, pages.len(), idx);
    let mut s: String<32> = String::new();
    // Every `write!` below can only fail by overflowing `s`, which truncates the row.
    if let Some(pin) = live.pairing_pin {
        rowc(fb, 0, 3, "BLE Pairing", DIM);
        let _ = write!(s, "PIN: {:06}", pin % 1_000_000);
        rowc(fb, 1, 3, &s, INFO);
        rowc(fb, 2, 3, "Enter it on the phone", DIM);
        return;
    }
    if let Some(on) = live.msg_light {
        rowc(
            fb,
            0,
            1,
            if on {
                "Msg light: on"
            } else {
                "Msg light: off"
            },
            if on { OK } else { DIM },
        );
        return;
    }
    match pages.get(idx).copied().unwrap_or(Page::Messages) {
        Page::Messages => {
            let _ = write!(s, "MSG: {}", live.unread);
            rowc(fb, 0, 4, &s, if live.unread > 0 { WARN } else { WHITE });
            s.clear();
            match live.link {
                Link::None => rowc(fb, 1, 4, "Waiting for app...", WARN),
                Link::Ble => rowc(fb, 1, 4, "< Connected: BLE >", OK),
                Link::Usb => rowc(fb, 1, 4, "< Connected: USB >", OK),
            }
            if live.offgrid {
                rowc(fb, 2, 4, "Offgrid: ON", OK);
            } else {
                rowc(fb, 2, 4, "Offgrid: OFF", DIM);
            }
            uptime(&mut s, live.uptime_s);
            row(fb, 3, 4, &s);
        }
        Page::Recent => {
            if live.recent.is_empty() {
                rowc(fb, 0, 1, "(no contacts heard)", DIM);
            }
            for (i, r) in live.recent.iter().enumerate() {
                let y = CONTENT_Y + i * LINE_H;
                fb.pen(WHITE);
                fb.text(0, y, &r.name, 1);
                let mut a: String<8> = String::new();
                age(&mut a, r.age_s);
                // Heard in the last 5 minutes green, in the last hour amber, else dim.
                fb.pen(match r.age_s {
                    0..300 => OK,
                    300..3600 => WARN,
                    _ => DIM,
                });
                fb.text(WIDTH - a.len() * CELL_W, y, &a, 1);
            }
        }
        Page::Radio => {
            // The counters row only where there are counters (the companion's).
            let n = if live.has_radio_stats { 4 } else { 3 };
            let _ = write!(
                s,
                "{}.{:03} BW{}",
                live.freq_khz / 1000,
                live.freq_khz % 1000,
                live.bw_x10 / 10
            );
            if !live.bw_x10.is_multiple_of(10) {
                let _ = write!(s, ".{}", live.bw_x10 % 10);
            }
            rowc(fb, 0, n, &s, WHITE);
            s.clear();
            let _ = write!(
                s,
                "SF{} CR{} SW{:02X} P{}",
                live.sf, live.cr, live.sync_word, live.preamble
            );
            row(fb, 1, n, &s);
            s.clear();
            if live.tx_off {
                rowc(fb, 2, n, "TX off: set radio", ERROR);
            } else {
                let _ = write!(s, "TX: {}dBm", live.tx_dbm);
                rowc(fb, 2, n, &s, TX);
            }
            if live.has_radio_stats {
                s.clear();
                let _ = write!(s, "NF{} R", live.noise_floor);
                count(&mut s, live.rx, 10_000);
                let _ = s.push_str(" T");
                count(&mut s, live.tx, 10_000);
                let _ = s.push_str(" E");
                count(&mut s, live.rx_err, 10_000);
                rowc(fb, 3, n, &s, if live.rx_err > 0 { WARN } else { WHITE });
            }
        }
        Page::Traffic => {
            rowc(fb, 0, 3, "Traffic", DIM);
            let _ = s.push_str("RX:");
            count(&mut s, live.rx, 1000);
            let mut t: String<32> = String::new();
            let _ = t.push_str(" TX:");
            count(&mut t, live.tx, 1000);
            row_parts(fb, 1, 3, &[(&s, OK), (&t, TX)]);
            if live.rx_err > 0 {
                s.clear();
                let _ = s.push_str("ERR:");
                count(&mut s, live.rx_err, 1000);
                rowc(fb, 2, 3, &s, ERROR);
            }
        }
        Page::Bluetooth => {
            let (state, press, c) = if !live.ble_on {
                ("BLE: OFF", "Press to Enable", DIM)
            } else if live.ble_link {
                ("BLE: Connected", "Press to Disable", OK)
            } else {
                ("BLE: Advertising", "Press to Disable", WARN)
            };
            rowc(fb, 0, 2, state, c);
            row(fb, 1, 2, press);
        }
        Page::Advert => {
            row(fb, 0, 3, "Send Zero-Hop Advert");
            match live.advert_sent {
                Some(true) => rowc(fb, 1, 3, ">> Flood Sent! <<", OK),
                Some(false) => rowc(fb, 1, 3, ">>> Sent! <<<", OK),
                None => row(fb, 1, 3, "Press to Send"),
            }
            rowc(fb, 2, 3, "(2x Press: Flood)", DIM);
        }
        Page::Gps => gps_page(fb, &live.gps),
        Page::Buzzer => {
            let (now, next) = if live.buzzer_on {
                ("Sound", "Silent")
            } else {
                ("Silent", "Sound")
            };
            let _ = write!(s, "Alert: {now}");
            rowc(fb, 0, 2, &s, if live.buzzer_on { OK } else { DIM });
            s.clear();
            let _ = write!(s, "Press for {next}");
            row(fb, 1, 2, &s);
        }
        Page::Leds => {
            let _ = write!(s, "LEDs: {}", if live.leds_off { "off" } else { "on" });
            rowc(fb, 0, 2, &s, if live.leds_off { DIM } else { OK });
            row(
                fb,
                1,
                2,
                if live.leds_off {
                    "Press to Enable"
                } else {
                    "Press to Disable"
                },
            );
        }
        Page::MsgWake => {
            let off = live.msg_wake_off;
            let _ = write!(s, "Msg wake: {}", if off { "off" } else { "on" });
            rowc(fb, 0, 2, &s, if off { DIM } else { OK });
            row(
                fb,
                1,
                2,
                if off {
                    "Press to Enable"
                } else {
                    "Press to Disable"
                },
            );
        }
        Page::Sensors => {
            // No environment sensor is driven yet; ZephCore lists the readings, then the battery.
            if live.battery_mv > 0 || live.usb {
                rowc(fb, 0, 2, "(no sensors)", DIM);
                let _ = write!(s, "Batt: {}", battery_detail(live));
                rowc(fb, 1, 2, &s, battery_colour(live));
            } else {
                rowc(fb, 0, 1, "(no sensors)", DIM);
            }
        }
        Page::Offgrid => {
            row(fb, 0, 3, "Offgrid Mode");
            let _ = write!(s, "Status: {}", if live.offgrid { "ON" } else { "OFF" });
            rowc(fb, 1, 3, &s, if live.offgrid { OK } else { DIM });
            if live.confirm == Confirm::Offgrid {
                rowc(fb, 2, 3, "Press to confirm", WARN);
            } else if live.offgrid {
                row(fb, 2, 3, "Press to Disable");
            } else if live.offgrid_avail {
                row(fb, 2, 3, "Press to Enable");
            } else {
                rowc(fb, 2, 3, "Not on this band", DIM);
            }
        }
        Page::Dfu => {
            row(fb, 0, 2, "BLE DFU Update");
            if live.confirm == Confirm::Dfu {
                rowc(fb, 1, 2, "Press to confirm", WARN);
            } else {
                row(fb, 1, 2, "Press to Run");
            }
        }
        Page::Shutdown => {
            rowc(fb, 0, 2, "Power Off", ERROR);
            if live.confirm == Confirm::Shutdown {
                rowc(fb, 1, 2, "Press to confirm", WARN);
            } else {
                row(fb, 1, 2, "Press to Run");
            }
        }
        Page::Status => {
            rowc(fb, 0, 4, info.role, DIM);
            uptime(&mut s, live.uptime_s);
            row(fb, 1, 4, &s);
            s.clear();
            let synced = clock(live.rtc, live.tz_min);
            match synced {
                Some((h, m)) => {
                    let _ = write!(s, "T: {h:02}:{m:02} ");
                    tz_label(&mut s, live.tz_min);
                }
                None => {
                    let _ = s.push_str("T: not synced");
                }
            }
            rowc(fb, 2, 4, &s, if synced.is_some() { OK } else { WARN });
            s.clear();
            if live.battery_mv > 0 || live.usb {
                let _ = write!(s, "Batt: {}", battery_detail(live));
            }
            rowc(fb, 3, 4, &s, battery_colour(live));
        }
    }
}

/// The GPS page (ZephCore `render_gps`, mono).
fn gps_page(fb: &mut FrameBuf, g: &GpsStatus) {
    if !g.available {
        rowc(fb, 0, 1, "GPS: not available", DIM);
        return;
    }
    if !g.enabled {
        rowc(fb, 0, 3, "GPS: off", DIM);
        row(fb, 1, 3, "Press to Enable");
        return;
    }
    let mut rows: Vec<(String<32>, Color), 5> = Vec::new();
    let mut add = |c: Color, f: &dyn Fn(&mut String<32>)| {
        let mut t: String<32> = String::new();
        f(&mut t);
        let _ = rows.push((t, c));
    };
    add(OK, &|t| {
        let _ = t.push_str("GPS: on");
    });
    match g.state {
        GpsState::Acquiring => add(if g.fix { OK } else { WARN }, &|t| {
            let _ = if g.fix {
                write!(t, "Fix sat:{}", g.sats)
            } else {
                write!(t, "Searching... sat:{}", g.sats)
            };
        }),
        GpsState::Standby => {}
        GpsState::Off => {
            rowc(fb, 0, 3, "GPS: on", OK);
            rowc(fb, 1, 3, "GPS off", DIM);
            return;
        }
    }
    // The last fix, or that there was none.
    add(
        if g.last_fix_age_s.is_some() {
            WHITE
        } else {
            WARN
        },
        &|t| match g.last_fix_age_s {
            Some(a) => {
                let _ = t.push_str("Last fix: ");
                duration(t, a);
                let _ = t.push_str(" ago");
            }
            None => {
                let _ = t.push_str("No fix yet");
            }
        },
    );
    if g.state == GpsState::Standby && g.next_search_s > 0 {
        add(DIM, &|t| {
            let _ = t.push_str("Next search: ");
            duration(t, g.next_search_s);
        });
    }
    if g.lat_e6 != 0 || g.lon_e6 != 0 {
        add(WHITE, &|t| {
            degrees(t, g.lat_e6);
            let _ = t.push(' ');
            degrees(t, g.lon_e6);
        });
    }
    if g.utc >= CLOCK_MIN {
        add(OK, &|t| utc_text(t, g.utc));
    }
    let n = rows.len();
    for (i, (r, c)) in rows.iter().enumerate() {
        rowc(fb, i, n, r, *c);
    }
}

/// `-33.8547`: micro-degrees to 4 decimals.
fn degrees(s: &mut String<32>, e6: i32) {
    let a = e6.unsigned_abs();
    let _ = write!(
        s,
        "{}{}.{:04}",
        if e6 < 0 { "-" } else { "" },
        a / 1_000_000,
        a % 1_000_000 / 100
    );
}

/// `UTC 2026-11-25 22:14` from UNIX seconds.
fn utc_text(s: &mut String<32>, utc: u32) {
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let days = i64::from(utc / 86_400) + 719_468;
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let sod = utc % 86_400;
    let _ = write!(
        s,
        "UTC {y:04}-{m:02}-{d:02} {:02}:{:02}",
        sod / 3600,
        sod % 3600 / 60
    );
}

/// The battery text of the top bar: "USB" while USB power is present (the sense then reads the
/// charger rail), else the percentage, or nothing when the battery is not measured.
fn battery_short(live: &Live) -> String<8> {
    let mut s: String<8> = String::new();
    if live.usb {
        let _ = s.push_str("USB");
    } else if live.battery_mv > 0 {
        let _ = write!(s, "{}%", live.battery_pct.min(100));
    }
    s
}

/// The battery text of the pages: "USB" while USB power is present, else percentage and voltage.
fn battery_detail(live: &Live) -> String<16> {
    let mut s: String<16> = String::new();
    if live.usb {
        let _ = s.push_str("USB");
    } else {
        let _ = write!(s, "{}% ({}mV)", live.battery_pct, live.battery_mv);
    }
    s
}

/// The colour of the battery readout: the level's, or plain green for "USB".
fn battery_colour(live: &Live) -> Color {
    if live.usb {
        OK
    } else {
        theme::battery(live.battery_pct)
    }
}

/// Node name left (clipped so it never touches the right block); clock and battery right.
fn top_bar(fb: &mut FrameBuf, info: &Info, live: &Live) {
    // The clock (with its trailing space, the blank cell between the colours) and the battery.
    let mut time: String<12> = String::new();
    if let Some((h, m)) = clock(live.rtc, live.tz_min) {
        let _ = write!(time, "{h:02}:{m:02}");
        if live.time_tag != '\0' {
            let _ = time.push(live.time_tag);
        }
        let _ = time.push(' ');
    }
    let batt = battery_short(live);
    let right_w = (time.len() + batt.len()) * CELL_W;
    fb.pen(WHITE);
    fb.text(WIDTH - right_w, 0, &time, 1);
    fb.pen(battery_colour(live));
    fb.text(WIDTH - batt.len() * CELL_W, 0, &batt, 1);
    fb.pen(DIM);
    let max = (WIDTH - right_w).saturating_sub(CELL_W) / CELL_W;
    let end = info
        .name
        .char_indices()
        .nth(max)
        .map_or(info.name.len(), |(i, _)| i);
    fb.text(0, 0, &info.name[..end], 1);
}

/// Page dots: the current page a 3x3 block, the others a pixel, 10 pixels apart, and a separator.
fn dots(fb: &mut FrameBuf, total: usize, current: usize) {
    let span = total.saturating_sub(1) * 10;
    let start = WIDTH.saturating_sub(span) / 2;
    // The separator first: the dots' tiles take over its colour where they overlap.
    fb.pen(FAINT);
    fb.fill_rect(0, SEP_Y, WIDTH, 1, true);
    for i in 0..total {
        let x = start + i * 10;
        if i == current {
            fb.pen(OK);
            fb.fill_rect(x.saturating_sub(1), DOTS_Y, 3, 3, true);
        } else {
            fb.pen(DIM);
            fb.fill_rect(x, DOTS_Y + 1, 1, 1, true);
        }
    }
}

/// The next page index, wrapping.
pub fn next(idx: usize, total: usize) -> usize {
    if total == 0 { 0 } else { (idx + 1) % total }
}

/// The previous page index, wrapping.
pub fn prev(idx: usize, total: usize) -> usize {
    if total == 0 {
        0
    } else {
        (idx + total - 1) % total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_seconds_round_up() {
        assert_eq!(find_secs(0), 0);
        assert_eq!(find_secs(1), 1);
        assert_eq!(find_secs(1000), 1);
        assert_eq!(find_secs(1001), 2);
        assert_eq!(find_secs(120_000), 120);
        assert_eq!(find_secs(u32::MAX), 4_294_968);
    }

    fn pixels(fb: &FrameBuf) -> std::vec::Vec<bool> {
        (0..HEIGHT)
            .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
            .map(|(x, y)| fb.pixel(x, y))
            .collect()
    }

    #[test]
    fn find_overlay_draws_and_differs_by_seconds() {
        let mut a = FrameBuf::new();
        let mut b = FrameBuf::new();
        render_find(&mut a, Some(120));
        render_find(&mut b, Some(99));
        assert_ne!(pixels(&a), pixels(&b));
        let mut c = FrameBuf::new();
        render_find(&mut c, None);
        assert_ne!(pixels(&a), pixels(&c));
        let blank = FrameBuf::new();
        assert_ne!(pixels(&c), pixels(&blank), "text is drawn");
        // The same call twice gives the same picture, and a huge count truncates, not panics.
        let mut d = FrameBuf::new();
        render_find(&mut d, Some(120));
        assert_eq!(pixels(&a), pixels(&d));
        render_find(&mut d, Some(u32::MAX));
    }

    #[test]
    fn a_page_change_alone_forces_a_redraw() {
        let on = Frame {
            idx: 3,
            live: live(),
        };
        assert!(!needs_redraw(Some(&on), &on.clone()), "nothing changed");
        assert!(needs_redraw(
            Some(&on),
            &Frame {
                idx: 4,
                live: live()
            }
        ));
        assert!(needs_redraw(None, &on), "unknown panel");
    }

    #[test]
    fn an_armed_confirm_or_a_sent_advert_forces_a_redraw() {
        let on = Frame {
            idx: 8,
            live: live(),
        };
        for c in [Confirm::Dfu, Confirm::Shutdown] {
            let mut next = on.clone();
            next.live.confirm = c;
            assert!(needs_redraw(Some(&on), &next), "{c:?}");
        }
        let mut next = on.clone();
        next.live.advert_sent = Some(false);
        assert!(needs_redraw(Some(&on), &next));
    }

    #[test]
    fn a_buzzer_or_led_toggle_forces_a_redraw() {
        let on = Frame {
            idx: 6,
            live: live(),
        };
        let mut next = on.clone();
        next.live.buzzer_on = !next.live.buzzer_on;
        assert!(needs_redraw(Some(&on), &next));
        let mut next = on.clone();
        next.live.leds_off = !next.live.leds_off;
        assert!(needs_redraw(Some(&on), &next));
    }

    fn info() -> Info {
        Info {
            name: String::try_from("Node-Test").unwrap(),
            role: "Companion",
            board: "Heltec Mesh Node T1",
            version: "v1.19.0.1",
        }
    }

    fn live() -> Live {
        let mut recent = Vec::new();
        let _ = recent.push(RecentRow {
            name: String::try_from("Alice").unwrap(),
            age_s: 125,
        });
        let _ = recent.push(RecentRow {
            name: String::try_from("Bob-Repeater").unwrap(),
            age_s: 4000,
        });
        Live {
            battery_mv: 4120,
            battery_pct: 87,
            uptime_s: 90_060,
            rtc: 1_780_000_000,
            unread: 3,
            link: Link::Usb,
            recent,
            freq_khz: 910_525,
            bw_x10: 625,
            sf: 7,
            cr: 5,
            tx_dbm: 22,
            buzzer_on: true,
            ble_on: true,
            offgrid_avail: true,
            has_radio_stats: true,
            rx: 1234,
            tx: 56,
            noise_floor: -112,
            sync_word: 0x12,
            preamble: 16,
            time_tag: 'L',
            ..Live::default()
        }
    }

    fn lit(fb: &FrameBuf) -> usize {
        (0..80)
            .map(|y| {
                fb.row(y)
                    .unwrap()
                    .iter()
                    .map(|b| b.count_ones() as usize)
                    .sum::<usize>()
            })
            .sum()
    }

    #[test]
    fn navigation_wraps() {
        assert_eq!(next(9, 10), 0);
        assert_eq!(prev(0, 10), 9);
        assert_eq!((next(0, 0), prev(0, 0)), (0, 0));
        // The e-paper build has no Msg wake page.
        let n = if EPD { 13 } else { 14 };
        assert_eq!(pages(true, true).len(), n);
        assert_eq!(next(n - 1, n), 0);
        assert_eq!(
            pages(false, true),
            &[Page::Status, Page::Radio, Page::Shutdown]
        );
        // No buzzer: the same list without the Buzzer page, for any role.
        assert_eq!(pages(true, false).len(), n - 1);
        assert!(!pages(true, false).contains(&Page::Buzzer));
        assert!(pages(true, true).contains(&Page::Buzzer));
        assert_eq!(pages(false, false), pages(false, true));
    }

    #[test]
    fn every_page_draws_and_differs() {
        let (i, l) = (info(), live());
        let mut seen = std::vec::Vec::new();
        for idx in 0..pages(true, true).len() {
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, &l, pages(true, true), idx);
            assert!(lit(&fb) > 100, "page {idx}");
            assert!(!seen.contains(&fb), "page {idx} repeats");
            seen.push(fb);
        }
        let mut fb = FrameBuf::new();
        render(&mut fb, &i, &l, pages(false, true), 0);
        assert!(lit(&fb) > 100);
    }

    /// On the e-paper the page body is centred in the taller content area and the short
    /// rows are drawn at double size, all inside the buffer.
    #[cfg(feature = "epd")]
    #[test]
    fn epd_pages_use_the_whole_panel() {
        let size = if cfg!(feature = "epd-192x176") {
            (192, 176)
        } else {
            (200, 200)
        };
        assert_eq!((WIDTH, HEIGHT), size);
        let (i, l) = (info(), live());
        for idx in 0..pages(true, true).len() {
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, &l, pages(true, true), idx);
            // Something is lit below the top bar and in the lower half.
            assert!(
                (CONTENT_Y..HEIGHT).any(|y| fb.row(y).is_some_and(|r| r.iter().any(|&b| b != 0)))
            );
            if idx != 1 {
                assert!(
                    (HEIGHT / 2..HEIGHT)
                        .any(|y| fb.row(y).is_some_and(|r| r.iter().any(|&b| b != 0))),
                    "page {idx}"
                );
            }
        }
    }

    /// Nothing is cut or drawn over on the e-paper: the longest row and the most rows fit, with a
    /// blank gap under the separator and at the bottom, whatever the values are.
    #[cfg(feature = "epd")]
    #[test]
    fn epd_text_fits_the_panel() {
        // Every row is built in a `String<32>`, and the GPS page has the most rows (5).
        const { assert!(COLS >= 32 && 5 * LINE_H <= CONTENT_H) };
        let i = Info {
            name: String::try_from("gjpqy-a-node-with-a-long-name-31").unwrap(),
            ..info()
        };
        let mut wide = Live {
            rx: u32::MAX,
            tx: u32::MAX,
            rx_err: u32::MAX,
            noise_floor: -128,
            uptime_s: u32::MAX,
            tz_min: -570,
            freq_khz: 2_400_000,
            bw_x10: 4_067,
            sf: 12,
            cr: 8,
            tx_dbm: -9,
            preamble: 65_535,
            sync_word: 0xFF,
            battery_pct: 100,
            gps: GpsStatus {
                available: true,
                enabled: true,
                state: GpsState::Acquiring,
                sats: 99,
                last_fix_age_s: Some(u32::MAX),
                next_search_s: u32::MAX,
                fix: true,
                lat_e6: -89_999_999,
                lon_e6: -179_999_999,
                utc: 1_780_000_000,
            },
            ..live()
        };
        for state in [GpsState::Acquiring, GpsState::Standby] {
            wide.gps.state = state;
            for (l, companion) in [(live(), true), (wide.clone(), true), (wide.clone(), false)] {
                let list = pages(companion, true);
                for idx in 0..list.len() {
                    let mut fb = FrameBuf::new();
                    render(&mut fb, &i, &l, list, idx);
                    for y in (SEP_Y + 1..CONTENT_Y).chain(HEIGHT - 4..HEIGHT) {
                        assert!(fb.row(y).unwrap().iter().all(|&b| b == 0), "{idx} row {y}");
                    }
                }
            }
        }
        // The find-me screen: its two lines clear each other, the edges and the bottom.
        let mut fb = FrameBuf::new();
        render_find(&mut fb, None);
        let blank = |y: usize| fb.row(y).unwrap().iter().all(|&b| b == 0);
        assert!((HEIGHT / 2 - 20..HEIGHT / 2 + 20).all(blank) && (HEIGHT - 4..HEIGHT).all(blank));
        assert!((0..HEIGHT).all(|y| !fb.pixel(0, y) && !fb.pixel(WIDTH - 1, y)));
    }

    #[test]
    fn the_msg_light_notice_replaces_the_page_and_differs_by_state() {
        let (i, l) = (info(), live());
        let draw = |l: &Live| {
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, l, pages(true, true), 0);
            fb
        };
        let on = Live {
            msg_light: Some(true),
            ..l.clone()
        };
        let off = Live {
            msg_light: Some(false),
            ..l.clone()
        };
        assert_ne!(draw(&l), draw(&on));
        assert_ne!(draw(&on), draw(&off));
        let f = |live: &Live| Frame {
            idx: 0,
            live: live.clone(),
        };
        assert!(needs_redraw(Some(&f(&l)), &f(&on)), "showing it redraws");
        assert!(needs_redraw(Some(&f(&on)), &f(&l)), "hiding it redraws");
    }

    #[test]
    fn feedback_and_confirmations_change_the_picture() {
        let (i, l) = (info(), live());
        let draw = |l: &Live, page: Page| {
            let idx = pages(true, true).iter().position(|&p| p == page).unwrap();
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, l, pages(true, true), idx);
            fb
        };
        let sent = Live {
            advert_sent: Some(true),
            ..l.clone()
        };
        assert_ne!(draw(&l, Page::Advert), draw(&sent, Page::Advert));
        let flood = Live {
            advert_sent: Some(false),
            ..l.clone()
        };
        assert_ne!(draw(&sent, Page::Advert), draw(&flood, Page::Advert));
        for p in [Page::Dfu, Page::Shutdown] {
            let c = Live {
                confirm: if p == Page::Dfu {
                    Confirm::Dfu
                } else {
                    Confirm::Shutdown
                },
                ..l.clone()
            };
            assert_ne!(draw(&l, p), draw(&c, p));
        }
        // The other page's confirmation does not leak.
        let c = Live {
            confirm: Confirm::Dfu,
            ..l.clone()
        };
        assert_eq!(draw(&l, Page::Shutdown), draw(&c, Page::Shutdown));
        let off = Live {
            buzzer_on: false,
            leds_off: true,
            ..l.clone()
        };
        assert_ne!(draw(&l, Page::Buzzer), draw(&off, Page::Buzzer));
        assert_ne!(draw(&l, Page::Leds), draw(&off, Page::Leds));
    }

    #[test]
    fn radio_page_says_when_transmit_is_off() {
        let i = info();
        let draw = |l: &Live| {
            let mut fb = FrameBuf::new();
            let radio = pages(true, true)
                .iter()
                .position(|p| *p == Page::Radio)
                .unwrap();
            render(&mut fb, &i, l, pages(true, true), radio);
            fb
        };
        let on = live();
        let off = Live {
            tx_off: true,
            ..on.clone()
        };
        // The "TX: 22dBm" row is replaced by "TX off: set radio".
        assert_ne!(draw(&on), draw(&off));
        let mut expect = FrameBuf::new();
        let mut manual = on.clone();
        manual.tx_off = true;
        render(
            &mut expect,
            &i,
            &manual,
            pages(true, true),
            pages(true, true)
                .iter()
                .position(|p| *p == Page::Radio)
                .unwrap(),
        );
        assert_eq!(draw(&off), expect);
        // Server roles show the same page.
        let mut fb = FrameBuf::new();
        let radio = pages(false, true)
            .iter()
            .position(|p| *p == Page::Radio)
            .unwrap();
        render(&mut fb, &i, &off, pages(false, true), radio);
        let mut fb_on = FrameBuf::new();
        render(&mut fb_on, &i, &on, pages(false, true), radio);
        assert_ne!(fb, fb_on);
    }

    #[test]
    fn messages_page_shows_count_and_link() {
        let i = info();
        let draw = |l: &Live| {
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, l, pages(true, true), 0);
            fb
        };
        let base = live();
        assert_ne!(
            draw(&base),
            draw(&Live {
                unread: 4,
                ..base.clone()
            })
        );
        assert_ne!(
            draw(&base),
            draw(&Live {
                link: Link::Ble,
                ..base.clone()
            })
        );
        assert_ne!(
            draw(&base),
            draw(&Live {
                link: Link::None,
                ..base.clone()
            })
        );
        assert_ne!(
            draw(&base),
            draw(&Live {
                offgrid: true,
                ..base.clone()
            })
        );
    }

    #[test]
    fn pairing_overlay_replaces_the_page_and_pads_the_pin() {
        let (i, l) = (info(), live());
        let draw = |pin: Option<u32>, idx: usize| {
            let mut fb = FrameBuf::new();
            render(
                &mut fb,
                &i,
                &Live {
                    pairing_pin: pin,
                    ..l.clone()
                },
                pages(true, true),
                idx,
            );
            fb
        };
        assert_ne!(draw(None, 0), draw(Some(123_456), 0));
        // The overlay is the same on every page except for the dots.
        let (a, b) = (draw(Some(123_456), 0), draw(Some(123_456), 3));
        let differing = (CONTENT_Y..HEIGHT).any(|y| a.row(y) != b.row(y));
        assert!(!differing);
        assert_eq!(draw(Some(7), 0), draw(Some(1_000_007), 0));
        assert_ne!(draw(Some(7), 0), draw(Some(8), 0));
    }

    #[test]
    fn recent_page_handles_empty_and_long_ages() {
        let i = info();
        let draw = |l: &Live| {
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, l, pages(true, true), 1);
            fb
        };
        let empty = Live::default();
        assert!(lit(&draw(&empty)) > 100);
        let mut l = live();
        for age in [0, 59, 60, 3599, 3600, 86_399, 86_400, u32::MAX] {
            l.recent[0].age_s = age;
            assert!(lit(&draw(&l)) > 100);
        }
    }

    #[test]
    fn age_strings_match_zephcore_golden() {
        let a = |secs| {
            let mut s: String<8> = String::new();
            age(&mut s, secs);
            s
        };
        let golden = [
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (125, "2m"),
            (3599, "59m"),
            (3600, "1h"),
            (86_399, "23h"),
            (86_400, "1d"),
            (u32::MAX, "49710d"),
        ];
        for (secs, want) in golden {
            assert_eq!(a(secs).as_str(), want, "{secs}");
        }
    }

    #[test]
    fn recent_rows_are_name_left_and_age_right() {
        // Golden rows: each Recent line equals the name at x 0 and the age string ending at
        // the right edge, drawn on their own over a clear buffer.
        let mut l = live();
        l.recent.clear();
        for (n, age_s) in [("AS Contrab", 0), ("Bob", 125), ("0123456789ABCDE", 4000)] {
            let _ = l.recent.push(RecentRow {
                name: String::try_from(n).unwrap(),
                age_s,
            });
        }
        let fb = draw(&l, Page::Recent);
        for (i, (n, a)) in [
            ("AS Contrab", "0s"),
            ("Bob", "2m"),
            ("0123456789ABCDE", "1h"),
        ]
        .into_iter()
        .enumerate()
        {
            let y = CONTENT_Y + i * LINE_H;
            let mut want = FrameBuf::new();
            want.text(0, y, n, 1);
            want.text(WIDTH - a.len() * CELL_W, y, a, 1);
            for r in y..y + 7 {
                assert_eq!(fb.row(r), want.row(r), "row {r} of line {i}");
            }
        }
    }

    #[test]
    fn clock_is_hidden_until_set() {
        assert_eq!(clock(0, 0), None);
        assert_eq!(clock(CLOCK_MIN, 0), None);
        assert_eq!(clock(CLOCK_MIN + 1, 0), Some((0, 0)));
        assert_eq!(clock(CLOCK_MIN + 13 * 3600 + 7 * 60 + 59, 0), Some((13, 7)));
        let i = info();
        let (mut a, mut b) = (FrameBuf::new(), FrameBuf::new());
        render(&mut a, &i, &live(), pages(true, true), 0);
        render(&mut b, &i, &Live { rtc: 0, ..live() }, pages(true, true), 0);
        assert_ne!(a, b);
    }

    #[test]
    fn unknown_battery_and_long_names_do_not_overflow() {
        let mut i = info();
        i.name = String::try_from("0123456789012345678901234567890").unwrap();
        let l = Live {
            battery_mv: 0,
            ..live()
        };
        for idx in 0..pages(true, true).len() {
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, &l, pages(true, true), idx);
            render(&mut fb, &i, &l, pages(false, true), idx);
        }
    }

    fn draw(l: &Live, page: Page) -> FrameBuf {
        let idx = pages(true, true).iter().position(|&p| p == page).unwrap();
        let mut fb = FrameBuf::new();
        render(&mut fb, &info(), l, pages(true, true), idx);
        fb
    }

    #[test]
    fn every_new_live_field_forces_a_redraw() {
        type Mutate = fn(&mut Live);
        let cases: [(&str, Mutate); 14] = [
            ("ble_on", |l| l.ble_on = !l.ble_on),
            ("offgrid_avail", |l| l.offgrid_avail = !l.offgrid_avail),
            ("gps", |l| l.gps.available = !l.gps.available),
            ("has_radio_stats", |l| {
                l.has_radio_stats = !l.has_radio_stats
            }),
            ("rx", |l| l.rx += 1),
            ("tx", |l| l.tx += 1),
            ("rx_err", |l| l.rx_err += 1),
            ("noise_floor", |l| l.noise_floor -= 1),
            ("sync_word", |l| l.sync_word ^= 1),
            ("preamble", |l| l.preamble += 1),
            ("tz_min", |l| l.tz_min += 60),
            ("time_tag", |l| l.time_tag = 'A'),
            ("offgrid", |l| l.offgrid = !l.offgrid),
            ("confirm", |l| l.confirm = Confirm::Offgrid),
        ];
        let on = Frame {
            idx: 2,
            live: live(),
        };
        for (name, f) in cases {
            let mut next = on.clone();
            f(&mut next.live);
            assert!(needs_redraw(Some(&on), &next), "{name}");
        }
    }

    #[test]
    fn local_clock_applies_the_zone_and_wraps_the_day() {
        let t = CLOCK_MIN + 10 * 3600 + 30 * 60; // 10:30 UTC on some day
        assert_eq!(clock(t, 0), Some((10, 30)));
        assert_eq!(clock(t, 120), Some((12, 30)));
        assert_eq!(clock(t, -330), Some((5, 0)));
        assert_eq!(clock(t, 5 * 60 + 45), Some((16, 15)));
        // Across midnight both ways.
        let late = CLOCK_MIN + 23 * 3600 + 30 * 60;
        assert_eq!(clock(late, 120), Some((1, 30)));
        let early = CLOCK_MIN + 3600 + 5;
        assert_eq!(clock(early, -120), Some((23, 0)));
        // An unset clock stays unset whatever the zone.
        assert_eq!(clock(0, 600), None);
        assert_eq!(clock(CLOCK_MIN, 600), None);
        // The extreme zones (UTC-12, UTC+14) stay in range.
        assert!(clock(u32::MAX, 14 * 60).is_some());
        assert!(clock(CLOCK_MIN + 1, -12 * 60).is_some());
    }

    #[test]
    fn zone_labels_match_zephcore() {
        let label = |m: i16| {
            let mut s: String<32> = String::new();
            tz_label(&mut s, m);
            s
        };
        assert_eq!(label(0), "UTC");
        assert_eq!(label(120), "UTC+2");
        assert_eq!(label(-180), "UTC-3");
        assert_eq!(label(-210), "UTC-3:30");
        assert_eq!(label(345), "UTC+5:45");
        assert_eq!(label(765), "UTC+1245");
        assert_eq!(label(840), "UTC+14");
        assert!(label(765).len() <= 8);
    }

    #[test]
    fn counts_and_durations_are_compact() {
        let c = |n: u32, lim: u32| {
            let mut s: String<32> = String::new();
            count(&mut s, n, lim);
            s
        };
        assert_eq!(c(0, 1000), "0");
        assert_eq!(c(999, 1000), "999");
        assert_eq!(c(1000, 1000), "1k");
        assert_eq!(c(999_999, 1000), "999k");
        assert_eq!(c(1_000_000, 1000), "1M");
        assert_eq!(c(u32::MAX, 1000), "4294M");
        assert_eq!(c(9_999, 10_000), "9999");
        assert_eq!(c(10_000, 10_000), "10k");
        let d = |n: u32| {
            let mut s: String<32> = String::new();
            duration(&mut s, n);
            s
        };
        assert_eq!(d(0), "0s");
        assert_eq!(d(59), "59s");
        assert_eq!(d(60), "1m00s");
        assert_eq!(d(3599), "59m59s");
        assert_eq!(d(3600), "1h00m");
        assert_eq!(d(u32::MAX), "1193046h28m");
    }

    #[test]
    fn top_bar_shows_the_zone_time_and_source_tag() {
        let base = live();
        let tagged = |t: char, tz: i16| {
            let mut fb = FrameBuf::new();
            let l = Live {
                time_tag: t,
                tz_min: tz,
                ..base.clone()
            };
            render(&mut fb, &info(), &l, pages(true, true), 0);
            fb
        };
        assert_ne!(tagged('L', 0), tagged('A', 0));
        assert_ne!(tagged('A', 0), tagged('M', 0));
        assert_ne!(tagged('M', 0), tagged('G', 0));
        assert_ne!(tagged('L', 0), tagged('\0', 0), "no tag, no letter");
        assert_ne!(tagged('L', 0), tagged('L', 120));
    }

    #[test]
    fn status_page_names_the_zone() {
        let i = info();
        let draw_status = |tz: i16| {
            let l = Live {
                tz_min: tz,
                ..live()
            };
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, &l, pages(false, true), 0);
            fb
        };
        assert_ne!(draw_status(0), draw_status(-210));
        assert_eq!(draw_status(0), draw_status(0));
    }

    #[test]
    fn traffic_page_shows_counts_and_errors_only_when_there_are_some() {
        let base = Live {
            rx_err: 0,
            ..live()
        };
        let d = |f: &dyn Fn(&mut Live)| {
            let mut l = base.clone();
            f(&mut l);
            draw(&l, Page::Traffic)
        };
        assert!(lit(&d(&|_| {})) > 100);
        assert_ne!(d(&|_| {}), d(&|l| l.rx = 2000));
        assert_ne!(d(&|_| {}), d(&|l| l.tx += 1));
        assert_ne!(d(&|_| {}), d(&|l| l.rx_err = 1), "an ERR row appears");
        assert_ne!(d(&|l| l.rx_err = 1), d(&|l| l.rx_err = 2));
        // 999 -> 1000 changes the text (1k); 1000 -> 1999 does not (both 1k).
        assert_ne!(d(&|l| l.rx = 999), d(&|l| l.rx = 1000));
        assert_eq!(d(&|l| l.rx = 1000), d(&|l| l.rx = 1999));
        // The radio page's state does not leak in.
        assert_eq!(d(&|_| {}), d(&|l| l.noise_floor = -90));
    }

    #[test]
    fn radio_page_extras_each_change_the_picture() {
        let base = live();
        let d = |f: &dyn Fn(&mut Live)| {
            let mut l = base.clone();
            f(&mut l);
            draw(&l, Page::Radio)
        };
        let plain = d(&|_| {});
        assert_ne!(plain, d(&|l| l.sync_word = 0x34));
        assert_ne!(plain, d(&|l| l.preamble = 32));
        assert_ne!(plain, d(&|l| l.noise_floor = -90));
        assert_ne!(plain, d(&|l| l.rx = 1));
        assert_ne!(plain, d(&|l| l.tx = 1));
        assert_ne!(plain, d(&|l| l.rx_err = 1));
        // Without counters (a server role) the fourth row goes and the others re-centre.
        let none = d(&|l| l.has_radio_stats = false);
        assert_ne!(plain, none);
        assert!(lit(&none) > 100);
        assert_eq!(
            none,
            d(&|l| {
                l.has_radio_stats = false;
                l.rx = 77;
                l.noise_floor = 0;
            }),
            "counters are not drawn when invalid"
        );
        // The longest realistic row still fits the columns.
        let mut s: String<32> = String::new();
        let _ = write!(s, "NF-120 R");
        count(&mut s, 9_999, 10_000);
        let _ = s.push_str(" T");
        count(&mut s, 9_999, 10_000);
        let _ = s.push_str(" E");
        count(&mut s, 9_999, 10_000);
        assert!(s.len() <= COLS, "{s}");
    }

    #[test]
    fn bluetooth_page_has_three_states() {
        let base = live();
        let off = Live {
            ble_on: false,
            ..base.clone()
        };
        let adv = Live {
            ble_link: false,
            ..base.clone()
        };
        let conn = Live {
            ble_link: true,
            ..base.clone()
        };
        let (a, b, c) = (
            draw(&off, Page::Bluetooth),
            draw(&adv, Page::Bluetooth),
            draw(&conn, Page::Bluetooth),
        );
        assert!(a != b && b != c && a != c);
        // Off wins over a stale link flag.
        let off_linked = Live {
            ble_link: true,
            ..off.clone()
        };
        assert_eq!(a, draw(&off_linked, Page::Bluetooth));
    }

    #[test]
    fn sensors_page_says_none_and_shows_the_battery() {
        let base = live();
        let a = draw(&base, Page::Sensors);
        assert!(lit(&a) > 100);
        assert_ne!(
            a,
            draw(
                &Live {
                    battery_pct: 12,
                    battery_mv: 3500,
                    ..base.clone()
                },
                Page::Sensors
            )
        );
        let nobatt = Live {
            battery_mv: 0,
            ..base
        };
        assert_ne!(a, draw(&nobatt, Page::Sensors));
        assert!(lit(&draw(&nobatt, Page::Sensors)) > 100);
    }

    #[test]
    fn offgrid_page_states() {
        let base = live();
        let st = |offgrid: bool, avail: bool, confirm: Confirm| {
            draw(
                &Live {
                    offgrid,
                    offgrid_avail: avail,
                    confirm,
                    ..base.clone()
                },
                Page::Offgrid,
            )
        };
        let off = st(false, true, Confirm::None);
        let on = st(true, true, Confirm::None);
        let no_band = st(false, false, Confirm::None);
        let arm = st(false, true, Confirm::Offgrid);
        let arm_on = st(true, true, Confirm::Offgrid);
        let pics = [&off, &on, &no_band, &arm, &arm_on];
        for (i, a) in pics.iter().enumerate() {
            for b in &pics[i + 1..] {
                assert_ne!(a, b);
            }
        }
        // Being on stays switchable off even where no off-grid frequency exists.
        assert_eq!(st(true, false, Confirm::None), on);
        // Another page's confirmation does not leak.
        assert_eq!(st(false, true, Confirm::Dfu), off);
        assert_eq!(st(false, true, Confirm::Shutdown), off);
    }

    #[test]
    fn gps_page_states() {
        let base = live();
        let g = |gps: GpsStatus| {
            draw(
                &Live {
                    gps,
                    ..base.clone()
                },
                Page::Gps,
            )
        };
        let none = g(GpsStatus::default());
        let off = g(GpsStatus {
            available: true,
            ..GpsStatus::default()
        });
        let idle = g(GpsStatus {
            available: true,
            enabled: true,
            ..GpsStatus::default()
        });
        let search = GpsStatus {
            available: true,
            enabled: true,
            state: GpsState::Acquiring,
            sats: 3,
            ..GpsStatus::default()
        };
        let searching = g(search);
        let searching_fix = g(GpsStatus {
            last_fix_age_s: Some(125),
            ..search
        });
        let standby = GpsStatus {
            state: GpsState::Standby,
            ..search
        };
        let standby_none = g(standby);
        let standby_fix = g(GpsStatus {
            last_fix_age_s: Some(3700),
            ..standby
        });
        let standby_next = g(GpsStatus {
            last_fix_age_s: Some(3700),
            next_search_s: 90,
            ..standby
        });
        let pics = [
            &none,
            &off,
            &idle,
            &searching,
            &searching_fix,
            &standby_none,
            &standby_fix,
            &standby_next,
        ];
        for (i, a) in pics.iter().enumerate() {
            assert!(lit(a) > 100, "{i}");
            for (j, b) in pics.iter().enumerate().skip(i + 1) {
                assert_ne!(a, b, "{i} vs {j}");
            }
        }
        assert_ne!(searching, g(GpsStatus { sats: 4, ..search }));
        // A receiver that is not there draws the same whatever else the struct says.
        assert_eq!(
            none,
            g(GpsStatus {
                enabled: true,
                sats: 9,
                ..GpsStatus::default()
            })
        );
    }

    #[test]
    fn gps_page_shows_fix_position_and_utc() {
        let base = live();
        let g = |gps: GpsStatus| {
            draw(
                &Live {
                    gps,
                    ..base.clone()
                },
                Page::Gps,
            )
        };
        let search = GpsStatus {
            available: true,
            enabled: true,
            state: GpsState::Acquiring,
            sats: 7,
            ..GpsStatus::default()
        };
        let fixed = GpsStatus {
            fix: true,
            lat_e6: -33_854_700,
            lon_e6: 151_209_300,
            utc: 1_795_000_000,
            ..search
        };
        let plain = g(search);
        let with_fix = g(fixed);
        assert_ne!(plain, with_fix);
        // Each of position, UTC and the fix flag changes the picture.
        assert_ne!(
            with_fix,
            g(GpsStatus {
                fix: false,
                ..fixed
            })
        );
        assert_ne!(
            with_fix,
            g(GpsStatus {
                lat_e6: 0,
                lon_e6: 0,
                ..fixed
            })
        );
        assert_ne!(with_fix, g(GpsStatus { utc: 0, ..fixed }));
        assert_ne!(
            with_fix,
            g(GpsStatus {
                utc: fixed.utc + 60,
                ..fixed
            })
        );
        // The longest page (standby: last fix, next search, position, UTC) still draws.
        let standby = g(GpsStatus {
            state: GpsState::Standby,
            last_fix_age_s: Some(3700),
            next_search_s: 90,
            ..fixed
        });
        assert!(lit(&standby) > lit(&plain));
    }

    #[test]
    fn gps_text_helpers() {
        let mut s: String<32> = String::new();
        degrees(&mut s, -33_854_700);
        assert_eq!(s, "-33.8547");
        s.clear();
        degrees(&mut s, 151_209_300);
        assert_eq!(s, "151.2093");
        s.clear();
        degrees(&mut s, -5_000);
        assert_eq!(s, "-0.0050");
        s.clear();
        utc_text(&mut s, 1_735_689_600);
        assert_eq!(s, "UTC 2025-01-01 00:00");
        s.clear();
        utc_text(&mut s, 1_772_323_199);
        assert_eq!(s, "UTC 2026-02-28 23:59");
        s.clear();
        // The leap day.
        utc_text(&mut s, 1_835_440_440);
        assert_eq!(s, "UTC 2028-02-29 12:34");
    }

    #[test]
    fn gps_status_from_the_task_state() {
        let st = em_app::gps::GpsState {
            on: true,
            fix: true,
            sats: 8,
            lat_e6: -33_854_667,
            lon_e6: 151_209_345,
            alt_cm: 100,
            utc: 1_795_000_059,
        };
        let s = gps_status_from(true, &st, GpsState::Acquiring, Some(12), 0);
        assert_eq!(
            s,
            GpsStatus {
                available: true,
                enabled: true,
                state: GpsState::Acquiring,
                sats: 8,
                last_fix_age_s: Some(12),
                next_search_s: 0,
                fix: true,
                lat_e6: -33_854_600,
                lon_e6: 151_209_300,
                utc: 1_795_000_020,
            }
        );
        // Jitter below the page's resolution is the same frame (no redraw).
        let jitter = em_app::gps::GpsState {
            lat_e6: -33_854_650,
            utc: 1_795_000_025,
            ..st
        };
        assert_eq!(
            gps_status_from(true, &jitter, GpsState::Acquiring, Some(12), 0),
            s
        );
        let frame = |gps| Frame {
            idx: 6,
            live: Live { gps, ..live() },
        };
        assert!(!needs_redraw(Some(&frame(s)), &frame(s)));
        // A state change redraws: fix lost, sats, switched off.
        for next in [
            em_app::gps::GpsState { fix: false, ..st },
            em_app::gps::GpsState { sats: 9, ..st },
            em_app::gps::GpsState { on: false, ..st },
        ] {
            let n = gps_status_from(true, &next, GpsState::Acquiring, Some(12), 0);
            assert!(needs_redraw(Some(&frame(s)), &frame(n)), "{next:?}");
        }
        // Switched off: the duty state is Off whatever the task last said, and no fix shows.
        let off = gps_status_from(
            true,
            &em_app::gps::GpsState { on: false, ..st },
            GpsState::Standby,
            None,
            0,
        );
        assert_eq!(
            (off.enabled, off.state, off.fix),
            (false, GpsState::Off, false)
        );
        // No receiver: the empty status.
        assert_eq!(
            gps_status_from(false, &st, GpsState::Acquiring, Some(1), 5),
            GpsStatus::default()
        );
    }

    #[test]
    fn no_gps_reports_no_receiver_and_ignores_the_switch() {
        let g = NoGps;
        assert_eq!(g.status(), GpsStatus::default());
        assert!(!g.status().available);
        g.set_enabled(true);
        assert!(!g.status().enabled);
    }

    #[test]
    fn new_pages_sit_where_zephcore_puts_them() {
        let p = pages(true, true);
        let at = |x: Page| p.iter().position(|&q| q == x).unwrap();
        assert_eq!(at(Page::Traffic), at(Page::Radio) + 1);
        assert_eq!(at(Page::Bluetooth), at(Page::Traffic) + 1);
        // Msg wake, this port's page, follows the LEDs on a TFT.
        assert_eq!(at(Page::Sensors), at(Page::Leds) + if EPD { 1 } else { 2 });
        assert_eq!(at(Page::Offgrid), at(Page::Sensors) + 1);
        assert_eq!(at(Page::Dfu), at(Page::Offgrid) + 1);
        // Servers keep their three pages.
        assert!(!pages(false, true).contains(&Page::Offgrid));
    }

    #[cfg(not(feature = "epd"))]
    #[test]
    fn msg_wake_page_is_on_tft_companions_only_and_shows_both_states() {
        for buzzer in [false, true] {
            let p = pages(true, buzzer);
            let at = |x: Page| p.iter().position(|&q| q == x).unwrap();
            assert_eq!(at(Page::MsgWake), at(Page::Leds) + 1);
        }
        assert!(!pages(false, true).contains(&Page::MsgWake));
        let on = live();
        let off = Live {
            msg_wake_off: true,
            ..live()
        };
        assert!(draw(&on, Page::MsgWake) != draw(&off, Page::MsgWake));
        // The longest row fits the screen.
        assert!("Press to Disable".len() <= COLS);
    }

    #[cfg(feature = "epd")]
    #[test]
    fn the_e_paper_has_no_msg_wake_page() {
        for (companion, buzzer) in [(true, true), (true, false), (false, false)] {
            assert!(!pages(companion, buzzer).contains(&Page::MsgWake));
        }
    }

    // Colour: the attribute tiles exist on the TFT build only.
    #[cfg(not(feature = "epd"))]
    mod colour {
        use super::*;
        use crate::pure::theme::BLACK;

        /// The foreground colours of the lit pixels in rows `y0..y1` and columns `x0..x1`, sorted.
        fn colours(
            fb: &FrameBuf,
            y0: usize,
            y1: usize,
            x0: usize,
            x1: usize,
        ) -> std::vec::Vec<Color> {
            let mut c = std::vec::Vec::new();
            for y in y0..y1 {
                for x in x0..x1 {
                    if fb.pixel(x, y) {
                        c.push(fb.attr_row(y).unwrap()[x / 4] >> 4);
                    }
                }
            }
            c.sort_unstable();
            c.dedup();
            c
        }

        fn content(fb: &FrameBuf) -> std::vec::Vec<Color> {
            colours(fb, CONTENT_Y, HEIGHT, 0, WIDTH)
        }

        #[test]
        fn usb_power_replaces_the_battery_readout() {
            let mut l = live();
            assert_eq!(battery_short(&l).as_str(), "87%");
            assert_eq!(battery_detail(&l).as_str(), "87% (4120mV)");
            l.usb = true;
            assert_eq!(battery_short(&l).as_str(), "USB");
            assert_eq!(battery_detail(&l).as_str(), "USB");
            // Even a low level or an unmeasured battery shows "USB", in green.
            l.battery_pct = 5;
            assert_eq!(battery_colour(&l), OK);
            l.battery_mv = 0;
            assert_eq!(battery_short(&l).as_str(), "USB");
            l.usb = false;
            assert_eq!(battery_short(&l).as_str(), "");
        }

        #[test]
        fn usb_power_changes_the_picture() {
            let l = live();
            let usb = Live {
                usb: true,
                ..live()
            };
            for page in [Page::Messages, Page::Sensors] {
                assert_ne!(draw(&l, page), draw(&usb, page), "{page:?}");
            }
            let unmeasured = Live {
                battery_mv: 0,
                usb: true,
                ..live()
            };
            assert!(lit(&draw(&unmeasured, Page::Sensors)) > 100);
        }

        #[test]
        fn top_bar_name_is_dim_and_the_battery_follows_its_level() {
            for (pct, want) in [(87, OK), (30, WARN), (15, ERROR), (0, ERROR)] {
                let mut l = live();
                l.battery_pct = pct;
                let fb = draw(&l, Page::Messages);
                assert_eq!(colours(&fb, 0, 8, 0, 54), [DIM]);
                // The last three cells are the percentage, e.g. " 87%" (the clock is white).
                let right = colours(&fb, 0, 8, WIDTH - 4 * 6, WIDTH);
                assert!(right.contains(&want), "{pct}: {right:?}");
                let clock = colours(&fb, 0, 8, WIDTH - 11 * 6, WIDTH - 5 * 6);
                assert_eq!(clock, [WHITE]);
            }
        }

        #[test]
        fn dots_and_separator_use_the_theme() {
            let fb = draw(&live(), Page::Messages);
            // Dot spacing 10, 14 pages: the first page'"'"'s block is centred at 160/2 - 65.
            let first = (WIDTH - 13 * 10) / 2;
            assert_eq!(colours(&fb, DOTS_Y, DOTS_Y + 3, first - 1, first + 2), [OK]);
            assert_eq!(
                colours(&fb, DOTS_Y, DOTS_Y + 3, first + 8, first + 12),
                [DIM]
            );
            assert_eq!(colours(&fb, SEP_Y, SEP_Y + 1, 0, WIDTH), [FAINT]);
            // The bar, dots and rule never share a tile row with the content.
            const { assert!(SEP_Y / 4 < CONTENT_Y / 4) };
        }

        #[test]
        fn every_page_is_coloured_and_never_black_on_black() {
            let n = pages(true, true).len();
            for idx in 0..n {
                let mut fb = FrameBuf::new();
                render(&mut fb, &info(), &live(), pages(true, true), idx);
                let c = content(&fb);
                assert!(!c.is_empty() && !c.contains(&BLACK), "page {idx}: {c:?}");
            }
        }

        #[test]
        fn warnings_are_red_or_amber_and_ok_states_green() {
            // TX off is a red warning, an armed TX shows in the TX colour.
            let mut l = live();
            l.tx_off = true;
            assert!(content(&draw(&l, Page::Radio)).contains(&ERROR));
            assert!(content(&draw(&live(), Page::Radio)).contains(&TX));
            // No app: amber; connected: green.
            let mut l = live();
            l.link = Link::None;
            assert!(content(&draw(&l, Page::Messages)).contains(&WARN));
            assert!(content(&draw(&live(), Page::Messages)).contains(&OK));
            // Errors in the traffic page: red row only when there are some.
            assert!(!content(&draw(&live(), Page::Traffic)).contains(&ERROR));
            let mut l = live();
            l.rx_err = 4;
            assert!(content(&draw(&l, Page::Traffic)).contains(&ERROR));
            // Shutdown title red; its confirmation amber.
            assert!(content(&draw(&live(), Page::Shutdown)).contains(&ERROR));
            let mut l = live();
            l.confirm = Confirm::Shutdown;
            assert!(content(&draw(&l, Page::Shutdown)).contains(&WARN));
        }

        #[test]
        fn traffic_counts_are_green_and_orange_side_by_side() {
            let fb = draw(&live(), Page::Traffic);
            // The RX/TX row is the middle of three rows.
            let top = CONTENT_Y + (CONTENT_H - 3 * LINE_H) / 2 + LINE_H;
            assert_eq!(colours(&fb, top, top + 8, 0, WIDTH), [OK, TX]);
        }

        #[test]
        fn recent_ages_fade_from_green_to_dim() {
            let mut l = live();
            l.recent.clear();
            for age_s in [10, 299, 300, 3599, 3600] {
                let _ = l.recent.push(RecentRow {
                    name: String::try_from("n").unwrap(),
                    age_s,
                });
            }
            // Only four rows are kept.
            let mut l = l;
            l.recent.truncate(4);
            let fb = draw(&l, Page::Recent);
            let age = |i: usize| {
                let y = CONTENT_Y + i * LINE_H;
                colours(&fb, y, y + 8, WIDTH - 5 * 6, WIDTH)
            };
            assert_eq!(
                (age(0), age(1), age(2), age(3)),
                (
                    std::vec![OK],
                    std::vec![OK],
                    std::vec![WARN],
                    std::vec![WARN]
                )
            );
            assert_eq!(colours(&fb, CONTENT_Y, CONTENT_Y + 8, 0, 12), [WHITE]);
        }

        #[test]
        fn status_clock_is_amber_until_synced() {
            let i = Info {
                role: "Repeater",
                ..info()
            };
            let ps = pages(false, false);
            let row2 = CONTENT_Y + (CONTENT_H - 4 * LINE_H) / 2 + 2 * LINE_H;
            let mut fb = FrameBuf::new();
            render(&mut fb, &i, &live(), ps, 0);
            assert_eq!(colours(&fb, row2, row2 + 8, 0, WIDTH), [OK]);
            let mut l = live();
            l.rtc = 0;
            render(&mut fb, &i, &l, ps, 0);
            assert_eq!(colours(&fb, row2, row2 + 8, 0, WIDTH), [WARN]);
        }
    }
}
