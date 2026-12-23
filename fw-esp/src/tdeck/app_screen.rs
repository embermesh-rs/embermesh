//! A running app and the screen: the part of the UI task that opens an app, shows its pictures and
//! pages, answers its calls, hands it the input, and closes it.
//!
//! An app has the screen from its opening to its end, and [`turn`] does not return before. Until
//! the app has shown something the UI draws a page with its name; the UI itself is covered, but goes
//! on reading the node and keeps the screen's timeout ([`em_ui::app::app_page`]). Then the user sees
//! either the app's picture, or a page that the app describes and the firmware draws under its own
//! bar ([`AppUi`]). Input goes to the app or its page only while the user sees that
//! ([`crate::pure::app_view`]).
//!
//! An app that may take the whole screen shows nothing before the notice about it was up for a moment
//! ([`Ui::app_notice_over`]).
//!
//! Every turn first asks whether the app has to be closed, and only then does something for it: at most
//! one picture is shown and one call served. So an app that shows pictures, prints or asks without
//! pause cannot put off its own end, nor hold up the other tasks for longer than one of these takes.

extern crate alloc;

use alloc::vec::Vec;

use em_app::ui_bridge::UI_BRIDGE;
use em_appkit::cfg::{AppId, Perms};
use em_lua::gfx::Region;
use em_lua::host::Event;
use em_lua::vm::{End, LoadErr, Permissions};
use em_ui::app::app_api::DataState;
use em_ui::app::app_page::{AppEnd, EndCause};
use em_ui::paint::{self, Cell, Paint};
use em_ui::screens::appui::{AppUi, Outcome};
use em_ui::update_node::WithUpdate;
use em_ui::{Canvas, DirtyList, InputEvent, Rect, StripPlan, Ui};
use embassy_futures::select::{Either4, select, select4};
use embassy_time::{Instant, Timer};
use esp_hal::dma::DmaTxBuf;
use log::{info, warn};

use super::app_card;
use super::app_shelf::Tasks;
use super::app_times::{self, What};
use super::apps::{self, Closed, OpenErr, OpenRequest, Request, Session, Why};
use super::backlight::Backlight;
use super::input::INPUT;
use super::st7789::St7789;
use super::ui_task::{Node, now_ms, sync_or_tick, update_poll};
use crate::chip::shared_spi::{STRIP_PIXELS, Window};
use crate::pure::app_call::Call;
use crate::pure::app_events::{Input, plain_name};
use crate::pure::app_run::{Mail, Running, Saved};
use crate::pure::app_shelf::{StartApp, StartData};
use crate::pure::app_view::{Retry, Step, Turned, View, Widgets, uncovers};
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
    let Some(app) = take_app(node) else {
        return (strips, Turned::Nothing);
    };
    let label = app.request.label;
    let name: heapless::String<32> = plain_name(&app.request.name);
    // The PIN of a pairing is looked up in the settings.
    if !ui.app_may_open() || pairing() {
        info!("apps: \"{label}\" did not open: the user is at something else");
        node.port.apps.not_begun();
        ui.app_put_off(now_ms());
        return (strips, Turned::NotOpened);
    }
    let fullscreen = app.request.permissions.fullscreen;
    let session = match Session::open(app.request).await {
        Ok(session) => session,
        Err(e) => {
            info!("apps: \"{label}\" did not open: {e:?}");
            node.port.apps.not_begun();
            ui.app_ended(&name, AppEnd::NotOpened(refusal(e)), now_ms());
            return (strips, Turned::NotOpened);
        }
    };
    info!("apps: \"{label}\" opened");
    node.port.apps.began(app.run);
    #[cfg(feature = "lua-bench")]
    app_times::reset();
    ui.app_started_with(&name, fullscreen, now_ms());
    if app.older_data {
        ui.app_data_damaged(now_ms());
    }
    let mut app = App {
        session,
        pages: Pages::new(&name, fullscreen),
    };
    let why;
    (strips, why) = screen(&mut app, lcd, ui, node, strips, backlight, light).await;
    // Before anything waits: the last changes are saved, and no call is answered any more.
    node.port.apps.ended();
    let closed = app.session.close(why).await;
    #[cfg(feature = "lua-bench")]
    super::app_bench::note(&closed);
    ui.app_ended(&name, end_page(why, &closed), now_ms());
    node.port.apps.poll();
    sync_or_tick(ui, node, &UI_BRIDGE, now_ms());
    // One that came while this app had the screen must not open now, unexpectedly.
    if apps::take_open().is_some() {
        warn!("apps: one app at a time; the request is dropped");
    }
    (strips, Turned::Closed)
}

