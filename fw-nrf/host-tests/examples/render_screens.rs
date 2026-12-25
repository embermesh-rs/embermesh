//! Host-side screen simulator for the nRF52 small-display UIs.
//!
//! Renders every screen of the board's UI with the firmware's own drawing code (`src/pure`) and
//! writes each as `<board>-<screen>.png` at 1x and `<board>-<screen>@4x.png` (nearest neighbour,
//! so pixels stay crisp). Without the `epd` feature the board is the Heltec Mesh Node T1 (160x80
//! colour TFT, also the Heltec T096's UI), prefix `t1-`; with it, the LilyGo T-Echo (200x200
//! e-paper, black ink on white), prefix `techo-` (also the ThinkNode M1's UI); with
//! `epd-192x176`, the LilyGo T-Echo Lite (192x176 e-paper), prefix `techo-lite-`.
//!
//! ```text
//! cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
//!     --example render_screens -- <out-dir>
//! cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
//!     --features epd --example render_screens -- <out-dir>
//! cargo run --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu \
//!     --features epd-192x176 --example render_screens -- <out-dir>
//! ```
//!
//! The output is deterministic: all data is fixed, there is no clock and no randomness.

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;
use std::process::ExitCode;

use fw_nrf_host_tests::pure::logo_art;
use fw_nrf_host_tests::pure::mono::{FrameBuf, HEIGHT, RGB_ROW_BYTES, WIDTH, expand_row_attr};
use fw_nrf_host_tests::pure::splash;
use fw_nrf_host_tests::pure::theme::{self, PALETTE};
use fw_nrf_host_tests::pure::ui::{
    self, Confirm, GpsState, GpsStatus, Info, Link, Live, Page, RecentRow,
};
use heapless::String as HString;

/// The e-paper build (T-Echo, T-Echo Lite); otherwise the T1's colour TFT.
const EPD: bool = cfg!(feature = "epd");
/// File name prefix of the board.
const BOARD: &str = if cfg!(feature = "epd-192x176") {
    "techo-lite"
} else if EPD {
    "techo"
} else {
    "t1"
};
/// Enlargement of the second file of each screen.
const BIG: usize = 4;

/// Node name shown on every screen.
const NODE_NAME: &str = "Ember-Node-01";
/// Firmware version shown on the splash.
const VERSION: &str = "v1.19.0.1";
/// A fixed clock: 2026-11-25 22:14 UTC.
const RTC: u32 = 1_795_644_840;

/// What a screen is drawn from.
enum Screen {
    /// The boot splash.
    Splash,
    /// The find-me alert, with the seconds left (the TFT counts down, the e-paper draws it once).
    Find(Option<u32>),
    /// The DFU / power-off notice (`display::notice`).
    Notice(&'static str),
    /// The low-battery screen (`display::low_battery_notice`).
    LowBattery,
    /// A page of a page list.
    Page {
        /// Role label.
        role: &'static str,
        /// The node's page list.
        list: &'static [Page],
        /// Index into `list`.
        idx: usize,
        /// The values shown.
        live: Box<Live>,
    },
}

fn page_name(p: Page) -> &'static str {
    match p {
        Page::Messages => "messages",
        Page::Recent => "recent",
        Page::Radio => "radio",
        Page::Traffic => "traffic",
        Page::Bluetooth => "bluetooth",
        Page::Advert => "advert",
        Page::Gps => "gps",
        Page::Buzzer => "buzzer",
        Page::Leds => "leds",
        Page::MsgWake => "msg-wake",
        Page::Sensors => "sensors",
        Page::Offgrid => "offgrid",
        Page::Dfu => "dfu",
        Page::Shutdown => "shutdown",
        Page::Status => "status",
    }
}

fn recent(rows: &[(&str, u32)]) -> heapless::Vec<RecentRow, 4> {
    rows.iter()
        .map(|&(n, age_s)| RecentRow {
            name: HString::try_from(n).expect("fake contact name fits 16 bytes"),
            age_s,
        })
        .collect()
}

