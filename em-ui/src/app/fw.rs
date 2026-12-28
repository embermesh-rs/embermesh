//! The firmware-update glue of the UI: reading the node's [`UpdateView`], the decision sheet
//! that pops up over any screen, the update page and form inside the Apps section, and the
//! toasts, status bar mark and shade row that show progress elsewhere.
//!
//! What stays true everywhere:
//!
//! * The UI reads the view at every sync and uses it only when its `rev` moved; countdowns
//!   count down here between readings.
//! * A verified image waits for the user. The decision sheet opens by itself over whatever is on
//!   screen, and lights a dark screen for it (an upload takes long enough for the screen to time
//!   out, and an image that needs a typed code is discarded unseen after two minutes). While a
//!   sheet with such a countdown is up, the screen stays lit. If the user is typing (a chat draft, a quick reply, an editor, a filter, the update
//!   form, a passphrase), it waits until the input has been quiet for [`TYPING_IDLE_MS`]; the
//!   drafts are not touched, so none is lost.
//! * While the sheet is up it takes every key and touch, no other toast is drawn over it, and a
//!   tap outside it does nothing.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::format::fmt;
use crate::input::{InputEvent, Key};
use crate::model::UiNode;
use crate::paint::Paint;
use crate::screens::apps::Open;
use crate::screens::fwsheet::{self, Ask, AskKind, Decide, FwSheet, QrSheet, SheetOut};
use crate::screens::update::{self, Out, Row};
use crate::update::{Decision, UpdateCmd, UpdateErr, UpdateState, UpdateView};

use super::{HomeFocus, REFUSED_FLASH_MS, Screen, Section, Ui};

/// How long input must be quiet before the decision sheet opens over typing.
pub const TYPING_IDLE_MS: u32 = 3_000;
/// How long a failure toast stays, ms.
pub const FAIL_TOAST_MS: u32 = 6_000;

/// The update state of the UI.
#[derive(Clone, Debug, Default)]
pub(crate) struct Fw {
    /// The last view read, when the node has an update flow.
    pub view: Option<UpdateView>,
    /// When it was read (the UI's ms clock): countdowns count from here.
    pub at_ms: u32,
    /// The sheet over the screen.
    pub sheet: Option<FwSheet>,
    /// The user answered the sheet of the image now waiting; do not open it again.
    pub decided: bool,
}

/// What the shade's firmware row says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadeRow {
    /// Progress: percent when known.
    Progress(Option<u8>),
    /// An image waits for a decision.
    Confirm,
}

impl Ui {
    /// True while a firmware sheet (the decision or a question) is up.
    pub fn fw_sheet_open(&self) -> bool {
        self.fw.sheet.is_some()
    }

    /// The decision sheet, while it is up.
    pub fn fw_decision(&self) -> Option<&Decide> {
        match &self.fw.sheet {
            Some(FwSheet::Decide(d)) => Some(d),
            _ => None,
        }
    }

    /// The update view as last read.
    pub fn fw_view(&self) -> Option<&UpdateView> {
        self.fw.view.as_ref()
    }

    /// What the shade's firmware row shows now, if there is one.
    pub fn fw_shade_row(&self) -> Option<ShadeRow> {
        match &self.fw.view.as_ref()?.state {
            UpdateState::Checking | UpdateState::Verifying => Some(ShadeRow::Progress(None)),
            UpdateState::Receiving { got, total, .. } => Some(ShadeRow::Progress(
                (*total > 0).then(|| update::percent(*got, *total)),
            )),
            UpdateState::AwaitDecision(_) => Some(ShadeRow::Confirm),
            _ => None,
        }
    }

    /// The words of the shade's firmware row, and its bar's percent.
    pub(super) fn fw_shade_text(&self, row: ShadeRow) -> (heapless::String<32>, Option<u8>) {
        match row {
            ShadeRow::Progress(Some(p)) => (fmt!(32, "Firmware {p}%"), Some(p)),
            ShadeRow::Progress(None) => (fmt!(32, "Firmware: working..."), None),
            ShadeRow::Confirm => {
                let left = match &self.fw.view.as_ref().map(|v| &v.state) {
                    Some(UpdateState::AwaitDecision(img)) => {
                        fwsheet::left_now(img.left_s, self.fw.at_ms, self.now_ms)
                    }
                    _ => None,
                };
                match left {
                    Some(s) => (fmt!(32, "Firmware: confirm {}", fwsheet::mmss(s)), None),
                    None => (fmt!(32, "Firmware: confirm"), None),
                }
            }
        }
    }

