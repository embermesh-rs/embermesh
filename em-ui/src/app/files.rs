//! The Files page in the Ui: opening it from Storage, what it asks of the node, and its input.
//! The page itself is [`crate::screens::files`].

use crate::app::Ui;
use crate::input::{InputEvent, Key};
use crate::model::{FileKind, FolderId, FolderList, StorageCommand, StorageState, UiNode};
use crate::screens::files::{self, Files};

impl Ui {
    /// Whether the Files page is open.
    pub fn files_open(&self) -> bool {
        self.files.is_some()
    }

    /// Opens the page at the root and asks for its list. Nothing opens when the node refuses (the
    /// toast says why).
    pub(crate) fn files_open_root(&mut self, node: &mut dyn UiNode) {
        if self.storage.state != StorageState::Ready {
            return;
        }
        if self.storage_cmd(node, StorageCommand::ListFolder(FolderId(None))) {
            let mut f = Files::new();
            f.asked_ms = Some(self.now_ms);
            self.files = Some(f);
        }
    }

    /// Asks for the list the page is waiting for, if it has not yet, and gives up on one that was
    /// not answered in [`files::ANSWER_MS`]. A refusal shows its toast; either way the page says
    /// it could not read the folder and Enter asks again. Back works throughout.
    pub(crate) fn files_service(&mut self, node: &mut dyn UiNode) {
        self.files_check_state();
        let now = self.now_ms;
        let ask = self.files.as_mut().and_then(|f| {
            core::mem::take(&mut f.ask).then(|| StorageCommand::ListFolder(f.current()))
        });
        if let Some(cmd) = ask {
            // A refusal (its toast is shown) leaves the page to offer another try.
            let sent = self.storage_cmd(node, cmd);
            if let Some(f) = self.files.as_mut() {
                if sent {
                    f.asked_ms = Some(now);
                } else {
                    f.stall();
                    self.cancel_file_touch();
                }
            }
        }
        // A request nobody answered (the card session restarted, or the queue ate it).
        if let Some(f) = self.files.as_mut()
            && f.answer_deadline()
                .is_some_and(|d| now.wrapping_sub(d) < u32::MAX / 2)
        {
            f.stall();
            self.cancel_file_touch();
        }
        while let Some(list) = node.take_folder() {
            self.files_take(list);
        }
    }

    /// Opens the focused entry when it is a folder; a file does nothing.
    pub(crate) fn files_activate(&mut self, node: &mut dyn UiNode) {
        let Some(f) = self.files.as_mut() else {
            return;
        };
        if f.retry() {
            self.files_service(node);
            return;
        }
        let Some(row) = f.selected() else {
            return;
        };
        let FileKind::Folder(id) = row.kind else {
            return;
        };
        let name = row.name.clone();
        if !f.enter(id, &name) {
            self.show_toast(None, files::TOO_DEEP, "", false);
            return;
        }
        self.files_service(node);
    }

    /// One step out: up a folder, or from the root back to Storage. The list of the folder above
    /// is asked for at the next step.
    pub(crate) fn files_back(&mut self) {
        let Some(f) = self.files.as_mut() else {
            return;
        };
        if !f.up() {
            self.files = None;
        }
    }

    /// Takes the list the node has, if the page still wants it.
    pub(crate) fn files_take(&mut self, list: FolderList) {
        if let Some(f) = self.files.as_mut()
            && f.accept(list)
        {
            // What is under a finger that is down may have changed (the message to try again
            // became rows): the touch must not act on the new row.
            self.cancel_file_touch();
        }
    }

    /// Closes the page when the card is not ready any more.
    pub(crate) fn files_check_state(&mut self) {
        if self.storage.state != StorageState::Ready {
            self.files = None;
        }
    }

    /// Keys and trackball on the page.
    pub(crate) fn files_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => self.files_back(),
            InputEvent::Ball { dy, .. } if dy != 0 => {
                if let Some(f) = self.files.as_mut() {
                    f.step(dy.signum() as isize);
                }
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => self.files_activate(node),
            InputEvent::Key(Key::Backspace) => self.files_back(),
            _ => {}
        }
    }
}