/// A healthy companion on a charged battery.
fn companion_live() -> Live {
    Live {
        battery_mv: 3_920,
        battery_pct: 72,
        usb: false,
        uptime_s: 3 * 3600 + 42 * 60,
        rtc: RTC,
        unread: 0,
        link: Link::Ble,
        offgrid: false,
        recent: recent(&[
            ("Node-Alpha", 20),
            ("Repeater-North", 240),
            ("Room-Server-1", 2_700),
            ("Sensor-Garden", 90_000),
        ]),
        freq_khz: 910_525,
        bw_x10: 625,
        sf: 7,
        cr: 5,
        tx_dbm: 20,
        ble_link: true,
        pairing_pin: None,
        buzzer_on: true,
        leds_off: false,
        msg_wake_off: false,
        advert_sent: None,
        msg_light: None,
        confirm: Confirm::None,
        tx_off: false,
        ble_on: true,
        offgrid_avail: true,
        gps: GpsStatus::default(),
        has_radio_stats: true,
        rx: 1_284,
        tx: 96,
        rx_err: 0,
        noise_floor: -112,
        sync_word: 0x12,
        preamble: 16,
        tz_min: 0,
        time_tag: 'A',
    }
}

/// A repeater or room server: no app, no radio counters.
fn server_live() -> Live {
    Live {
        link: Link::None,
        ble_link: false,
        ble_on: false,
        has_radio_stats: false,
        recent: heapless::Vec::new(),
        ..companion_live()
    }
}

fn gps(f: impl FnOnce(&mut GpsStatus)) -> GpsStatus {
    let mut g = GpsStatus {
        available: true,
        enabled: true,
        state: GpsState::Acquiring,
        sats: 7,
        last_fix_age_s: Some(95),
        next_search_s: 0,
        fix: true,
        // A fixed point in the open ocean.
        lat_e6: 12_345_600,
        lon_e6: -45_678_900,
        utc: RTC,
    };
    f(&mut g);
    g
}