    /// The status bar's firmware mark.
    pub(super) fn fw_mark(&self) -> heapless::String<8> {
        self.fw
            .view
            .as_ref()
            .map(update::bar_mark)
            .unwrap_or_default()
    }

    // ---- reading the node ---------------------------------------------------------------------

    /// Reads the node's update view, and follows it when its revision moved.
    pub(super) fn fw_sync(&mut self, node: &dyn UiNode) {
        let new = node.update_view();
        self.fw_apply(new);
    }

    fn fw_apply(&mut self, new: Option<UpdateView>) {
        let now = self.now_ms;
        let same = match (&self.fw.view, &new) {
            (Some(a), Some(b)) => a.rev == b.rev,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        let old_stage = self.fw.view.as_ref().map(|v| update::stage(&v.state));
        let new_stage = new.as_ref().map(|v| update::stage(&v.state));
        let present_changed = old_stage.is_some() != new_stage.is_some();
        if let Some(v) = &new {
            match &v.state {
                UpdateState::Failed {
                    reason,
                    http_status,
                } if old_stage != new_stage => {
                    let _ = http_status;
                    self.fw_toast("Update failed", reason.short(), true, FAIL_TOAST_MS);
                }
                UpdateState::Activated { version } if old_stage != new_stage => {
                    let t = fmt!(
                        48,
                        "{} boots at next restart",
                        fwsheet::clean::<24>(version)
                    );
                    self.fw_toast("Update ready", &t, false, crate::screens::overlay::TOAST_MS);
                }
                _ => {}
            }
            // The window closed itself for a reason the user should know (a toast when it
            // happens, not for a view read the first time).
            if let Some(why) = v.web_closed
                && let Some(old) = &self.fw.view
                && old.web_closed != Some(why)
            {
                self.fw_toast("Web upload closed", why.short(), true, FAIL_TOAST_MS);
            }
        }
        // The decision sheet follows the image it was opened for, and goes when it is gone.
        // The QR code goes as soon as the address it shows is no longer the window's.
        let mut close = false;
        match self.fw.sheet.as_mut() {
            Some(FwSheet::Decide(d)) => match new.as_ref().map(|v| &v.state) {
                Some(UpdateState::AwaitDecision(img)) if img.sha256 == d.img.sha256 => {
                    d.set_left(img.left_s, now);
                }
                _ => close = true,
            },
            Some(FwSheet::Qr(q)) => {
                let web = new.as_ref().and_then(|v| v.web.as_ref());
                close = web.is_none_or(|w| w.url != q.url);
            }
            _ => {}
        }
        if close {
            self.fw.sheet = None;
        }
        if new_stage != Some(5) {
            self.fw.decided = false;
        }
        self.fw.view = new;
        self.fw.at_ms = now;
        if present_changed {
            self.apps.probe = true;
        }
        match self.apps.open.as_mut() {
            Some(Open::Firmware(_)) if self.fw.view.is_none() => self.apps.open = None,
            Some(Open::SystemInfo(st)) => st.at_ms = None,
            _ => {}
        }
        // A form that was open is gone with the view that fed it.
        self.fw_follow();
    }

    /// A toast with its own length.
    fn fw_toast(&mut self, title: &str, text: &str, error: bool, ms: u32) {
        self.show_toast(None, title, text, error);
        if let Some(t) = self.toast.as_mut() {
            t.until_ms = self.now_ms.wrapping_add(ms);
        }
    }

    // ---- the decision sheet over everything -------------------------------------------------------

    /// Whether the user is in a text context that a pop-up must not interrupt at once.
    fn fw_typing(&self) -> bool {
        if self.quick.is_some() || self.edit.is_some() || self.pass.active {
            return true;
        }
        if let Some(chat) = &self.chat {
            return chat.focus == crate::screens::chat::Focus::Compose;
        }
        if self.screen == Screen::Home && matches!(self.home_focus, HomeFocus::Strip(_)) {
            return false;
        }
        match self.screen {
            Screen::Section(s) if s.is_list() && s != Section::Storage => {
                !self.lists[s.list_index()].filter.is_empty()
            }
            Screen::Section(Section::Apps) => {
                matches!(&self.apps.open, Some(Open::Firmware(st)) if st.form.is_some())
            }
            _ => false,
        }
    }

    /// Opens the decision sheet when an image waits and the moment is right. It replaces the
    /// QR code (the upload the code was for has arrived), never another sheet. A dark screen
    /// is lit for it (as a message wakes it, nothing is marked read); nobody types with the
    /// screen dark, so the sheet opens at once.
    pub(super) fn fw_pump(&mut self) {
        let other = self
            .fw
            .sheet
            .as_ref()
            .is_some_and(|s| !matches!(s, FwSheet::Qr(_)));
        if other || self.fw.decided || self.splash {
            return;
        }
        let Some(UpdateState::AwaitDecision(img)) = self.fw.view.as_ref().map(|v| &v.state) else {
            return;
        };
        if !self.screen_on {
            let img = img.clone();
            self.light_up();
            self.fw.sheet = Some(FwSheet::Decide(Box::new(Decide::new(img, self.now_ms))));
            self.shade = None;
            self.hold = None;
            return;
        }
        if self.fw_typing() && self.now_ms.wrapping_sub(self.last_input_ms) < TYPING_IDLE_MS {
            return;
        }
        let d = Decide::new(img.clone(), self.now_ms);
        self.fw.sheet = Some(FwSheet::Decide(Box::new(d)));
        self.shade = None;
        self.hold = None;
    }

    /// A decision sheet with a countdown is up: the screen must not time out under it, or the
    /// image would be discarded unseen.
    pub(super) fn fw_holds_screen(&self) -> bool {
        matches!(&self.fw.sheet, Some(FwSheet::Decide(d)) if d.img.left_s.is_some())
    }

    /// Opens the decision sheet now, at the user's request.
    pub(crate) fn fw_review(&mut self) {
        self.fw.decided = false;
        self.fw.sheet = None;
        if let Some(UpdateState::AwaitDecision(img)) = self.fw.view.as_ref().map(|v| &v.state) {
            let d = Decide::new(img.clone(), self.now_ms);
            self.fw.sheet = Some(FwSheet::Decide(Box::new(d)));
            self.shade = None;
        }
    }

    /// The next time the firmware parts need a tick.
    pub(super) fn fw_deadline(&self) -> Option<u32> {
        let mut best: Option<u32> = None;
        let now = self.now_ms;
        let mut offer = |d: u32| {
            if best.is_none_or(|b| d.wrapping_sub(now) < b.wrapping_sub(now)) {
                best = Some(d);
            }
        };
        let v = self.fw.view.as_ref()?;
        let next_second = |at: u32| {
            let s = now.wrapping_sub(at) / 1000;
            at.wrapping_add((s + 1) * 1000)
        };
        if let UpdateState::AwaitDecision(_) = &v.state
            && self.fw.sheet.is_none()
            && !self.fw.decided
            && self.fw_typing()
        {
            offer(self.last_input_ms.wrapping_add(TYPING_IDLE_MS));
        }
        if let Some(FwSheet::Decide(d)) = &self.fw.sheet
            && d.img.left_s.is_some()
        {
            offer(next_second(d.left_at_ms));
        }
        let counting = v.web.is_some() || (!v.confirmed && v.confirm_left_s.is_some());
        if counting && self.fw_page_visible() {
            offer(next_second(self.fw.at_ms));
        }
        best
    }

    /// The status page of the update app is what the user sees.
    fn fw_page_visible(&self) -> bool {
        self.screen_on
            && !self.splash
            && self.screen == Screen::Section(Section::Apps)
            && self.chat.is_none()
            && !self.pass.active
            && matches!(&self.apps.open, Some(Open::Firmware(_)))
    }

    /// A key or trackball event for the sheet.
    pub(super) fn fw_sheet_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let now = self.now_ms;
        let out = match self.fw.sheet.as_mut() {
            Some(FwSheet::Decide(d)) => d.input(ev, now),
            Some(FwSheet::Ask(a)) => a.input(ev),
            Some(FwSheet::Qr(q)) => q.input(ev),
            None => return,
        };
        self.fw_sheet_out(out, node);
    }

