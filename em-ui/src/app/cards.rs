//! What the UI does with the apps of the card: reading the node's word about them, the keys and
//! touches of the pages over the Apps list, and opening an app through the node.
//!
//! The UI holds no approval logic. It sends [`AppCmd`]s (queued during an event and sent at its end,
//! like every read of the node), and shows what [`UiNode::opening`] and the lists say. The one rule
//! it keeps itself is about time: input on a page where one press decides counts only when the
//! page's [`Gate`](crate::screens::approve::Gate) is open.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::{Screen, Section, Ui};
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::{
    AppCmd, AppCmdErr, AppResult, CardApp, CardAppState, CardState, OpenFail, Opening, UiNode,
};
use crate::screens::approve::{Ask, Out};
use crate::screens::apps::Row;
use crate::screens::card_apps::{
    self, Act, AllowedList, CardAct, CardDialog, Details, Page, Status, allowed_name, display_name,
};
use crate::screens::overlay::Sheet;
use crate::update::WifiView;

/// What the user reads when an app's last changes are not on the card. It fits the title of a toast.
pub(crate) const CHANGES_LOST: &str = "Last changes not saved";

/// What a touch lands on, over the Apps list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hit {
    /// The "i" box of list row `i`.
    Info(usize),
    /// Action row `i` of the details page.
    Act(usize),
    /// Row `i` of the list of approvals.
    Allowed(usize),
    /// Button `i` of an approval page.
    Button(usize),
    /// The "Close" box of the app that runs in the background.
    Close,
}

impl Ui {
    // ---- reading the node -------------------------------------------------------------------------

    /// The card's part of the Apps section's reads of the node, at the end of an event.
    pub(super) fn card_service(&mut self, node: &mut dyn UiNode) {
        let card = node.card_apps();
        let supported = card.is_some();
        if self.apps.card.supported != supported {
            self.apps.card.supported = supported;
            self.apps.rebuild();
        }
        if !supported {
            return;
        }
        if core::mem::take(&mut self.apps.card.rescan) {
            self.apps.card.queue.push(AppCmd::Rescan);
        }
        self.card_flush(node);
        self.card_results(node);
        let wifi = self.fw.view.as_ref().is_some_and(|v| {
            matches!(
                v.wifi,
                WifiView::Joining | WifiView::Station { .. } | WifiView::Hotspot { .. }
            )
        });
        self.apps.card.wifi = wifi;
        if let Some((rev, state)) = node.card_apps()
            && (self.apps.card.rev != Some(rev) || self.apps.card.state != Some(state))
        {
            self.card_reload(node, rev, state);
        }
        let opening = node.opening();
        if self.apps.card.opening != opening || self.apps.card.trying.is_some() {
            self.card_opening(node, opening);
        }
        self.card_leave(node);
        // What the steps above asked for goes now, not at the next event.
        self.card_flush(node);
    }

    /// Sends what the UI wants the node to do.
    fn card_flush(&mut self, node: &mut dyn UiNode) {
        for c in core::mem::take(&mut self.apps.card.queue) {
            if let Err(e) = node.app_cmd(c) {
                self.card_refused(c, e);
            }
        }
    }

    fn card_refused(&mut self, c: AppCmd, e: AppCmdErr) {
        let why = match e {
            AppCmdErr::Busy => "Busy. Try again.",
            AppCmdErr::NotFound => "It is gone. Try again.",
            AppCmdErr::Unsupported => "Needs a newer EmberMesh.",
        };
        if let (AppCmd::Show(run) | AppCmd::Close(run), AppCmdErr::NotFound) = (c, e) {
            // The word that it is over did not come.
            self.back_gone(run);
        }
        match c {
            AppCmd::Open(_) | AppCmd::Allow { .. } => {
                self.apps.card.trying = None;
                if matches!(self.apps.card.page, Page::Checking { .. } | Page::Ask(_)) {
                    self.apps.card.page = Page::None;
                }
                self.show_toast(None, "App not opened", why, true);
            }
            AppCmd::Revoke(_) => self.show_toast(None, "Could not stop it", why, true),
            AppCmd::DeleteData(_) => self.show_toast(None, "Could not delete", why, true),
            AppCmd::Show(_) => {
                let why = match e {
                    AppCmdErr::NotFound => "It does not run any more.",
                    _ => why,
                };
                self.show_toast(None, "App not opened", why, true);
            }
            AppCmd::Close(_) if e == AppCmdErr::Busy => {
                self.show_toast(None, "Could not close it", why, true);
            }
            // It is closed already.
            AppCmd::Close(_) => {}
            AppCmd::Rescan | AppCmd::Cancel | AppCmd::DataSize(_) => {}
        }
    }

