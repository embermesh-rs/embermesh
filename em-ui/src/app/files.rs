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
            self.files = Some(Files::new());
        }
    }

    /// Asks for the list the page is waiting for, if it has not yet. A refusal shows its toast;
    /// the page keeps saying "Reading..." and Back still works.
    pub(crate) fn files_service(&mut self, node: &mut dyn UiNode) {
        self.files_check_state();
        if let Some(f) = self.files.as_mut()
            && core::mem::take(&mut f.ask)
        {
            let cmd = StorageCommand::ListFolder(f.current());
            self.storage_cmd(node, cmd);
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
        if let Some(f) = self.files.as_mut() {
            f.accept(list);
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
