//! A running app and the screen: the part of the UI task that opens an app, shows its pictures,
//! hands it the input, and closes it.
//!
//! An app has the screen from its opening to its end, and [`turn`] does not return before. Until
//! the app has shown its first picture the UI draws a page with its name; the UI itself is covered,
//! but goes on reading the node and keeps the screen's timeout ([`em_ui::app::app_page`]). Input
//! goes to the app only while the user sees its picture ([`crate::pure::app_view`]).
//!
//! Every turn first asks whether the app has to be closed, and only then does something for it. So
//! an app that shows pictures or prints without pause cannot put off its own end.

use em_app::ui_bridge::UI_BRIDGE;
use em_lua::gfx::Region;
use em_lua::host::Event;
use em_lua::vm::{End, LoadErr};
use em_ui::app::app_page::AppEnd;
use em_ui::{DirtyList, InputEvent, Ui};
use embassy_futures::select::{Either4, select4};
use embassy_time::Timer;
use esp_hal::dma::DmaTxBuf;
use log::{info, warn};

use super::apps::{self, Closed, OpenErr, Request, Session, Why};
use super::backlight::Backlight;
use super::input::INPUT;
use super::st7789::St7789;
use super::ui_task::{Node, Pace, now_ms, paint, sync_or_tick, update_poll};
use crate::chip::shared_spi::{STRIP_PIXELS, Window};
use crate::pure::app_events::{Input, plain_name};
use crate::pure::app_view::{Retry, Step, Turned, View};
use crate::pure::tdeck_power::is_dark_touch;

/// How often the UI task looks after a running app, at the least, ms.
const TURN_MS: u32 = 100;
/// The most output of an app that goes to the log per [`TURN_MS`], bytes.
const LOG_PER_TURN: usize = 256;
/// How long an app waits for a picture nobody sees: the screen is off.
const DARK_MS: u64 = 20;
/// How often the update flow is read while it wants to be, ms (as the UI loop does).
const UPDATE_POLL_MS: u32 = 1_000;

/// Opens the app that was asked for, if any, and gives it the screen until it is closed. Returns
/// the strip buffer and what came of it. `light` is pending while the panel is awake but does not
/// show its memory; the UI then has to light it, before and after an app.
pub async fn turn(
    lcd: &mut St7789,
    ui: &mut Ui,
    node: &mut Node,
    mut strips: DmaTxBuf,
    backlight: &mut Backlight,
    light: &mut Retry,
) -> (DmaTxBuf, Turned) {
    #[cfg(feature = "lua-bench")]
    super::app_bench::turn().await;
    let Some(request) = apps::take_open() else {
        return (strips, Turned::Nothing);
    };
    let name: heapless::String<32> = plain_name(&request.name);
    if !ui.app_may_open() {
        info!("apps: \"{name}\" did not open: the user enters something");
        ui.app_put_off(now_ms());
        return (strips, Turned::NotOpened);
    }
    let mut session = match Session::open(request) {
        Ok(session) => session,
        Err(e) => {
            info!("apps: \"{name}\" did not open: {e:?}");
            ui.app_ended(&name, AppEnd::NotOpened(refusal(e)), now_ms());
            return (strips, Turned::NotOpened);
        }
    };
    info!("apps: \"{name}\" opened");
    ui.app_started(&name, now_ms());
    let why;
    (strips, why) = screen(&mut session, lcd, ui, node, strips, backlight, light).await;
    let closed = session.close(why).await;
    #[cfg(feature = "lua-bench")]
    super::app_bench::note(&closed);
    ui.app_ended(&name, end_page(why, &closed), now_ms());
    sync_or_tick(ui, node, &UI_BRIDGE, now_ms());
    // One that came while this app had the screen must not open now, unexpectedly.
    if apps::take_open().is_some() {
        warn!("apps: one app at a time; the request is dropped");
    }
    (strips, Turned::Closed)
}