/// Every screen of the board, in a stable order, as `(file stem, screen)`.
fn screens() -> Vec<(String, Screen)> {
    let mut out: Vec<(String, Screen)> = Vec::new();
    let mut add = |name: String, screen: Screen| out.push((format!("{BOARD}-{name}"), screen));

    add("splash".into(), Screen::Splash);
    add(
        "find".into(),
        Screen::Find(if EPD { None } else { Some(24) }),
    );
    add("notice-dfu".into(), Screen::Notice("BLE DFU..."));
    add("notice-poweroff".into(), Screen::Notice("Powering off..."));
    add("low-battery".into(), Screen::LowBattery);

    // Every page of both companion lists, then of the server list.
    for (tag, buzzer) in [("buzzer", true), ("nobuzzer", false)] {
        for (i, &p) in ui::pages(true, buzzer).iter().enumerate() {
            let mut live = companion_live();
            if p == Page::Gps {
                live.gps = gps(|_| {});
            }
            add(
                format!("companion-{tag}-{:02}-{}", i + 1, page_name(p)),
                Screen::Page {
                    role: "Companion",
                    list: ui::pages(true, buzzer),
                    idx: i,
                    live: Box::new(live),
                },
            );
        }
    }
    for (i, &p) in ui::pages(false, false).iter().enumerate() {
        add(
            format!("server-{:02}-{}", i + 1, page_name(p)),
            Screen::Page {
                role: "Repeater",
                list: ui::pages(false, false),
                idx: i,
                live: Box::new(server_live()),
            },
        );
    }

    // States of single pages. The page list is the companion's, with the buzzer.
    let list = ui::pages(true, true);
    let mut state = |name: &str, p: Page, tweak: &dyn Fn(&mut Live)| {
        let mut live = companion_live();
        tweak(&mut live);
        let idx = list.iter().position(|&q| q == p).expect("page in list");
        add(
            format!("state-{name}"),
            Screen::Page {
                role: "Companion",
                list,
                idx,
                live: Box::new(live),
            },
        );
    };
    state("pairing-pin", Page::Messages, &|l| {
        l.pairing_pin = Some(123_456);
    });
    state("msg-light-on", Page::Leds, &|l| l.msg_light = Some(true));
    state("msg-light-off", Page::Leds, &|l| l.msg_light = Some(false));
    state("messages-unread", Page::Messages, &|l| {
        l.unread = 3;
        l.link = Link::None;
        l.ble_link = false;
    });
    state("messages-usb", Page::Messages, &|l| l.link = Link::Usb);
    state("messages-offgrid", Page::Messages, &|l| l.offgrid = true);
    state("recent-empty", Page::Recent, &|l| l.recent.clear());
    state("advert-sent", Page::Advert, &|l| {
        l.advert_sent = Some(false);
    });
    state("advert-flood-sent", Page::Advert, &|l| {
        l.advert_sent = Some(true);
    });
    state("bluetooth-off", Page::Bluetooth, &|l| {
        l.ble_on = false;
        l.ble_link = false;
    });
    state("bluetooth-advertising", Page::Bluetooth, &|l| {
        l.ble_link = false;
    });
    state("buzzer-silent", Page::Buzzer, &|l| l.buzzer_on = false);
    state("leds-off", Page::Leds, &|l| l.leds_off = true);
    // The e-paper has no Msg wake page.
    if !EPD {
        state("msg-wake-off", Page::MsgWake, &|l| l.msg_wake_off = true);
    }
    state("radio-tx-off", Page::Radio, &|l| l.tx_off = true);
    state("radio-errors", Page::Radio, &|l| l.rx_err = 14);
    state("traffic-errors", Page::Traffic, &|l| l.rx_err = 14);
    state("offgrid-on", Page::Offgrid, &|l| l.offgrid = true);
    state("offgrid-unavailable", Page::Offgrid, &|l| {
        l.offgrid_avail = false;
    });
    state("confirm-offgrid", Page::Offgrid, &|l| {
        l.confirm = Confirm::Offgrid;
    });
    state("confirm-dfu", Page::Dfu, &|l| l.confirm = Confirm::Dfu);
    state("confirm-shutdown", Page::Shutdown, &|l| {
        l.confirm = Confirm::Shutdown;
    });
    state("gps-unavailable", Page::Gps, &|_| {});
    state("gps-off", Page::Gps, &|l| {
        l.gps = gps(|g| {
            g.enabled = false;
            g.state = GpsState::Off;
        });
    });
    state("gps-searching", Page::Gps, &|l| {
        l.gps = gps(|g| {
            g.fix = false;
            g.sats = 2;
            g.last_fix_age_s = None;
            g.lat_e6 = 0;
            g.lon_e6 = 0;
            g.utc = 0;
        });
    });
    state("gps-fix", Page::Gps, &|l| l.gps = gps(|_| {}));
    state("gps-standby", Page::Gps, &|l| {
        l.gps = gps(|g| {
            g.state = GpsState::Standby;
            g.last_fix_age_s = Some(1_260);
            g.next_search_s = 2_400;
        });
    });
    state("sensors-usb", Page::Sensors, &|l| l.usb = true);
    state("sensors-battery-full", Page::Sensors, &|_| {});
    state("sensors-battery-low", Page::Sensors, &|l| {
        l.battery_mv = 3_600;
        l.battery_pct = 25;
    });
    state("sensors-battery-critical", Page::Sensors, &|l| {
        l.battery_mv = 3_380;
        l.battery_pct = 10;
    });
    state("clock-not-synced", Page::Messages, &|l| l.rtc = 0);

    // Repeater status with the clock unset.
    let list = ui::pages(false, false);
    add(
        "state-server-clock-not-synced".to_string(),
        Screen::Page {
            role: "Repeater",
            list,
            idx: 0,
            live: Box::new(Live {
                rtc: 0,
                ..server_live()
            }),
        },
    );
    out
}

