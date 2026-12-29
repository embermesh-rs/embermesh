//! Which pages and sheets a picture of the screen may show (see [`crate::shot`]), and what the
//! UI shows over its page, by kind only.
//!
//! The decision is made by `match`es over the UI's own enums with no catch-all arm: a new page,
//! editor, sheet or dialog does not compile until someone has decided whether it can show a
//! secret. The gate looks at every layer, so one refused layer refuses the picture.

use crate::app::{Screen, Section, Ui};
use crate::model::SettingId;
use crate::screens::apps::Open;
use crate::screens::edit::Change;
use crate::screens::editor::Ed;
use crate::screens::fwsheet::FwSheet;
use crate::screens::overlay::{DialogKind, Sheet};
use crate::screens::settings::Page;
use crate::shot::{Allowed, Layers, Refusal};

impl Ui {
    /// Whether a picture of what the UI draws now may be made, and the id of its page. Looks at
    /// the page and at every sheet, dialog and toast over it. Pure: reads the UI only.
    ///
    /// Whatever the allowed pages show is in the picture: messages, contact names, positions, and
    /// anything typed or received (a password somebody wrote in a chat included).
    ///
    /// # Errors
    ///
    /// The [`Refusal`] of the first layer that can show a secret, or [`Refusal::App`] when an app
    /// has the display.
    pub fn shot_gate(&self) -> Result<Allowed, Refusal> {
        let page = self.shot_page()?;
        if let Some(s) = &self.sheet {
            sheet_kind(s)?;
        }
        if let Some(s) = &self.fw.sheet {
            fw_kind(s)?;
        }
        Ok(Allowed { page })
    }

    /// The page under the sheets, by id.
    fn shot_page(&self) -> Result<&'static str, Refusal> {
        if self.splash {
            return Ok("splash");
        }
        // The firmware's page that confirms a message an app wants to send is the UI's own
        // drawing, and the app's picture is not: it shows the message.
        #[cfg(feature = "apps")]
        if self.prompt.is_some() {
            return Ok("app-prompt");
        }
        #[cfg(any(test, feature = "apps"))]
        if self.app.is_some() {
            return Err(Refusal::App);
        }
        if self.pass.active {
            return Err(Refusal::Passphrase);
        }
        if self.chat.is_some() {
            return Ok("chat");
        }
        match self.screen {
            Screen::Home => Ok("home"),
            Screen::Section(s) => self.section_page(s),
        }
    }

    fn section_page(&self, s: Section) -> Result<&'static str, Refusal> {
        match s {
            Section::Chats => Ok("chats"),
            Section::Contacts => Ok("contacts"),
            Section::Apps => match &self.apps.open {
                // The apps of the card: their names, permissions and approvals.
                #[cfg(feature = "apps")]
                None if crate::screens::card_apps::header(self).is_some() => Ok("apps/card"),
                None => Ok("apps"),
                Some(Open::SystemInfo(_)) => Ok("apps/system-info"),
                Some(Open::Firmware(_)) => Err(Refusal::UpdatePage),
            },
            Section::Radio => Ok(if self.radio.packets {
                "radio/packets"
            } else {
                "radio"
            }),
            Section::Storage => Ok(if self.files.is_some() {
                "storage/files"
            } else {
                "storage"
            }),
            Section::Settings => match (&self.edit, self.settings_page) {
                (Some(ed), _) => match &ed.ed {
                    Ed::Pin(_) => Err(Refusal::BluetoothPin),
                    Ed::Number(_)
                    | Ed::Choice(_)
                    | Ed::Bits(_)
                    | Ed::List(_)
                    | Ed::Text(_)
                    | Ed::Radio(_)
                    | Ed::Reset(_) => Ok("settings/editor"),
                },
                (None, Some(page)) => settings_page(page),
                (None, None) => Ok("settings"),
            },
        }
    }

    /// What the UI shows over its page, by kind only: never a name, a message or a value.
    pub fn layers(&self) -> Layers {
        Layers {
            sheet: self
                .sheet
                .as_ref()
                .map(sheet_id)
                .or_else(|| self.over_page_id()),
            fw: self.fw.sheet.as_ref().map(fw_id),
            // The painter draws the firmware sheet instead of the toast, not both.
            toast: self
                .toast
                .as_ref()
                .filter(|_| self.fw.sheet.is_none())
                .map(|t| {
                    if t.conv.is_some() {
                        "toast:message"
                    } else {
                        "toast"
                    }
                }),
            shade: self.shade.is_some(),
        }
    }

    /// The page the apps put over the screen, if one is up and no sheet is.
    fn over_page_id(&self) -> Option<&'static str> {
        #[cfg(any(test, feature = "apps"))]
        // The painter leaves it out while the words of a backup show.
        if self.app_page.is_some() && !self.pass.active {
            return Some("page:app");
        }
        None
    }
}