/// What the user reads about an app that did not open.
fn refusal(e: OpenErr) -> &'static str {
    match e {
        OpenErr::WifiOn => "Apps cannot run while the WiFi is on. Turn the WiFi off first.",
        OpenErr::NoMemory => "There is not enough free memory now.",
        OpenErr::Load(LoadErr::NoMain) => "It has no main.lua.",
        OpenErr::Load(LoadErr::TooBig) => "It is too big.",
        OpenErr::Load(LoadErr::BadName) => "One of its files has a name that cannot be used.",
    }
}

/// What the user reads about an app that is closed.
fn end_page(why: Why, closed: &Closed) -> AppEnd<'_> {
    match (why, &closed.end) {
        (Why::Ended, Some(End::Error(text))) => AppEnd::Error(text),
        (Why::Ended, Some(End::NoMemory)) => AppEnd::Ended("It needed more memory than it has."),
        (Why::TimeLimit, _) => AppEnd::Ended("It was busy for too long."),
        (Why::Wifi, _) => AppEnd::Ended("The WiFi was turned on. Apps cannot run while it is on."),
        (Why::Ui, _) => AppEnd::Ended("The device had something to show that could not wait."),
        // Its own end, or the user's wish.
        (Why::Ended | Why::Held, _) => AppEnd::Quiet,
    }
}

/// Gives the app the screen until it has to be closed. Returns the strip buffer and why.
async fn screen(
    app: &mut Session,
    lcd: &mut St7789,
    ui: &mut Ui,
    node: &mut Node,
    mut strips: DmaTxBuf,
    backlight: &mut Backlight,
    light: &mut Retry,
) -> (DmaTxBuf, Why) {
    // Meant for what was on the screen before.
    discard_input();
    let mut input = Input::default();
    let mut view = View::new(ui.screen_on() && !lcd.is_asleep() && !light.pending());
    let (mut drained, mut polled) = (now_ms(), now_ms());
    loop {
        // Before anything is done for the app.
        let why = app
            .over()
            .or_else(|| ui.app_must_yield().then_some(Why::Ui));
        if let Some(why) = why {
            // An unlit panel is lit when the UI is on it.
            *light = if view.is_lit() || lcd.is_asleep() {
                Retry::default()
            } else {
                Retry::at_once(now_ms())
            };
            return (strips, why);
        }
        strips = follow(&mut view, &mut input, lcd, ui, strips, backlight).await;
        // Drawn while the app's page is up; everything is drawn again when the app is closed.
        let dirty = ui.take_dirty();
        if view.page() {
            strips = paint(lcd, ui, strips, &dirty, Pace::Yield).await.0;
        }
        if let Some(request) = apps::take_request() {
            if !app.may_draw {
                // The runtime asks for nothing then. This does not rely on it.
                apps::answer(&request, None);
            } else if view.dark() {
                Timer::after_millis(DARK_MS).await;
                apps::answer(&request, Some(0));
            } else {
                let full = request.full || view.needs_full();
                let sent;
                (strips, sent) = show(app, lcd, strips, &request, full).await;
                view.sent(sent, full, now_ms());
                strips = follow(&mut view, &mut input, lcd, ui, strips, backlight).await;
            }
        }
        if view.begins() {
            // Typed while the picture was on its way, before the user could see it.
            discard_input();
        }
        if view.is_lit() {
            backlight.set_pct(UI_BRIDGE.backlight_pct());
        }
        let now = now_ms();
        if now.wrapping_sub(drained) >= TURN_MS {
            drained = now;
            app.drain(LOG_PER_TURN);
        }
        // A picture that is asked for wakes this at once.
        match select4(
            INPUT.receive(),
            UI_BRIDGE.changed(),
            apps::wake(),
            Timer::after_millis(TURN_MS.into()),
        )
        .await
        {
            Either4::First(ev) => take_input(&mut input, &view, ui, node, ev),
            Either4::Second(()) => sync_or_tick(ui, node, &UI_BRIDGE, now_ms()),
            Either4::Third(()) | Either4::Fourth(()) => {}
        }
        while let Ok(ev) = INPUT.try_receive() {
            take_input(&mut input, &view, ui, node, ev);
        }
        let now = now_ms();
        if update_poll(ui, node) && now.wrapping_sub(polled) >= UPDATE_POLL_MS {
            polled = now;
            sync_or_tick(ui, node, &UI_BRIDGE, now);
        } else if ui
            .next_deadline()
            .is_some_and(|d| d.wrapping_sub(now) as i32 <= 0)
        {
            ui.tick(node, now);
        }
    }
}