/// RGB565 to RGB888 by bit replication.
fn unpack565(p: u16) -> [u8; 3] {
    let r = u8::try_from(p >> 11).expect("5 bits");
    let g = u8::try_from(p >> 5 & 63).expect("6 bits");
    let b = u8::try_from(p & 31).expect("5 bits");
    [r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2]
}

/// The pixels the panel shows for `fb`, `WIDTH * HEIGHT * 3` bytes of RGB.
fn panel_rgb(fb: &FrameBuf) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(WIDTH * HEIGHT * 3);
    if EPD {
        // A set bit is ink: black on white paper.
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let v = if fb.pixel(x, y) { 0 } else { 255 };
                rgb.extend_from_slice(&[v; 3]);
            }
        }
    } else {
        // The T1 expands each row with its tile attributes and the palette, as `st7735` does.
        let mut line = [0u8; RGB_ROW_BYTES];
        for y in 0..HEIGHT {
            let bits = fb.row(y).expect("row in range");
            expand_row_attr(bits, fb.attr_row(y).unwrap_or(&[]), &PALETTE, &mut line);
            for px in line.as_chunks::<2>().0 {
                rgb.extend_from_slice(&unpack565(u16::from_be_bytes(*px)));
            }
        }
    }
    rgb
}

/// Draws the colour logo over the TFT splash, as the display task sends it after the buffer.
fn overlay_logo(rgb: &mut [u8]) {
    let logo = logo_art::COLOUR;
    let (lx, ly) = splash::LOGO_AT;
    let mut rows = logo.rows();
    let mut line = vec![0u8; usize::from(logo.width) * 2];
    let mut y = 0;
    while rows.next_row(&mut line) {
        for (x, px) in line.as_chunks::<2>().0.iter().enumerate() {
            let o = ((ly + y) * WIDTH + lx + x) * 3;
            let c = unpack565(u16::from_be_bytes(*px));
            rgb[o..o + 3].copy_from_slice(&c);
        }
        y += 1;
    }
}

/// Draws a one-line message in the middle (`display::notice`).
fn notice(fb: &mut FrameBuf, text: &str) {
    fb.clear();
    let scale = if EPD { 2 } else { 1 };
    fb.pen(theme::WARN);
    fb.text(
        WIDTH.saturating_sub(text.len() * 6 * scale) / 2,
        HEIGHT / 2 - 4 * scale,
        text,
        scale,
    );
}

/// Draws the low-battery screen (`display::low_battery_notice`).
fn low_battery(fb: &mut FrameBuf) {
    fb.clear();
    let (title, line) = ("Low Battery", "Shutting Down");
    let small = if EPD { 2 } else { 1 };
    fb.pen(theme::ERROR);
    fb.text(
        WIDTH.saturating_sub(title.len() * 12) / 2,
        HEIGHT / 2 - 16,
        title,
        2,
    );
    fb.pen(theme::WHITE);
    fb.text(
        WIDTH.saturating_sub(line.len() * 6 * small) / 2,
        HEIGHT / 2 + 8,
        line,
        small,
    );
}

/// Renders a screen to the panel's RGB pixels.
fn render(screen: &Screen) -> Vec<u8> {
    let mut fb = Box::new(FrameBuf::new());
    match screen {
        Screen::Splash => splash::render(&mut fb, NODE_NAME, VERSION),
        Screen::Find(secs) => ui::render_find(&mut fb, *secs),
        Screen::Notice(text) => notice(&mut fb, text),
        Screen::LowBattery => low_battery(&mut fb),
        Screen::Page {
            role,
            list,
            idx,
            live,
        } => {
            let info = Info {
                name: HString::try_from(NODE_NAME).expect("name fits 32 bytes"),
                role,
                board: BOARD,
                version: VERSION,
            };
            ui::render(&mut fb, &info, live, list, *idx);
        }
    }
    let mut rgb = panel_rgb(&fb);
    if matches!(screen, Screen::Splash) && !EPD {
        overlay_logo(&mut rgb);
    }
    rgb
}