    /// Tells the user what came of a command, once the node has an outcome.
    fn card_results(&mut self, node: &mut dyn UiNode) {
        while let Some(r) = node.take_app_result() {
            match r {
                AppResult::Revoked { write, .. } if write.ok => {
                    self.show_toast(None, "No longer allowed", "", false);
                }
                AppResult::Revoked { .. } => {
                    self.show_toast(
                        None,
                        "Could not save",
                        "It may be allowed after a restart.",
                        true,
                    );
                }
                AppResult::DataDeleted { id, ok } => {
                    if ok {
                        self.show_toast(None, "Saved data deleted", "", false);
                    } else {
                        self.show_toast(None, "Could not delete", "Some data may be left.", true);
                    }
                    // What is left, for the page.
                    self.apps.card.queue.push(AppCmd::DataSize(id));
                }
                AppResult::ChangesLost => self.show_toast(None, CHANGES_LOST, "", true),
                AppResult::BackupFailed => {
                    self.show_toast(None, "Backup failed", "Nothing was saved.", true);
                }
                AppResult::NoSample => {
                    self.show_toast(None, "No sample", "Not enough memory now.", true);
                }
                AppResult::SampleFailed => {
                    self.show_toast(None, "No sample", "It could not be played now.", true);
                }
            }
        }
        if !self.apps.card.queue.is_empty() {
            self.card_flush(node);
        }
    }

    /// Reads the lists again: the node said that something changed.
    fn card_reload(&mut self, node: &mut dyn UiNode, rev: u32, state: CardState) {
        let mut apps: Vec<CardApp> = Vec::new();
        node.for_each_card_app(&mut |a| {
            if apps.len() < crate::model::CARD_APPS_MAX {
                apps.push(a.clone());
            }
        });
        let mut allowed = Vec::new();
        node.for_each_allowed_app(&mut |a| allowed.push(a.clone()));
        let was = self.apps.key(self.apps.sel);
        let c = &mut self.apps.card;
        c.rev = Some(rev);
        c.state = Some(state);
        c.apps = apps;
        c.allowed = allowed;
        self.apps.rebuild_from(was);
        self.card_page_follow();
        self.card_ask_stale();
    }

    /// The approvals changed under a page that asks (a reset, or another card): what it says is
    /// no longer true, so it closes, says so, and the node is told.
    fn card_ask_stale(&mut self) {
        let stale = match &self.apps.card.page {
            Page::Ask(a) => self
                .apps
                .card
                .app(&a.info.app.id)
                .is_none_or(|now| now.state != a.info.app.state),
            _ => false,
        };
        if stale {
            self.apps.card.page = Page::None;
            self.apps.card.trying = None;
            self.apps.card.queue.push(AppCmd::Cancel);
            self.show_toast(
                None,
                "Nothing was started",
                "The allowed apps changed. Open it again.",
                true,
            );
        }
    }

    /// Keeps the page over the list right for what the node says now.
    pub(super) fn card_page_follow(&mut self) {
        let c = &mut self.apps.card;
        let page = core::mem::take(&mut c.page);
        c.page = match page {
            Page::Details(mut d) => {
                let known = c.app(&d.id).is_some() || c.approval(&d.id).is_some();
                if !known {
                    // Nothing is left to show: back to where it was opened from.
                    if d.from_allowed {
                        Page::Allowed(AllowedList::default())
                    } else {
                        Page::None
                    }
                } else {
                    d.reflow(c);
                    Page::Details(d)
                }
            }
            Page::Allowed(mut a) => {
                a.follow(c.allowed.len());
                Page::Allowed(a)
            }
            other => other,
        };
    }