/// Does what the panel needs now. Returns the strip buffer.
async fn follow(
    view: &mut View,
    input: &mut Input,
    lcd: &mut St7789,
    ui: &Ui,
    mut strips: DmaTxBuf,
    backlight: &mut Backlight,
) -> DmaTxBuf {
    while let Some(step) = view.follow(ui.screen_on(), now_ms()) {
        match step {
            Step::Sleep => {
                if let Some(lift) = input.cancel() {
                    apps::send(lift);
                }
                super::set_screen_on(false);
                backlight.off();
                if let Err(e) = lcd.sleep().await {
                    warn!("apps: the panel did not go to sleep: {e:?}");
                }
                info!("apps: the screen is dark");
            }
            Step::Wake => {
                let woke = lcd.wake().await;
                view.woke(woke.is_ok(), now_ms());
                match woke {
                    Ok(()) => {
                        apps::send(Event::Redraw);
                        super::set_screen_on(true);
                    }
                    Err(e) => warn!("apps: the panel did not leave its sleep: {e:?}"),
                }
            }
            Step::Page => {
                strips = paint(lcd, ui, strips, &DirtyList::full(), Pace::Yield)
                    .await
                    .0;
            }
            Step::Light => {
                let lit = lcd.display_on().await;
                view.lit(lit.is_ok(), now_ms());
                match lit {
                    Ok(()) if view.page() => info!("apps: the screen is lit with the app's page"),
                    Ok(()) => info!("apps: the screen is lit with the app's picture"),
                    Err(e) => warn!("apps: the panel did not turn on: {e:?}"),
                }
            }
            Step::Ask => apps::send(Event::Redraw),
        }
    }
    strips
}

/// Drops what is queued.
pub(super) fn discard_input() {
    #[cfg(feature = "lua-bench")]
    super::app_bench::dropped(core::iter::from_fn(|| INPUT.try_receive().ok()));
    #[cfg(not(feature = "lua-bench"))]
    INPUT.clear();
}

/// Hands an input to the app if the user sees the app's picture. In every case it counts as the
/// user's doing for the screen's timeout, and wakes a dark screen.
fn take_input(input: &mut Input, view: &View, ui: &mut Ui, node: &mut Node, ev: InputEvent) {
    if is_dark_touch(&ev, ui.screen_on()) {
        // From before the screen went dark.
        return;
    }
    super::note_input();
    let mine = ui.app_input(node, now_ms()) && view.app();
    #[cfg(feature = "lua-bench")]
    if mine {
        super::app_bench::to_app(&ev);
    } else {
        super::app_bench::dropped([ev]);
    }
    if let Some(ev) = input.event(ev, mine) {
        apps::send(ev);
    }
}

/// Sends the picture, or the regions that the app says have changed, strip by strip, and answers.
/// Whether all of it was sent.
async fn show(
    app: &Session,
    lcd: &mut St7789,
    mut strips: DmaTxBuf,
    request: &Request,
    full: bool,
) -> (DmaTxBuf, bool) {
    let regions = if full {
        core::slice::from_ref(&Region::FULL)
    } else {
        request.changed.rects()
    };
    let mut sent = Some(0);
    for r in regions.iter().flat_map(|r| r.strips(STRIP_PIXELS)) {
        let len = r.area() as usize * 2;
        if let Some(out) = strips.as_mut_slice().get_mut(..len) {
            r.read(app.picture(request), out);
        }
        let window = Window {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        };
        let (buf, result) = lcd.write_window(window, strips).await;
        strips = buf;
        sent = match result {
            Ok(()) => sent.map(|n| n + r.area()),
            Err(_) => None,
        };
        // The bus is free here: let the other tasks run between strips.
        embassy_futures::yield_now().await;
    }
    apps::answer(request, sent);
    (strips, sent.is_some())
}