/// An app that is to open.
struct Opening {
    request: OpenRequest,
    run: Running,
    /// Some of its saved data was damaged, and it goes on from an older copy.
    older_data: bool,
}

/// The app that is to open, if any: one from the card, or one that was asked for with [`apps::open`].
fn take_app(node: &mut Node) -> Option<Opening> {
    if let Some(app) = node.port.apps.take_start() {
        return Some(from_card(app));
    }
    // Not over the last app's saving, as with one from the card.
    if node.port.apps.running().is_some() {
        return None;
    }
    let request = apps::take_open()?;
    let perms = if request.permissions.fullscreen {
        Perms::FULLSCREEN
    } else {
        Perms::NONE
    };
    Some(Opening {
        // It has no folder on the card, and nothing saved.
        run: Running::new(AppId::new(b"BUILT-IN")?, perms, None, app_card::losses()),
        request,
        older_data: false,
    })
}

fn from_card(app: StartApp) -> Opening {
    let StartApp {
        package,
        perms,
        data,
        store,
    } = app;
    let cfg = package.cfg();
    let (data, older_data) = match data {
        StartData::Table { data, older } => (DataState::loaded(data.map(|d| d.0)), older),
        StartData::Damaged => (DataState::Damaged, false),
    };
    let saved = Some(Saved { data, store });
    let run = Running::new(cfg.id, perms, saved, app_card::losses());
    let request = OpenRequest {
        // An app's name is shorter than that.
        name: heapless::String::try_from(cfg.name.as_str()).unwrap_or_default(),
        label: "an app from the card",
        block_kib: cfg.memory_kib,
        permissions: Permissions {
            fullscreen: perms.has(Perms::FULLSCREEN),
        },
        files: package.into_sources(),
    };
    Opening {
        request,
        run,
        older_data,
    }
}

/// A phone is being paired: the user may need the PIN from the settings.
fn pairing() -> bool {
    crate::BLE.pairing_active(now_ms())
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
    AppEnd::Cause(match (why, &closed.end) {
        (Why::Ended, Some(End::Error(text))) => return AppEnd::Error(text),
        (Why::Ended, Some(End::NoMemory)) => EndCause::NoMemory,
        (Why::TimeLimit, _) => EndCause::TooLong,
        (Why::Wifi, _) => EndCause::WifiOn,
        (Why::Ui, _) => EndCause::NeededScreen,
        (Why::Pairing, _) => EndCause::Pairing,
        // Its own end, or the user's wish.
        (Why::Ended | Why::Held, _) => return AppEnd::Quiet,
    })
}

/// The app that has the screen.
struct App {
    session: Session,
    pages: Pages,
}

/// The app's page and dialog, and what of them is painted.
struct Pages {
    ui: AppUi,
    /// They may be shown: the notice about a full-screen app is over.
    open: bool,
    /// `open` has changed since they were painted.
    opened: bool,
    /// What was painted.
    cells: Vec<Cell>,
}

impl Pages {
    fn new(name: &str, fullscreen: bool) -> Self {
        Self {
            ui: AppUi::new(name, fullscreen),
            open: false,
            opened: false,
            cells: Vec::new(),
        }
    }

    /// Whether something may look different than when this was last asked.
    fn take_redraw(&mut self) -> bool {
        self.ui.take_redraw() | core::mem::take(&mut self.opened)
    }

    /// What of it is to be on the screen.
    fn widgets(&self) -> Widgets {
        if !self.open {
            Widgets::None
        } else if self.ui.has_page() {
            Widgets::Page
        } else if self.ui.has_dialog() {
            Widgets::Dialog
        } else {
            Widgets::None
        }
    }

    /// Paints it, over whatever is there.
    fn paint(&self, p: &mut Paint<'_, '_>) {
        if self.open {
            self.ui.paint(p);
        }
    }

    /// The cells it consists of now, and those before.
    fn renew(&mut self) -> Vec<Cell> {
        let mut new = Vec::with_capacity(self.cells.len() + 4);
        self.paint(&mut Paint::Collect(&mut new));
        core::mem::replace(&mut self.cells, new)
    }
}

