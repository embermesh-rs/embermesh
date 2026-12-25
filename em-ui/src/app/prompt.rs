//! The send page as part of [`Ui`]: what the firmware calls while an app waits for the owner to
//! confirm a message. See [`crate::screens::sendpage`] for what the page guarantees.
//!
//! The firmware opens it with [`Ui::prompt_open`] after [`draft`](crate::screens::sendpage::draft)
//! made the draft, tells it when the page was painted on the lit panel ([`Ui::prompt_seen`]), hands
//! it every input ([`Ui::prompt_input`], never to the app) and asks it for its end with
//! [`Ui::prompt_poll`]. [`Ui::prompt_drop`] takes it away when the app ends or the UI needs the
//! screen; a message the owner confirmed has gone out then, and stays sent.

use alloc::boxed::Box;

use super::Ui;
use crate::input::InputEvent;
use crate::model::UiNode;
use crate::screens::sendpage::{Prompt, PromptEnd, SendDraft};

impl Ui {
    /// Shows the page for `d`, which the app `app` wants to send. Ignored while a page is up: the
    /// firmware asks [`Ui::prompt_active`] first (one prompt at a time). The page is not lit for
    /// input until [`Ui::prompt_seen`]. A dark screen stays dark, so that an app cannot light it.
    pub fn prompt_open(&mut self, app: &str, d: SendDraft, now_ms: u32) {
        self.set_now(now_ms);
        if self.prompt.is_some() {
            return;
        }
        if self.screen_on {
            self.last_input_ms = now_ms;
        }
        self.gesture = None;
        self.hold = None;
        self.shade = None;
        // The page takes the place of the one about the held trackball too.
        self.app_hold_over();
        self.prompt = Some(Box::new(Prompt::new(app, d, now_ms)));
        self.press_changes();
        self.repaint_prompt();
    }

    /// Whether the page is up.
    pub fn prompt_active(&self) -> bool {
        self.prompt.is_some()
    }

    /// Whether the page is up and waits for [`Ui::prompt_seen`]: it is new, or the screen was dark.
    pub fn prompt_unseen(&self) -> bool {
        self.prompt.as_ref().is_some_and(|p| !p.was_seen())
    }

    /// When the page needs [`Ui::prompt_poll`] next, if nothing else wakes the loop before.
    pub fn prompt_deadline(&self) -> Option<u32> {
        self.prompt.as_ref().and_then(|p| p.deadline(self.now_ms))
    }

    /// The page was painted on the lit panel: from now it counts as lit.
    pub fn prompt_seen(&mut self, now_ms: u32) {
        self.set_now(now_ms);
        // A dark panel shows nothing: only a lit one counts.
        if !self.screen_on {
            return;
        }
        if let Some(p) = self.prompt.as_mut() {
            p.seen(now_ms);
            self.repaint_prompt();
        }
    }

    /// One input for the page. On a dark screen it only wakes the screen, and the wait starts
    /// again.
    pub fn prompt_input(&mut self, ev: InputEvent, node: &mut dyn UiNode, now_ms: u32) {
        self.set_now(now_ms);
        self.expire();
        if self.prompt.is_none() {
            return;
        }
        if !self.screen_on {
            self.screen_on = true;
            self.last_input_ms = now_ms;
            if let Some(p) = self.prompt.as_mut() {
                p.woke(now_ms);
            }
            self.repaint_prompt();
            return;
        }
        self.last_input_ms = now_ms;
        let changed = self
            .prompt
            .as_mut()
            .is_some_and(|p| p.input(ev, node, now_ms));
        if changed {
            self.repaint_prompt();
        }
    }

    /// In place of [`Ui::prompt_input`] for input that waited before the firmware got to it: when it is
    /// handled says nothing about when it was made. It does nothing but restart the quiet time.
    pub fn prompt_ignore(&mut self, now_ms: u32) {
        self.set_now(now_ms);
        self.expire();
        if self.screen_on {
            self.last_input_ms = now_ms;
        }
        if let Some(p) = self.prompt.as_mut() {
            p.ignore(now_ms);
        }
    }

    /// Moves the page on with time and with the node. Returns how it ended, once, and the page is
    /// gone then.
    pub fn prompt_poll(&mut self, node: &dyn UiNode, now_ms: u32) -> Option<PromptEnd> {
        self.set_now(now_ms);
        self.expire();
        let mut changed = false;
        let end = self.prompt.as_mut()?.poll(node, now_ms, &mut changed);
        if end.is_some() {
            self.prompt = None;
            self.press_changes();
            changed = true;
        }
        if changed {
            self.repaint_prompt();
        }
        end
    }

    /// Takes the page away, sending nothing more.
    pub fn prompt_drop(&mut self) {
        if self.prompt.take().is_some() {
            self.press_changes();
            self.repaint_prompt();
        }
    }

    /// The page, for the tests.
    #[cfg(test)]
    pub(crate) fn prompt_ref(&self) -> Option<&Prompt> {
        self.prompt.as_deref()
    }

    fn repaint_prompt(&mut self) {
        self.force_full = true;
        self.refresh();
        let now = self.now_ms;
        if let Some(p) = self.prompt.as_mut() {
            p.mark_painted(now);
        }
    }
}