    /// The node's word about opening an app changed.
    fn card_opening(&mut self, node: &mut dyn UiNode, o: Opening) {
        let now = self.now_ms;
        self.apps.card.opening = o.clone();
        let Some((id, name)) = self.apps.card.trying.clone() else {
            return;
        };
        let shown: heapless::String<24> = if name.is_empty() {
            heapless::String::try_from(id.as_str()).unwrap_or_default()
        } else {
            name
        };
        match o {
            Opening::None => {
                // It started, or it was dropped: either way this is not the page's business now.
                // But if the owner allowed it and it is not allowed now, say so.
                let saving = matches!(self.apps.card.page, Page::Checking { saving: true, .. });
                let allowed = self
                    .apps
                    .card
                    .app(&id)
                    .is_some_and(|a| a.state == CardAppState::Allowed);
                self.apps.card.trying = None;
                if allowed {
                    // It has started: why it ended the last time is no news.
                    self.apps
                        .card
                        .ends
                        .retain(|(i, _)| i.as_str() != id.as_str());
                }
                if saving && !allowed {
                    self.show_toast(
                        None,
                        "Nothing was started",
                        "The allowed apps changed. Open it again.",
                        true,
                    );
                }
                if matches!(self.apps.card.page, Page::Checking { .. } | Page::Ask(_)) {
                    self.apps.card.page = Page::None;
                }
            }
            Opening::Reading => {
                self.apps.card.page = Page::Checking {
                    name: shown,
                    saving: false,
                };
            }
            Opening::Saving => {
                self.apps.card.page = Page::Checking {
                    name: shown,
                    saving: true,
                };
            }
            Opening::Ask(info) => match &mut self.apps.card.page {
                Page::Ask(a)
                    if a.info.app.id == info.app.id
                        && a.info.fingerprint == info.fingerprint
                        && a.info.saved_data == info.saved_data =>
                {
                    a.refresh(info, now);
                }
                page => {
                    // After Allow the node asks again: it found saved data it did not expect.
                    // The owner gets the pages again, from the first, with the question.
                    let again = matches!(page, Page::Checking { saving: true, .. })
                        || matches!(page, Page::Ask(a) if a.info.saved_data.is_none()
                            && info.saved_data.is_some());
                    let mut ask = Ask::new(info, now);
                    ask.again = again;
                    ask.layout();
                    *page = Page::Ask(Box::new(ask));
                }
            },
            Opening::Failed(f) => {
                self.apps.card.trying = None;
                self.apps.card.page = Page::None;
                self.card_failed(node, &shown, f);
            }
        }
    }

    fn card_failed(&mut self, node: &mut dyn UiNode, name: &str, f: OpenFail) {
        let now = self.now_ms;
        match f {
            OpenFail::WifiOn => {
                let _ = node.app_cmd(AppCmd::Cancel);
                self.open_card_dialog(CardDialog::WifiOn);
            }
            OpenFail::ListFull => {
                let _ = node.app_cmd(AppCmd::Cancel);
                self.open_card_dialog(CardDialog::ListFull);
            }
            OpenFail::NotSaved => {
                let _ = node.app_cmd(AppCmd::Cancel);
                self.show_toast(None, "Could not save", "App not opened.", true);
            }
            f => {
                // The page stays until a key; then the node is told.
                self.apps.card.cancel_on_close = true;
                self.app_not_opened(name, card_apps::fail_text(f), now);
            }
        }
    }

    /// What the page does when the user left the section or something needs the screen.
    fn card_leave(&mut self, node: &mut dyn UiNode) {
        let page = &self.apps.card.page;
        if !matches!(page, Page::Checking { .. } | Page::Ask(_)) {
            return;
        }
        let here = self.screen == Screen::Section(Section::Apps) && self.chat.is_none();
        if self.app_must_yield() || !here {
            self.apps.card.page = Page::None;
            self.apps.card.trying = None;
            let _ = node.app_cmd(AppCmd::Cancel);
        }
    }

    /// Drops the app that is being opened, if one is.
    pub(super) fn card_give_up(&mut self) {
        let c = &mut self.apps.card;
        if matches!(c.page, Page::Checking { .. } | Page::Ask(_)) {
            c.page = Page::None;
            c.trying = None;
            c.queue.push(AppCmd::Cancel);
        }
    }

    // ---- opening ------------------------------------------------------------------------------------