/// Enlarges an RGB image by an integer factor, nearest neighbour.
fn enlarge(rgb: &[u8], w: usize, h: usize, k: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * k * k * 3);
    for y in 0..h {
        let row: Vec<u8> = rgb[y * w * 3..(y + 1) * w * 3]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| p.repeat(k))
            .collect();
        for _ in 0..k {
            out.extend_from_slice(&row);
        }
    }
    out
}

/// Encodes 8-bit RGB as a PNG (default settings, no time or text chunks, so it is deterministic).
fn write_png(
    path: &Path,
    w: usize,
    h: usize,
    rgb: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut enc = png::Encoder::new(
        BufWriter::new(File::create(path)?),
        u32::try_from(w)?,
        u32::try_from(h)?,
    );
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(rgb)?;
    Ok(())
}

fn run(dir: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    fs::create_dir_all(dir)?;
    let all = screens();
    for (name, screen) in &all {
        let rgb = render(screen);
        write_png(&dir.join(format!("{name}.png")), WIDTH, HEIGHT, &rgb)?;
        let big = enlarge(&rgb, WIDTH, HEIGHT, BIG);
        write_png(
            &dir.join(format!("{name}@{BIG}x.png")),
            WIDTH * BIG,
            HEIGHT * BIG,
            &big,
        )?;
    }
    Ok(all.len())
}

fn main() -> ExitCode {
    let Some(dir) = std::env::args_os().nth(1) else {
        eprintln!("usage: render_screens <out-dir>");
        return ExitCode::from(2);
    };
    match run(Path::new(&dir)) {
        Ok(n) => {
            println!(
                "{n} screens ({BOARD}) written to {}",
                Path::new(&dir).display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("render_screens: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_screen_is_drawn_and_not_blank() {
        let all = screens();
        assert!(all.len() > 60, "only {} screens", all.len());
        let blank = if EPD { 255 } else { 0 };
        for (name, screen) in &all {
            let rgb = render(screen);
            assert_eq!(rgb.len(), WIDTH * HEIGHT * 3, "{name}");
            assert!(rgb.iter().any(|&v| v != blank), "{name} is blank");
        }
    }

    #[test]
    fn names_are_unique_and_prefixed() {
        let all = screens();
        let mut names: Vec<&str> = all.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.iter().all(|n| n.starts_with(&format!("{BOARD}-"))));
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), all.len());
    }

    #[test]
    fn rendering_is_deterministic_and_pngs_roundtrip() {
        let (_, screen) = &screens()[0];
        assert_eq!(render(screen), render(screen));
        let rgb = render(screen);
        let dir = std::env::temp_dir().join(format!("render_screens_test_{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("a.png");
        write_png(&path, WIDTH, HEIGHT, &rgb).expect("write png");
        let mut reader = png::Decoder::new(File::open(&path).expect("open"))
            .read_info()
            .expect("decode header");
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).expect("frame");
        assert_eq!((info.width as usize, info.height as usize), (WIDTH, HEIGHT));
        assert_eq!(&buf[..info.buffer_size()], &rgb[..]);
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn enlarge_repeats_pixels() {
        let img = [1, 2, 3, 4, 5, 6];
        let big = enlarge(&img, 2, 1, 2);
        assert_eq!(big.len(), 4 * 2 * 3);
        assert_eq!(&big[..12], &[1, 2, 3, 1, 2, 3, 4, 5, 6, 4, 5, 6]);
        assert_eq!(&big[12..], &big[..12]);
    }
}