    /// A tap on slot `i` of the sheet.
    pub(super) fn fw_sheet_tap(&mut self, i: usize, node: &mut dyn UiNode) {
        let now = self.now_ms;
        let out = match self.fw.sheet.as_mut() {
            Some(FwSheet::Decide(d)) => d.tap(i, now),
            Some(FwSheet::Ask(a)) => {
                a.sel = i.min(1);
                a.input(InputEvent::Key(Key::Enter))
            }
            Some(FwSheet::Qr(q)) => q.input(InputEvent::Click),
            None => return,
        };
        self.fw_sheet_out(out, node);
    }

    /// A touch going down on slot `i`: the focus follows, once the guard is over.
    pub(super) fn fw_sheet_press(&mut self, i: usize) {
        let now = self.now_ms;
        match self.fw.sheet.as_mut() {
            Some(FwSheet::Decide(d)) if now.wrapping_sub(d.at_ms) < fwsheet::GUARD_MS => {}
            Some(s) => s.set_focus(i),
            None => {}
        }
    }

    fn fw_sheet_out(&mut self, out: SheetOut, node: &mut dyn UiNode) {
        match out {
            SheetOut::Stay | SheetOut::Reject(_) => {}
            SheetOut::Decide(d) => self.fw_decide(d, node),
            // Put away undecided; it opens again on request (`fw_review`), not by itself.
            SheetOut::Dismiss => {
                self.fw.sheet = None;
                self.fw.decided = true;
            }
            SheetOut::No => self.fw.sheet = None,
            SheetOut::Yes => {
                let Some(FwSheet::Ask(Ask { kind, .. })) = self.fw.sheet.take() else {
                    return;
                };
                match kind {
                    AskKind::Restart(_) => {
                        self.fw_cmd(UpdateCmd::Restart, node);
                    }
                    AskKind::Older { .. } | AskKind::Same(_) => {
                        self.fw_cmd(UpdateCmd::InstallAnyway, node);
                    }
                    AskKind::DiscardStaged => {
                        self.fw_cmd(UpdateCmd::DiscardStaged, node);
                    }
                    AskKind::DiscardChanges => {
                        if let Some(Open::Firmware(st)) = self.apps.open.as_mut() {
                            st.close_form();
                        }
                    }
                }
            }
        }
    }