/// Gives the app the screen until it has to be closed. Returns the strip buffer and why.
async fn screen(
    app: &mut App,
    lcd: &mut St7789,
    ui: &mut Ui,
    node: &mut Node,
    mut strips: DmaTxBuf,
    backlight: &mut Backlight,
    light: &mut Retry,
) -> (DmaTxBuf, Why) {
    let App {
        session: app,
        pages,
    } = app;
    // Meant for what was on the screen before.
    discard_input();
    let mut input = Input::default();
    let mut view = View::new(ui.screen_on() && !lcd.is_asleep() && !light.pending());
    let mut call = None;
    let (mut drained, mut polled) = (now_ms(), now_ms());
    loop {
        // Before anything is done for the app.
        let why = app
            .over()
            .or_else(|| ui.app_must_yield().then_some(Why::Ui))
            .or_else(|| pairing().then_some(Why::Pairing));
        if let Some(why) = why {
            // An unlit panel is lit when the UI is on it.
            *light = if view.is_lit() || lcd.is_asleep() {
                Retry::default()
            } else {
                Retry::at_once(now_ms())
            };
            return (strips, why);
        }
        // The answers of the card, and what is to be saved.
        node.port.apps.poll();
        if !pages.open && ui.app_notice_over(now_ms()) {
            pages.open = true;
            pages.opened = true;
        }

        // One picture or one call. An app waits in one of them, so there is never both.
        if let Some(request) = pages.open.then(apps::take_request).flatten() {
            strips = present(app, pages, &mut view, lcd, strips, &request).await;
        } else {
            serve(app, pages, node, &mut call);
        }
        if pages.ui.grabs_input()
            && let Some(lift) = input.cancel()
        {
            // The finger is the page's from now on.
            apps::send(lift);
        }
        view.set_widgets(pages.widgets());

        strips = follow(&mut view, &mut input, lcd, ui, pages, strips, backlight).await;
        strips = refresh(&mut view, lcd, ui, pages, strips).await;
        if view.begins() {
            // Typed while the picture or page was on its way, before the user could see it.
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
        // What is asked for, and the card's answers, wake this at once.
        match select4(
            INPUT.receive(),
            UI_BRIDGE.changed(),
            select(apps::wake(), super::app_shelf::wake()),
            Timer::after_millis(wait_ms(node)),
        )
        .await
        {
            Either4::First(ev) => take_input(&mut input, &view, pages, ui, node, ev),
            Either4::Second(()) => sync_or_tick(ui, node, &UI_BRIDGE, now_ms()),
            Either4::Third(_) | Either4::Fourth(()) => {}
        }
        while let Ok(ev) = INPUT.try_receive() {
            take_input(&mut input, &view, pages, ui, node, ev);
        }
        // What the user did on a page is not dropped: it waits there while the app's queue is full.
        while apps::has_room()
            && let Some(e) = pages.ui.take_event()
        {
            apps::send(Event::Ui {
                page: e.page,
                item: e.item,
                arg: e.arg,
            });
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

/// How long to wait for something to happen, ms.
fn wait_ms(node: &Node) -> u64 {
    node.port
        .apps
        .wait_ms()
        .unwrap_or(TURN_MS)
        .min(TURN_MS)
        .into()
}

/// Shows a picture that the app has asked for, if anybody would see it, and answers.
async fn present(
    app: &Session,
    pages: &mut Pages,
    view: &mut View,
    lcd: &mut St7789,
    mut strips: DmaTxBuf,
    request: &Request,
) -> DmaTxBuf {
    if !app.may_draw {
        // The runtime asks for nothing then. This does not rely on it.
        apps::answer(request, None);
    } else if view.dark() {
        Timer::after_millis(DARK_MS).await;
        apps::answer(request, Some(0));
    } else {
        let full = request.full || view.needs_full();
        let sent;
        (strips, sent) = show(app, lcd, strips, request, full).await;
        view.sent(sent, full, now_ms());
        if sent {
            pages.ui.clear();
            pages.cells.clear();
        } else if pages.ui.grabs_input() {
            // A part of it may lie over the page.
            view.spoiled(now_ms());
        }
    }
    strips
}

/// Goes on with the call that is open, or takes the next one.
fn serve(app: &mut Session, pages: &mut Pages, node: &mut Node, open: &mut Option<Call>) {
    let WithUpdate { node, port } = node;
    // After a factory reset nobody answers; the app is closed in the next turn.
    let Some(run) = port.apps.running() else {
        return;
    };
    if open.is_none() {
        *open = apps::take_call();
        if open.is_some() {
            run.called();
        }
    }
    let began = Instant::now();
    let now = began.as_millis();
    let Some(call) = open.as_ref().filter(|_| run.due(now)) else {
        return;
    };
    let (request, reply) = app.mailbox(call);
    let mail = Mail {
        op: call.op,
        request,
        reply,
    };
    let reply = run.serve(mail, node, &mut pages.ui, &mut Tasks, now);
    app_times::note(What::Call, began);
    if let Some(reply) = reply
        && let Some(call) = open.take()
    {
        apps::answer_call(call, reply);
    }
}

/// Does what the panel needs now. Returns the strip buffer.
async fn follow(
    view: &mut View,
    input: &mut Input,
    lcd: &mut St7789,
    ui: &mut Ui,
    pages: &mut Pages,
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
                // All of both is painted, so no change is left over.
                let _ = ui.take_dirty();
                let _ = pages.take_redraw();
                pages.renew();
                let failed;
                (strips, failed) = paint_page(lcd, ui, pages, strips, &DirtyList::full()).await;
                view.painted(true, failed == 0, now_ms());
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

/// Paints what has changed of the firmware's page (the battery and the clock in the bar, too) and of the
/// app's page or dialog on it. Of the app's picture nothing: a dialog alone is painted over it.
async fn refresh(
    view: &mut View,
    lcd: &mut St7789,
    ui: &mut Ui,
    pages: &mut Pages,
    strips: DmaTxBuf,
) -> DmaTxBuf {
    // Under a picture or in the dark nothing of the UI is painted. Its page is painted whole, when it
    // comes.
    let mut dirty = ui.take_dirty();
    if !view.page() {
        dirty.clear();
    }
    if (view.page() || pages.widgets() == Widgets::Dialog)
        && !view.dark()
        && (pages.take_redraw() || !dirty.is_empty())
    {
        let old = pages.renew();
        if !view.page() && uncovers(&old, &pages.cells) {
            // What was under it is the app's, and not to be had now.
            view.spoiled(now_ms());
            apps::nudge();
            return strips;
        }
        paint::diff(&old, &pages.cells, &mut dirty);
    }
    if dirty.is_empty() {
        return strips;
    }
    let (strips, failed) = paint_page(lcd, ui, pages, strips, &dirty).await;
    if view.page() {
        view.painted(false, failed == 0, now_ms());
    } else if failed > 0 {
        view.spoiled(now_ms());
    }
    strips
}

/// Draws the rectangles of `dirty`, strip by strip: the firmware's page, and the app's page or dialog on
/// it. Returns the buffer and the number of strips that failed to send.
async fn paint_page(
    lcd: &mut St7789,
    ui: &Ui,
    pages: &Pages,
    mut strips: DmaTxBuf,
    dirty: &DirtyList,
) -> (DmaTxBuf, u32) {
    let began = Instant::now();
    let mut failed = 0;
    for r in StripPlan::new(dirty, STRIP_PIXELS) {
        draw(ui, pages, r, &mut strips);
        let window = Window {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        };
        let (buf, result) = lcd.write_window(window, strips).await;
        strips = buf;
        failed += u32::from(result.is_err());
        // The bus is free here: let the other tasks run between strips.
        embassy_futures::yield_now().await;
    }
    app_times::note(What::Page, began);
    (strips, failed)
}

/// Renders a strip of the page.
fn draw(ui: &Ui, pages: &Pages, r: Rect, buf: &mut DmaTxBuf) {
    let len = r.area() as usize * 2;
    if let Some(bytes) = buf.as_mut_slice().get_mut(..len) {
        let mut canvas = Canvas::new(r, bytes);
        ui.draw(&mut canvas);
        pages.paint(&mut Paint::Draw(&mut canvas));
    }
}

/// Drops what is queued.
pub(super) fn discard_input() {
    #[cfg(feature = "lua-bench")]
    super::app_bench::dropped(core::iter::from_fn(|| INPUT.try_receive().ok()));
    #[cfg(not(feature = "lua-bench"))]
    INPUT.clear();
}

/// Hands an input to the app, or to its page or dialog, if the user sees that. In every case it counts
/// as the user's doing for the screen's timeout, and wakes a dark screen.
fn take_input(
    input: &mut Input,
    view: &View,
    pages: &mut Pages,
    ui: &mut Ui,
    node: &mut Node,
    ev: InputEvent,
) {
    if is_dark_touch(&ev, ui.screen_on()) {
        // From before the screen went dark.
        return;
    }
    super::note_input();
    let mine = ui.app_input(node, now_ms()) && view.app() && pages.open;
    #[cfg(feature = "lua-bench")]
    if mine {
        super::app_bench::to_app(&ev);
    } else {
        super::app_bench::dropped([ev]);
    }
    let on_page = pages.ui.grabs_input();
    if mine && on_page && pages.ui.input(ev, now_ms()) == Outcome::Close {
        // As when the trackball is held.
        apps::hold();
    }
    if let Some(ev) = input.event(ev, mine && !on_page) {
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