    /// Opens a card app by its id: the sheet that says why not, or the node's flow. The app that runs in
    /// the background comes back instead, whatever the card holds now. While another one does, the user is
    /// asked first.
    fn card_open(&mut self, id: &str) {
        if self.apps.card.is_kept(id) {
            self.back_show();
            return;
        }
        let Some(app) = self.apps.card.app(id).cloned() else {
            return;
        };
        if let CardAppState::Broken(b) = app.state {
            self.open_card_dialog(CardDialog::explain(&app, b));
            return;
        }
        if self.apps.card.wifi {
            self.open_card_dialog(CardDialog::WifiOn);
            return;
        }
        if !self.app_may_open() {
            self.show_toast(None, "App not opened", "Finish or close this first.", true);
            return;
        }
        if let Some(kept) = &self.apps.card.kept {
            let d = CardDialog::Replace {
                id: app.id.clone(),
                first: kept.name.clone(),
                name: heapless::String::try_from(display_name(&app)).unwrap_or_default(),
            };
            self.open_card_dialog(d);
            return;
        }
        self.card_open_now(&app);
    }

    /// Asks the node to open `app`, whatever runs in the background: that one is closed when this one
    /// is about to start.
    fn card_open_now(&mut self, app: &CardApp) {
        let Some(app_id) = crate::model::AppId::new(app.id.as_bytes()) else {
            return;
        };
        let name = display_name(app);
        let c = &mut self.apps.card;
        c.trying = Some((app.id.clone(), app.name.clone()));
        c.page = Page::Checking {
            name: heapless::String::try_from(name).unwrap_or_default(),
            saving: false,
        };
        c.queue.push(AppCmd::Open(app_id));
    }

    /// Shows a sheet.
    fn open_card_dialog(&mut self, d: CardDialog) {
        let sel = d.default_sel();
        self.sheet = Some(Sheet::Card {
            dialog: Box::new(d),
            sel,
        });
    }

    /// What a button of a card sheet does.
    pub(super) fn card_dialog_do(&mut self, d: CardDialog, i: usize) {
        match (d.act(i), d) {
            (CardAct::Close, _) => {}
            (CardAct::OpenAllowed, _) => {
                self.apps.card.page = Page::Allowed(AllowedList::default());
            }
            (CardAct::Replace, CardDialog::Replace { id, .. }) => {
                // The app may have come to the front or gone since.
                if self.apps.card.is_kept(&id) {
                    self.back_show();
                } else if let Some(app) = self.apps.card.app(&id).cloned() {
                    self.card_open_now(&app);
                }
            }
            (CardAct::Stop, CardDialog::Stop { id, .. }) => {
                if let Some(a) = crate::model::AppId::new(id.as_bytes()) {
                    self.apps.card.queue.push(AppCmd::Revoke(a));
                }
            }
            (CardAct::Delete, CardDialog::Delete { id, .. }) => {
                if let Some(a) = crate::model::AppId::new(id.as_bytes()) {
                    self.apps.card.queue.push(AppCmd::DeleteData(a));
                }
            }
            _ => {}
        }
    }

    /// Opens the details page of the app `id`.
    fn card_details(&mut self, id: &str, from_allowed: bool) {
        let c = &mut self.apps.card;
        if c.app(id).is_none() && c.approval(id).is_none() {
            return;
        }
        let d = Details::new(c, id, from_allowed);
        if c.approval(id).is_some()
            && let Some(a) = crate::model::AppId::new(id.as_bytes())
        {
            c.queue.push(AppCmd::DataSize(a));
        }
        c.page = Page::Details(Box::new(d));
    }

    // ---- keys ----------------------------------------------------------------------------------------

    /// Whether a page lies over the list.
    pub(crate) fn card_page_active(&self) -> bool {
        !matches!(self.apps.card.page, Page::None)
    }