    fn fw_decide(&mut self, d: Decision, node: &mut dyn UiNode) {
        let Some(FwSheet::Decide(sheet)) = self.fw.sheet.as_ref() else {
            return;
        };
        let cmd = UpdateCmd::Decide {
            decision: d,
            sha256: sheet.img.sha256,
        };
        match node.update_cmd(cmd) {
            Ok(()) => {
                self.fw.sheet = None;
                self.fw.decided = true;
            }
            Err(UpdateErr::WrongCode) => {
                if let Some(FwSheet::Decide(s)) = self.fw.sheet.as_mut() {
                    s.code.clear();
                    s.miss = true;
                }
            }
            Err(e) => {
                self.fw.sheet = None;
                self.fw.decided = true;
                self.fw_toast("Update", e.text(), true, FAIL_TOAST_MS);
            }
        }
        self.fw_sync(node);
    }

    /// Sends a command; a refusal shows as a toast. Returns whether it was accepted.
    pub(super) fn fw_cmd(&mut self, cmd: UpdateCmd, node: &mut dyn UiNode) -> bool {
        let hotspot = matches!(cmd, UpdateCmd::Hotspot(_));
        let r = node.update_cmd(cmd);
        let ok = r.is_ok();
        if let Err(e) = r {
            if hotspot
                && e == UpdateErr::Unavailable
                && let Some(Open::Firmware(st)) = self.apps.open.as_mut()
            {
                st.hotspot_na = true;
            }
            self.fw_toast("Update", e.text(), true, REFUSED_FLASH_MS);
        } else if hotspot && let Some(Open::Firmware(st)) = self.apps.open.as_mut() {
            st.hotspot_na = false;
        }
        self.fw_sync(node);
        ok
    }