fn settings_page(page: Page) -> Result<&'static str, Refusal> {
    match page {
        // Name, firmware, battery, GPS and the PUBLIC key (its first bytes).
        Page::Device => Ok("settings/device"),
        Page::Radio => Ok("settings/radio"),
        Page::RadioAdvanced => Ok("settings/radio-advanced"),
        // The PIN row shows the PIN.
        Page::Bluetooth => Err(Refusal::BluetoothPin),
        Page::Mesh => Ok("settings/mesh"),
        Page::Location => Ok("settings/location"),
        Page::Display => Ok("settings/display"),
        Page::Sound => Ok("settings/sound"),
        Page::Storage => Ok("settings/storage"),
        Page::Keys => Ok("settings/keys"),
        Page::Danger => Ok("settings/danger"),
    }
}

fn sheet_kind(s: &Sheet) -> Result<(), Refusal> {
    match s {
        Sheet::Advert { .. }
        | Sheet::Message { .. }
        | Sheet::Ask { .. }
        | Sheet::Contact { .. } => Ok(()),
        Sheet::Dialog { kind, .. } => match kind {
            DialogKind::FirstUse
            | DialogKind::Rollback
            | DialogKind::RebuiltRollback
            | DialogKind::Lost
            | DialogKind::NotWritable
            | DialogKind::Unreadable(_)
            | DialogKind::DeleteOld { .. }
            | DialogKind::AbortBackup
            | DialogKind::ChannelReplaced => Ok(()),
        },
        Sheet::Confirm { change, .. } => match change {
            // "Change PIN?" can name the new PIN.
            Change::Set {
                id: SettingId::BlePin,
                ..
            } => Err(Refusal::BluetoothPin),
            Change::Set { .. }
            | Change::Action { .. }
            | Change::Restart { .. }
            | Change::BleOff
            | Change::Advert => Ok(()),
        },
        #[cfg(feature = "apps")]
        Sheet::Card { .. } => Ok(()),
    }
}

fn fw_kind(s: &FwSheet) -> Result<(), Refusal> {
    match s {
        // The decision sheet draws the update host or the uploader's address.
        FwSheet::Decide(_) => Err(Refusal::UpdateSheet),
        FwSheet::Ask(_) => Ok(()),
        FwSheet::Qr(_) => Err(Refusal::QrCode),
    }
}

fn sheet_id(s: &Sheet) -> &'static str {
    match s {
        Sheet::Advert { .. } => "sheet:advert",
        Sheet::Message { .. } => "sheet:message",
        Sheet::Ask { .. } => "sheet:ask",
        Sheet::Contact { .. } => "sheet:contact",
        Sheet::Dialog { kind, .. } => match kind {
            DialogKind::FirstUse => "dialog:first-use",
            DialogKind::Rollback => "dialog:rollback",
            DialogKind::RebuiltRollback => "dialog:rebuilt-rollback",
            DialogKind::Lost => "dialog:card-lost",
            DialogKind::NotWritable => "dialog:not-writable",
            DialogKind::Unreadable(_) => "dialog:unreadable",
            DialogKind::DeleteOld { .. } => "dialog:delete-old",
            DialogKind::AbortBackup => "dialog:abort-backup",
            DialogKind::ChannelReplaced => "dialog:channel-replaced",
        },
        Sheet::Confirm { change, .. } => match change {
            Change::Set { .. } => "sheet:confirm-set",
            Change::Action { .. } => "sheet:confirm-action",
            Change::Restart { .. } => "sheet:restart",
            Change::BleOff => "sheet:confirm-ble-off",
            Change::Advert => "sheet:confirm-advert",
        },
        #[cfg(feature = "apps")]
        Sheet::Card { .. } => "sheet:card",
    }
}

fn fw_id(s: &FwSheet) -> &'static str {
    match s {
        FwSheet::Decide(_) => "fw:decide",
        FwSheet::Ask(_) => "fw:ask",
        FwSheet::Qr(_) => "fw:qr",
    }
}

#[cfg(test)]
mod tests {
    use crate::sim::scenarios;

    #[test]
    fn a_toast_under_the_firmware_sheet_is_not_a_layer() {
        let (_, mut ui) = scenarios()
            .into_iter()
            .find(|(n, _)| *n == "fw-sheet-signed")
            .expect("a screen with a firmware sheet");
        ui.show_toast(None, "Title", "text", false);
        assert!(ui.toast.is_some());
        // The painter draws the sheet instead of the toast.
        let l = ui.layers();
        assert_eq!((l.fw, l.toast), (Some("fw:decide"), None));
        ui.fw.sheet = None;
        assert_eq!(ui.layers().toast, Some("toast"));
    }
}