    /// One key or trackball event of the Apps section, when it is the card's. Returns whether it was.
    pub(super) fn card_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) -> bool {
        let _ = node;
        match &self.apps.card.page {
            Page::None => self.card_list_input(ev),
            Page::Details(_) => {
                self.card_details_input(ev);
                true
            }
            Page::Allowed(_) => {
                self.card_allowed_input(ev);
                true
            }
            Page::Checking { .. } => {
                if matches!(
                    ev,
                    InputEvent::Key(Key::Backspace) | InputEvent::Ball { dx: ..0, .. }
                ) {
                    self.card_back();
                }
                true
            }
            Page::Ask(_) => {
                self.card_ask_input(ev);
                true
            }
        }
    }

    fn card_list_input(&mut self, ev: InputEvent) -> bool {
        let Some(row) = self.apps.focused() else {
            return false;
        };
        let go = matches!(
            ev,
            InputEvent::Click | InputEvent::Key(Key::Enter) | InputEvent::Ball { dx: 1.., .. }
        );
        let details = matches!(ev, InputEvent::Key(Key::Char(b'd' | b'D')));
        let close = matches!(ev, InputEvent::Key(Key::Char(b'x' | b'X')));
        match row {
            Row::Built(_) => false,
            Row::Kept if go => {
                self.back_show();
                true
            }
            Row::Kept if close => {
                self.back_close();
                true
            }
            Row::Kept if details => {
                self.back_details();
                true
            }
            Row::Allowed if go => {
                self.apps.card.page = Page::Allowed(AllowedList::default());
                true
            }
            Row::Card(n) if go || details => {
                let Some(app) = self.apps.card.apps.get(n) else {
                    return true;
                };
                let id = app.id.clone();
                if details {
                    self.card_details(&id, false);
                } else {
                    self.card_open(&id);
                }
                true
            }
            Row::Status(Status::Unreadable) if go => {
                self.open_storage();
                true
            }
            Row::Kept | Row::Allowed | Row::Card(_) | Row::Status(_) => false,
        }
    }

    /// Opens the details page of the app that runs in the background.
    fn back_details(&mut self) {
        if let Some(id) = self.apps.card.kept.as_ref().map(|k| k.run().id) {
            self.card_details(id.as_str(), false);
        }
    }

    fn card_details_input(&mut self, ev: InputEvent) {
        let Page::Details(d) = &self.apps.card.page else {
            return;
        };
        let acts = card_apps::actions(&self.apps.card, &d.id).len();
        match ev {
            InputEvent::Ball { dy, .. } if dy != 0 => {
                if let Page::Details(d) = &mut self.apps.card.page {
                    d.step(isize::from(dy.signum()), acts);
                }
            }
            InputEvent::Ball { dx, .. } if dx < 0 => self.card_back(),
            InputEvent::Key(Key::Backspace) => self.card_back(),
            InputEvent::Click | InputEvent::Key(Key::Enter) | InputEvent::Ball { dx: 1.., .. } => {
                self.card_details_act(None);
            }
            _ => {}
        }
    }

    /// Does the action row that is lit, or row `i` (a touch).
    pub(super) fn card_details_act(&mut self, i: Option<usize>) {
        let c = &self.apps.card;
        let Page::Details(d) = &c.page else {
            return;
        };
        let id = d.id.clone();
        let Some(sel) = i.or(d.sel) else {
            return;
        };
        let Some((act, _)) = card_apps::actions(c, &id).get(sel).copied() else {
            return;
        };
        let name: heapless::String<24> = {
            let n = match (c.app(&id), c.approval(&id)) {
                (Some(a), _) => display_name(a),
                (None, Some(a)) => allowed_name(a),
                (None, None) => id.as_str(),
            };
            heapless::String::try_from(n).unwrap_or_default()
        };
        let bytes = c.approval(&id).and_then(|a| a.data_bytes).unwrap_or(0);
        if let Page::Details(d) = &mut self.apps.card.page {
            d.sel = Some(sel);
        }
        match act {
            Act::Open { .. } => self.card_open(&id),
            Act::Return => self.back_show(),
            Act::Shut => self.back_close(),
            Act::Stop => self.open_card_dialog(CardDialog::Stop { id, name }),
            Act::Delete => self.open_card_dialog(CardDialog::Delete { id, name, bytes }),
        }
    }

    fn card_allowed_input(&mut self, ev: InputEvent) {
        let total = self.apps.card.allowed.len();
        let Page::Allowed(a) = &mut self.apps.card.page else {
            return;
        };
        match ev {
            InputEvent::Ball { dy, .. } if dy != 0 => a.step(isize::from(dy.signum()), total),
            InputEvent::Ball { dx, .. } if dx < 0 => self.card_back(),
            InputEvent::Key(Key::Backspace) => self.card_back(),
            InputEvent::Click | InputEvent::Key(Key::Enter) | InputEvent::Ball { dx: 1.., .. } => {
                self.card_allowed_open(None);
            }
            _ => {}
        }
    }

    /// Opens the details of the approval that is lit, or row `i` (a touch).
    pub(super) fn card_allowed_open(&mut self, i: Option<usize>) {
        let Page::Allowed(a) = &mut self.apps.card.page else {
            return;
        };
        if let Some(i) = i {
            a.sel = i;
        }
        let Some(id) = self.apps.card.allowed.get(a.sel).map(|a| a.id.clone()) else {
            return;
        };
        self.card_details(&id, true);
    }

    fn card_ask_input(&mut self, ev: InputEvent) {
        let now = self.now_ms;
        let Page::Ask(a) = &mut self.apps.card.page else {
            return;
        };
        let out = a.input(ev, now);
        self.card_ask_out(out);
    }

    /// Presses button `i` of the approval page (a touch).
    pub(super) fn card_ask_press(&mut self, i: usize) {
        let now = self.now_ms;
        let Page::Ask(a) = &mut self.apps.card.page else {
            return;
        };
        a.sel = i;
        let out = a.press(i, now);
        self.card_ask_out(out);
    }

    fn card_ask_out(&mut self, out: Out) {
        match out {
            Out::Stay => {}
            Out::Cancel => {
                self.apps.card.page = Page::None;
                self.apps.card.trying = None;
                self.apps.card.queue.push(AppCmd::Cancel);
            }
            Out::Allow { delete_data } => {
                // The page does not wait for the node: a second press finds none.
                let name = match &self.apps.card.page {
                    Page::Ask(a) => a.info.app.name.clone(),
                    _ => heapless::String::new(),
                };
                self.apps.card.page = Page::Checking { name, saving: true };
                self.apps.card.queue.push(AppCmd::Allow { delete_data });
            }
        }
    }

    /// One step back from the page over the list.
    pub(crate) fn card_back(&mut self) {
        let now = self.now_ms;
        let c = &mut self.apps.card;
        match &mut c.page {
            // The choice is being saved: nothing the user does changes that.
            Page::None | Page::Checking { saving: true, .. } => {}
            // Reading the app, or waiting for the last one's save, can take long.
            Page::Checking { saving: false, .. } => {
                c.page = Page::None;
                c.trying = None;
                c.queue.push(AppCmd::Cancel);
            }
            Page::Details(d) => {
                c.page = if d.from_allowed {
                    Page::Allowed(AllowedList::default())
                } else {
                    Page::None
                };
            }
            Page::Allowed(_) => c.page = Page::None,
            Page::Ask(a) => {
                let out = a.back(now);
                self.card_ask_out(out);
            }
        }
    }

    // ---- touch ---------------------------------------------------------------------------------------

    /// What a touch lands on, when a page lies over the list or a card row has a box of its own.
    pub(super) fn card_hit(&self, x: u16, y: u16) -> Option<Hit> {
        let (xi, yi) = (i32::from(x), i32::from(y));
        match &self.apps.card.page {
            Page::None => {
                let top = self.apps.top;
                let shown = self
                    .apps
                    .rows
                    .len()
                    .saturating_sub(top)
                    .min(crate::theme::ROWS);
                let i = (0..shown).find(|&n| crate::screens::apps::row_rect(n).contains(xi, yi))?;
                let row = top + i;
                let r = crate::screens::apps::row_rect(i);
                if self.apps.row(row) == Some(Row::Kept) {
                    return card_apps::close_rect(r)
                        .contains(xi, yi)
                        .then_some(Hit::Close);
                }
                let Some(Row::Card(n)) = self.apps.row(row) else {
                    return None;
                };
                let app = self.apps.card.apps.get(n)?;
                (card_apps::has_info(app)
                    && card_apps::info_rect(crate::screens::apps::row_rect(i)).contains(xi, yi))
                .then_some(Hit::Info(row))
            }
            Page::Details(d) => (0..)
                .map_while(|i| card_apps::act_rect(d, i).map(|r| (i, r)))
                .find(|(_, r)| r.contains(xi, yi))
                .map(|(i, _)| Hit::Act(i)),
            Page::Allowed(a) => {
                let shown = self
                    .apps
                    .card
                    .allowed
                    .len()
                    .saturating_sub(a.top)
                    .min(crate::theme::ROWS);
                let n = (0..shown).find(|&n| crate::screens::apps::row_rect(n).contains(xi, yi))?;
                Some(Hit::Allowed(a.top + n))
            }
            Page::Ask(_) => Ask::hit(x, y).map(Hit::Button),
            Page::Checking { .. } => None,
        }
    }

    /// A tap on what [`Ui::card_hit`] found.
    pub(super) fn card_tap(&mut self, h: Hit) {
        match h {
            Hit::Info(row) => {
                if let Some(Row::Card(n)) = self.apps.row(row)
                    && let Some(app) = self.apps.card.apps.get(n)
                {
                    self.apps.sel = row;
                    let id = app.id.clone();
                    self.card_details(&id, false);
                }
            }
            Hit::Act(i) => self.card_details_act(Some(i)),
            Hit::Allowed(i) => self.card_allowed_open(Some(i)),
            Hit::Button(i) => self.card_ask_press(i),
            Hit::Close => self.back_close(),
        }
    }

    /// A tap on list row `row`, when it is a card row.
    pub(super) fn card_tap_row(&mut self, row: usize) -> bool {
        match self.apps.row(row) {
            Some(Row::Built(_)) | None => false,
            Some(r) => {
                self.apps.sel = row;
                self.apps.follow();
                match r {
                    Row::Kept => self.back_show(),
                    Row::Allowed => {
                        self.apps.card.page = Page::Allowed(AllowedList::default());
                    }
                    Row::Card(n) => {
                        if let Some(app) = self.apps.card.apps.get(n) {
                            let id = app.id.clone();
                            self.card_open(&id);
                        }
                    }
                    Row::Status(Status::Unreadable) => self.open_storage(),
                    _ => {}
                }
                true
            }
        }
    }

    /// A drag on the list or the list of approvals: scrolls whole rows.
    pub(super) fn card_drag_list(&mut self, rows: isize) {
        match &mut self.apps.card.page {
            Page::Allowed(a) => {
                let max = self
                    .apps
                    .card
                    .allowed
                    .len()
                    .saturating_sub(crate::theme::ROWS);
                a.top = a.top.saturating_add_signed(rows).min(max);
            }
            Page::None => self.apps.scroll(rows),
            _ => {}
        }
    }

    /// A drag on a page that scrolls by lines.
    pub(super) fn card_drag_page(&mut self, px: i32) {
        let now = self.now_ms;
        match &mut self.apps.card.page {
            Page::Details(d) => d.scroll(px),
            Page::Ask(a) => a.scroll(px, now),
            _ => {}
        }
    }

    // ---- time ----------------------------------------------------------------------------------------

    /// Whether the page that decides lets this input through. Called before anything else sees it.
    /// Input that does not count restarts the quiet time, and a touch that began early does nothing
    /// when it lifts.
    pub(super) fn card_gate_blocks(&mut self, ev: InputEvent) -> bool {
        if !self.screen_on {
            return false;
        }
        let now = self.now_ms;
        let has_gesture = self.gesture.is_some();
        let Page::Ask(a) = &mut self.apps.card.page else {
            return false;
        };
        if !a.gated() {
            a.gate.note(now);
            return false;
        }
        // The rest of a touch that counted at its start counts too.
        if let InputEvent::Touch { phase, .. } = ev
            && phase != TouchPhase::Down
            && has_gesture
        {
            a.gate.note(now);
            return false;
        }
        let ready = a.gate.ready(now);
        a.gate.note(now);
        if !ready {
            self.gesture = None;
        }
        !ready
    }

    /// The screen was dark and is lit, by the user or by a message: a page that decides counts from
    /// now on.
    pub(super) fn card_relight(&mut self) {
        let now = self.now_ms;
        if let Some(p) = self.prompt.as_mut() {
            p.woke(now);
        }
        if let Page::Ask(a) = &mut self.apps.card.page {
            a.gate.relight(now);
        }
    }

    /// When the page that decides starts to count input, if it does not yet.
    pub(super) fn card_deadline(&self) -> Option<u32> {
        let Page::Ask(a) = &self.apps.card.page else {
            return None;
        };
        (a.gated() && !a.gate.ready(self.now_ms)).then(|| a.gate.open_at())
    }

    /// The page about an app that did not open was closed: tells the node.
    pub(super) fn card_page_closed(&mut self, node: &mut dyn UiNode) {
        if core::mem::take(&mut self.apps.card.cancel_on_close) {
            let _ = node.app_cmd(AppCmd::Cancel);
            if self.apps.card.opening != Opening::None {
                self.apps.card.opening = Opening::None;
            }
        }
    }
}

#[cfg(test)]
impl Ui {
    /// Whether the screen is lit.
    pub(crate) fn screen_lit(&self) -> bool {
        self.screen_on
    }

    /// The card sheet that is up, and its lit button.
    pub(crate) fn card_dialog(&self) -> Option<(CardDialog, usize)> {
        match &self.sheet {
            Some(Sheet::Card { dialog, sel }) => Some(((**dialog).clone(), *sel)),
            _ => None,
        }
    }
}