    // ---- the page -------------------------------------------------------------------------------

    /// Opens the update app from anywhere in the Apps section or System info.
    pub(crate) fn open_firmware(&mut self) {
        if self.fw.view.is_none() {
            return;
        }
        self.quick = None;
        self.screen = Screen::Section(Section::Apps);
        self.apps.open = Some(Open::new(crate::screens::apps::BuiltIn::Firmware));
        self.fw_follow();
    }

    /// The rows of the page now shown, its first row and its focus; `None` when it is not open.
    pub(crate) fn fw_page(&self) -> Option<(Vec<Row>, usize, usize)> {
        let Some(Open::Firmware(st)) = &self.apps.open else {
            return None;
        };
        let v = self.fw.view.as_ref()?;
        Some(match &st.form {
            Some(f) => (f.rows(&v.settings), f.top, f.focus),
            None => (
                update::status_rows(v, st, self.now_ms, self.fw.at_ms),
                st.top,
                st.focus,
            ),
        })
    }

    /// Keeps the page's focus and scroll right for the rows it has now.
    pub(super) fn fw_follow(&mut self) {
        if !matches!(&self.apps.open, Some(Open::Firmware(_))) {
            return;
        }
        let Some(v) = self.fw.view.clone() else {
            return;
        };
        let (now, at) = (self.now_ms, self.fw.at_ms);
        let Some(Open::Firmware(st)) = self.apps.open.as_mut() else {
            return;
        };
        if let Some(f) = st.form.as_mut() {
            let rows = f.rows(&v.settings);
            f.focus = f.focus.min(rows.len().saturating_sub(1));
            f.top = update::fit_top(&rows, f.top, f.focus);
        } else {
            let rows = update::status_rows(&v, st, now, at);
            st.follow(&rows, update::stage(&v.state));
        }
    }

    /// One key or trackball event on the page.
    pub(super) fn fw_page_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let Some(v) = self.fw.view.clone() else {
            self.apps.open = None;
            return;
        };
        let (now, at) = (self.now_ms, self.fw.at_ms);
        let Some(Open::Firmware(st)) = self.apps.open.as_mut() else {
            return;
        };
        let out = if st.form.is_some() {
            st.form_input(ev, &v)
        } else {
            let rows = update::status_rows(&v, st, now, at);
            st.input(ev, &rows, &v)
        };
        self.fw_out(out, node, &v);
    }

    /// Carries out what the page asked for.
    fn fw_out(&mut self, out: Out, node: &mut dyn UiNode, v: &UpdateView) {
        match out {
            Out::Stay => {}
            Out::Back => self.fw_back(),
            Out::Cmd(cmd) => {
                let save = matches!(cmd, UpdateCmd::SaveSettings { .. });
                let ok = self.fw_cmd(cmd, node);
                if save
                    && ok
                    && let Some(Open::Firmware(st)) = self.apps.open.as_mut()
                {
                    st.close_form();
                }
            }
            Out::Ask(kind) => self.fw.sheet = Some(FwSheet::Ask(Ask::new(kind))),
            Out::Review => self.fw_review(),
            Out::Qr => {
                if let Some(w) = v.web.as_ref().filter(|w| !w.url.is_empty()) {
                    self.fw.sheet = Some(FwSheet::Qr(Box::new(QrSheet::new(w))));
                }
            }
            Out::Reject(text) => self.flash_msg(text, true, REFUSED_FLASH_MS),
            Out::BlePin => {
                self.open_ble_pin();
                return;
            }
        }
        self.fw_follow();
    }

    /// The back key of the update app: out of the form (asking when it holds changes), or out
    /// of the app.
    pub(super) fn fw_back(&mut self) {
        let dirty = match (&self.apps.open, &self.fw.view) {
            (Some(Open::Firmware(st)), Some(v)) => st.form.as_ref().map(|f| f.dirty(&v.settings)),
            _ => None,
        };
        match dirty {
            Some(true) => {
                self.fw.sheet = Some(FwSheet::Ask(Ask::new(AskKind::DiscardChanges)));
            }
            Some(false) => {
                if let Some(Open::Firmware(st)) = self.apps.open.as_mut() {
                    st.close_form();
                }
            }
            None => self.apps.open = None,
        }
    }

    /// A tap on row `i` of the page.
    pub(super) fn fw_row_tap(&mut self, i: usize, node: &mut dyn UiNode) {
        let Some(v) = self.fw.view.clone() else {
            return;
        };
        let (now, at) = (self.now_ms, self.fw.at_ms);
        let Some(Open::Firmware(st)) = self.apps.open.as_mut() else {
            return;
        };
        let out = if let Some(f) = st.form.as_mut() {
            let rows = f.rows(&v.settings);
            f.focus = i.min(rows.len().saturating_sub(1));
            match rows.get(i) {
                Some(Row::Action { act, enabled, .. }) => {
                    let (a, e) = (*act, *enabled);
                    st.form_act(a, e)
                }
                _ => Out::Stay,
            }
        } else {
            let rows = update::status_rows(&v, st, now, at);
            st.focus = i;
            st.activate(&rows, i, &v)
        };
        self.fw_out(out, node, &v);
    }

    /// Moves the page's focus to row `i` (a touch going down).
    pub(super) fn fw_row_press(&mut self, i: usize) {
        if let Some(Open::Firmware(st)) = self.apps.open.as_mut() {
            match st.form.as_mut() {
                Some(f) => f.focus = i,
                None => st.focus = i,
            }
        }
    }

    /// Scrolls the page by `d` rows.
    pub(super) fn fw_scroll(&mut self, d: isize) {
        let Some((rows, _, _)) = self.fw_page() else {
            return;
        };
        if let Some(Open::Firmware(st)) = self.apps.open.as_mut() {
            match st.form.as_mut() {
                Some(f) => f.top = f.top.saturating_add_signed(d).min(update::max_top(&rows)),
                None => st.scroll(&rows, d),
            }
        }
    }

    /// The row a touch at (`x`, `y`) lands on.
    pub(super) fn fw_row_at(&self, x: u16, y: u16) -> Option<usize> {
        let (rows, top, _) = self.fw_page()?;
        update::row_at(&rows, top, x, y)
    }

    /// Paints the page.
    pub(crate) fn fw_paint_page(&self, p: &mut Paint<'_, '_>) {
        if let Some((rows, top, focus)) = self.fw_page() {
            update::paint_rows(p, &rows, top, Some(focus));
        }
    }

    /// What the hint bar says while the update app is open.
    pub(super) fn fw_hint(&self) -> &'static str {
        match &self.apps.open {
            Some(Open::Firmware(st)) if st.form.is_some() => {
                "Type to edit  Up/Down field  Enter next  Left back"
            }
            _ => "Up/Down move   Enter choose   Bksp back",
        }
    }

    /// Test hook: the QR code sheet, while it is up.
    #[cfg(test)]
    pub(crate) fn fw_qr(&self) -> Option<&QrSheet> {
        match &self.fw.sheet {
            Some(FwSheet::Qr(q)) => Some(q),
            _ => None,
        }
    }

    /// Test hook: the rows of the open page.
    #[cfg(test)]
    pub(crate) fn fw_page_rows(&self) -> Option<Vec<Row>> {
        self.fw_page().map(|(r, _, _)| r)
    }

    /// Test hook: the focused row of the open page.
    #[cfg(test)]
    pub(crate) fn fw_page_focus(&self) -> Option<usize> {
        self.fw_page().map(|(_, _, f)| f)
    }

    /// Test hook: the first visible row of the open page.
    #[cfg(test)]
    pub(crate) fn fw_page_top(&self) -> Option<usize> {
        self.fw_page().map(|(_, t, _)| t)
    }

    /// Test hook: the form is open and holds changes.
    #[cfg(test)]
    pub(crate) fn fw_page_form_dirty(&self) -> bool {
        match (&self.apps.open, &self.fw.view) {
            (Some(Open::Firmware(st)), Some(v)) => {
                st.form.as_ref().is_some_and(|f| f.dirty(&v.settings))
            }
            _ => false,
        }
    }

    /// Test hook: the words and bar of the shade's firmware row.
    #[cfg(test)]
    pub(crate) fn shade_fw_text(&self) -> Option<(heapless::String<32>, Option<u8>)> {
        self.fw_shade_row().map(|r| self.fw_shade_text(r))
    }
}
