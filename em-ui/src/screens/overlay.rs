//! Modal sheets (advert choice, details) and the toast.

use alloc::boxed::Box;
use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;

use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{
    ContactKind, ContactSummary, ConvId, Delivery, Hop, Message, MsgDetail, Name, NotReadable,
    Route, TraceView,
};
use crate::paint::Paint;
use crate::screens::edit::Change;
use crate::screens::lists::path_word;
use crate::text::{self, Face};
use crate::theme::{self, CONTENT, ERROR, FOCUS, HEADER, HEADER_HIT_GROW, SURFACE, TEXT, TEXT2};
use crate::tz::Tz;
use crate::widgets::{self, rect};

/// How long a toast stays, in ms.
pub const TOAST_MS: u32 = 4000;

/// Sheet width.
const SHEET_W: i32 = 264;
/// Space above the title.
const SHEET_PAD_TOP: i32 = 8;
/// Height of the title band.
const TITLE_H: i32 = 26;
/// Height of a detail line and of the note.
const LINE_H: i32 = 18;
/// Gap before the buttons and after the last one.
const BTN_GAP: i32 = 6;
/// Distance from one button to the next; also the height of its touch target.
const BTN_PITCH: i32 = 28;
/// Height of a drawn button.
const BTN_H: i32 = 24;
/// Inset of the title, lines and buttons from the sheet edge.
const SHEET_INSET: i32 = 12;
/// Width of a dialog sheet (they carry a paragraph).
const DIALOG_W: i32 = 296;
/// Line pitch of a dialog paragraph.
const BODY_LH: i32 = 15;

/// Most rows of a wrapped body paragraph on a sheet (the message pages use the whole height).
const BODY_ROWS_MAX: i32 = 5;
/// Longest wrapped body, in bytes.
const BODY_MAX: usize = 208;
/// Most characters of a contact name shown for a hop.
const HOP_NAME_MAX: usize = 9;

/// The toast band.
pub const TOAST: Rect = Rect::new(0, HEADER.y, 320, 28);
/// Touch target of the toast: the band grown up into the status bar.
pub const TOAST_HIT: Rect = Rect::new(0, TOAST.y - HEADER_HIT_GROW, 320, TOAST.h + HEADER_HIT_GROW);
/// Touches this soon after a toast appeared are swallowed, so a tap meant for what was under it
/// does not hit the toast.
pub const TOAST_GUARD_MS: u32 = 300;

/// Where a touch landed relative to a sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SheetHit {
    /// Outside the sheet.
    Outside,
    /// On the sheet but not on a button.
    Body,
    /// On button `i`.
    Button(usize),
}

/// A modal sheet over the current screen.
#[derive(Clone, Debug)]
pub enum Sheet {
    /// Zero-hop / Flood / Cancel.
    Advert {
        /// Highlighted button.
        sel: usize,
    },
    /// Details of one message, with Retry for a failed own DM.
    Message {
        /// The message.
        msg: Box<Message>,
        /// Highlighted button.
        sel: usize,
        /// The time zone its time is shown in.
        tz: Tz,
        /// The page shown.
        page: MsgPage,
        /// How the message travelled, or who repeated it (`None`: the node does not say).
        detail: Option<Box<MsgDetail>>,
    },
    /// "Really?" before an action on a message that transmits.
    Ask {
        /// The action.
        kind: AskKind,
        /// The message it acts on.
        msg: Box<Message>,
        /// Highlighted button.
        sel: usize,
        /// The name its conversation has now, when that may not be who it was written to
        /// ([`asks_who`]).
        to: Option<Name>,
    },
    /// Read-only details of a contact.
    Contact {
        /// The contact.
        contact: Box<ContactSummary>,
    },
    /// A storage question or problem.
    Dialog {
        /// Which one.
        kind: DialogKind,
        /// Highlighted button.
        sel: usize,
    },
    /// A settings change to confirm, or the restart question after one.
    Confirm {
        /// The change.
        change: Change,
        /// Highlighted button.
        sel: usize,
    },
    /// A question or a word about apps of the card.
    #[cfg(feature = "apps")]
    Card {
        /// Which one.
        dialog: Box<crate::screens::card_apps::CardDialog>,
        /// Highlighted button.
        sel: usize,
    },
}

/// The pages of the message sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsgPage {
    /// The message facts and the actions.
    Info,
    /// The path it came by (received) or the repeats heard (sent).
    Detail,
}

/// What an [`Sheet::Ask`] sheet asks about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskKind {
    /// Flood the same packet again.
    Resend,
    /// Send the text again as a new message.
    SendNew,
    /// Send a trace to the sender.
    Trace,
}

/// The storage dialogs, and the one about a chat that was closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogKind {
    /// A card without a folder for this node: use it? Carries the key-loss warning.
    FirstUse,
    /// The card is older than expected: use anyway?
    Rollback,
    /// Like [`DialogKind::Rollback`], but the card's index was rebuilt, so it may be stale.
    RebuiltRollback,
    /// The card stopped answering.
    Lost,
    /// The card takes no writes.
    NotWritable,
    /// The card cannot be used, or it is full.
    Unreadable(NotReadable),
    /// Delete the folders of other identities?
    DeleteOld {
        /// How many folders.
        count: u8,
    },
    /// The user left the passphrase page: delete the backup?
    AbortBackup,
    /// Another channel took the place of the one the user was writing to.
    ChannelReplaced,
}

impl DialogKind {
    fn buttons(self) -> &'static [&'static str] {
        match self {
            DialogKind::FirstUse => &["Use this card", "Not now"],
            DialogKind::Rollback | DialogKind::RebuiltRollback => &["Use anyway", "Not now"],
            DialogKind::Lost | DialogKind::NotWritable | DialogKind::Unreadable(_) => {
                &["Open Storage", "Close"]
            }
            DialogKind::DeleteOld { .. } => &["Delete", "Cancel"],
            DialogKind::AbortBackup => &["Delete backup", "Keep backup", "Show words"],
            DialogKind::ChannelReplaced => &["Close"],
        }
    }

    /// How serious it is: of two that wait, the higher one is shown.
    pub fn rank(self) -> u8 {
        match self {
            DialogKind::ChannelReplaced => 0,
            DialogKind::Unreadable(NotReadable::Full) => 1,
            _ => 2,
        }
    }

    /// The button highlighted when the dialog opens: the safe one.
    pub fn default_sel(self) -> usize {
        match self {
            DialogKind::FirstUse
            | DialogKind::Rollback
            | DialogKind::RebuiltRollback
            | DialogKind::DeleteOld { .. }
            | DialogKind::Lost
            | DialogKind::NotWritable
            | DialogKind::Unreadable(_) => 1,
            DialogKind::AbortBackup => 2,
            DialogKind::ChannelReplaced => 0,
        }
    }

    fn action(self, i: usize) -> Action {
        match (self, i) {
            (DialogKind::FirstUse, 0) => Action::UseCard,
            (DialogKind::Rollback | DialogKind::RebuiltRollback, 0) => Action::AcceptRollback,
            (DialogKind::Lost | DialogKind::NotWritable | DialogKind::Unreadable(_), 0) => {
                Action::OpenStorage
            }
            (DialogKind::DeleteOld { .. }, 0) => Action::DeleteOldData,
            (DialogKind::AbortBackup, 0) => Action::DeleteBackup,
            (DialogKind::AbortBackup, 1) => Action::KeepBackup,
            _ => Action::Close,
        }
    }

    /// The title (also used by the Storage screen).
    pub fn title(self) -> &'static str {
        match self {
            DialogKind::FirstUse => "Use this card?",
            DialogKind::Rollback | DialogKind::RebuiltRollback => "Older card",
            DialogKind::Lost => "Card lost",
            DialogKind::NotWritable => "Card not writable",
            DialogKind::Unreadable(NotReadable::Full) => "Card full",
            DialogKind::Unreadable(_) => "Card not usable",
            DialogKind::DeleteOld { .. } => "Delete old data?",
            DialogKind::AbortBackup => "Cancel backup?",
            DialogKind::ChannelReplaced => "Channel changed",
        }
    }

    /// The paragraph of the dialog (also used by the Storage screen).
    pub fn body(self) -> &'static str {
        match self {
            DialogKind::FirstUse => {
                "Messages and contacts are stored on the card, encrypted with this node's key. \
                 If the key is lost or the node is reset, that data can never be read again."
            }
            DialogKind::Rollback => "Card is older than expected. Use anyway?",
            DialogKind::RebuiltRollback => {
                "This card's index was rebuilt; it may be older than expected. Use anyway?"
            }
            DialogKind::Lost => {
                "The card was removed or stopped answering. New messages stay in memory only \
                 until it is back."
            }
            DialogKind::NotWritable => {
                "New messages stay in memory only. Check the lock switch if the card is in an \
                 adapter, or try another card."
            }
            DialogKind::Unreadable(NotReadable::NotFat) => {
                "This card is not FAT32. Cards over 32 GB need a FAT32 tool to format them."
            }
            DialogKind::Unreadable(NotReadable::HeaderDamaged) => {
                "The EmberMesh folder on the card is damaged and cannot be read."
            }
            DialogKind::Unreadable(NotReadable::Full) => {
                "The card is full, so new messages may not be saved. Delete files from it on a \
                 computer, or use a larger card."
            }
            DialogKind::Unreadable(_) => {
                "The card reports errors. Reinsert it or try another card."
            }
            DialogKind::DeleteOld { .. } => {
                "These folders belong to other node keys and cannot be read. \
                 Deleting them cannot be undone."
            }
            DialogKind::AbortBackup => {
                "The backup can't be opened without the passphrase. Delete the backup?"
            }
            DialogKind::ChannelReplaced => {
                "The phone app changed this channel, so its chat was closed. Unsent text is gone."
            }
        }
    }
}

/// What a sheet button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Send a zero-hop advert.
    ZeroHop,
    /// Send a flood advert.
    Flood,
    /// Retry the failed message.
    Retry,
    /// Dismiss.
    Close,
    /// Use the card (first use).
    UseCard,
    /// Use a card that is older than expected.
    AcceptRollback,
    /// Open the Storage screen.
    OpenStorage,
    /// Delete the folders of other identities.
    DeleteOldData,
    /// Delete the backup whose passphrase was not saved.
    DeleteBackup,
    /// Keep that backup and leave the passphrase page.
    KeepBackup,
    /// Do the settings change of a [`Sheet::Confirm`].
    Confirm,
    /// Switch the message sheet between its pages.
    MsgPage,
    /// Send the message again as it was (asks first when it was delivered).
    Resend,
    /// Send the text as a new message (asks first when it was delivered).
    SendNew,
    /// Send a trace to the sender (always asks first).
    Trace,
    /// Do what a [`Sheet::Ask`] asked.
    AskYes,
    /// Nothing: the sheet stays as it is.
    Keep,
    /// Button `i` of a [`Sheet::Card`].
    #[cfg(feature = "apps")]
    Card(usize),
}

struct Button {
    label: HString<28>,
}

impl Button {
    #[inline(never)]
    fn new(label: &str) -> Self {
        let mut l = HString::new();
        for ch in label.chars() {
            if l.push(ch).is_err() {
                break;
            }
        }
        Self { label: l }
    }
}

/// The words of the Status line of an own message: how far it got, and how it travelled.
pub(crate) fn status_words(msg: &Message) -> HString<40> {
    let mut st = fmt!(40, "");
    if let Some(dv) = msg.delivery {
        let _ = st.push_str(delivery_word(dv));
    }
    if msg.sent_as_flood {
        let _ = st.push_str(", as flood");
    }
    if msg.via_app {
        let _ = st.push_str(", phone");
    }
    // An app on the card proposed it, and the owner confirmed it on this page.
    #[cfg(feature = "apps")]
    if msg.by_card_app {
        let _ = st.push_str(", app");
    }
    st
}

struct View {
    w: i32,
    body: Option<HString<BODY_MAX>>,
    body_h: i32,
    title: HString<32>,
    lines: Vec<(&'static str, HString<40>)>,
    note: Option<&'static str>,
    buttons: Vec<Button>,
    sel: usize,
    accent: Rgb565,
}

fn kind_word(k: ContactKind) -> &'static str {
    match k {
        ContactKind::Companion => "Companion",
        ContactKind::Repeater => "Repeater",
        ContactKind::Room => "Room",
        ContactKind::Sensor => "Sensor",
        ContactKind::Unknown => "Unknown",
    }
}

fn delivery_word(d: Delivery) -> &'static str {
    match d {
        Delivery::Sending => "Sending",
        Delivery::Sent => "Sent",
        Delivery::Repeated => "Repeated",
        Delivery::Acked => "Acked",
        Delivery::Failed => "Failed",
    }
}

/// `s` cut to at most `max` bytes at a character boundary.
fn short(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// How a hop is named on the sheet: the contact's name when exactly one known contact matches
/// its hash, else the hash in hex, with a `?` when several contacts match it.
pub(crate) fn hop_label(h: &Hop) -> HString<28> {
    match &h.name {
        Some(n) if !h.ambiguous => {
            let mut s: HString<28> = HString::new();
            let _ = s.push_str(short(n, HOP_NAME_MAX));
            s
        }
        _ => {
            let mut s: HString<28> = HString::new();
            for b in &h.hash[..usize::from(h.size).min(3)] {
                let _ = core::fmt::write(&mut s, format_args!("{b:02x}"));
            }
            if h.ambiguous {
                let _ = s.push('?');
            }
            s
        }
    }
}

/// A static paragraph as a sheet body.
fn bstr(s: &str) -> Option<HString<BODY_MAX>> {
    HString::try_from(s).ok()
}

/// Rows `text` takes as the paragraph of a dialog sheet.
#[inline(never)]
fn body_rows_dialog(text: &str) -> i32 {
    let f = Face::Small.font();
    let mut n = 0;
    text::wrap(&f, text, (DIALOG_W - 2 * SHEET_INSET) as u32, &mut |_| {
        n += 1
    });
    n
}

/// Rows `text` takes as a body paragraph of a message sheet.
#[inline(never)]
pub(crate) fn body_rows(text: &str) -> i32 {
    let f = Face::Small.font();
    let mut n = 0;
    text::wrap(&f, text, (SHEET_W - 2 * SHEET_INSET) as u32, &mut |_| {
        n += 1
    });
    n
}

/// Appends `items` to `out`, joined by `sep`, as many as keep the paragraph within
/// [`BODY_ROWS_MAX`] rows; when some do not fit (or `more` says the list was cut before), ends
/// with `...`.
#[inline(never)]
fn push_list(
    out: &mut HString<BODY_MAX>,
    items: &mut dyn Iterator<Item = HString<28>>,
    sep: &str,
    mut more: bool,
) {
    let mut first = true;
    for it in items {
        let mark = out.len();
        let ok = (first || out.push_str(sep).is_ok())
            && out.push_str(&it).is_ok()
            && body_rows(out) <= BODY_ROWS_MAX;
        if !ok {
            out.truncate(mark);
            more = true;
            break;
        }
        first = false;
    }
    if more {
        let mark = out.len();
        if (first || out.push_str(sep).is_ok())
            && out.push_str("...").is_ok()
            && body_rows(out) <= BODY_ROWS_MAX
        {
            return;
        }
        out.truncate(mark);
    }
}

/// The paragraph of a message's second page: the path it came by with the trace, or the repeats
/// heard.
#[inline(never)]
pub(crate) fn detail_body(msg: &Message, detail: Option<&MsgDetail>) -> HString<BODY_MAX> {
    let mut out: HString<BODY_MAX> = HString::new();
    let Some(d) = detail else {
        let _ = out.push_str(if msg.outgoing {
            "The node does not count repeats."
        } else {
            "No path was recorded for this message."
        });
        return out;
    };
    if msg.outgoing {
        if !d.repeats_tracked {
            let _ = out.push_str("Not counted: this went along a known path, not flooded.");
        } else if d.repeats.is_empty() {
            let _ = out.push_str("None heard yet. A repeater must send it on again.");
        } else {
            push_list(
                &mut out,
                &mut d.repeats.iter().map(hop_label),
                ", ",
                d.repeats_more,
            );
        }
        return out;
    }
    match &d.trace {
        TraceView::Idle => {
            if msg.route == Route::Direct {
                let _ = out.push_str("Direct: heard without a repeater.");
            } else if d.hop_count == 0 {
                let _ = out.push_str("Heard directly, no repeater.");
            } else {
                let _ = out.push_str("Path: ");
                push_list(
                    &mut out,
                    &mut d.hops.iter().map(hop_label),
                    " > ",
                    usize::from(d.hop_count) > d.hops.len(),
                );
            }
        }
        TraceView::Waiting => {
            let _ = out.push_str("Trace sent. Waiting for the answer...");
        }
        TraceView::TimedOut => {
            let _ = out.push_str("Trace: no answer came back.");
        }
        TraceView::Failed => {
            let _ = out.push_str("Trace: the node could not send it.");
        }
        TraceView::Done { hops, .. } => {
            let _ = out.push_str("Trace, SNR in dB: ");
            push_list(
                &mut out,
                &mut hops.iter().map(|h| match h.snr_x4 {
                    Some(v) => fmt!(28, "{} {}", hop_label(h), format::db_x4(v)),
                    None => hop_label(h),
                }),
                " > ",
                false,
            );
        }
    }
    out
}

/// Whether an action on `msg` that sends it again must ask first: it was delivered, or a
/// repeater was heard carrying it.
pub(crate) fn needs_ask(msg: &Message, detail: Option<&MsgDetail>) -> bool {
    matches!(msg.delivery, Some(Delivery::Acked | Delivery::Repeated))
        || detail.is_some_and(|d| !d.repeats.is_empty())
}

/// Whether `msg` was proposed by an app on the card and failed. Its contact or channel may be
/// another one now than the owner confirmed.
fn is_failed_app_msg(msg: &Message) -> bool {
    #[cfg(feature = "apps")]
    let by_app = msg.by_card_app;
    #[cfg(not(feature = "apps"))]
    let by_app = false;
    by_app && msg.delivery == Some(Delivery::Failed)
}

/// Whether `kind` could send `msg` to someone else than it was written to. It asks first then, and
/// names who that is now. (A resend is the packet of then: only that channel can read it.)
pub(crate) fn asks_who(kind: AskKind, msg: &Message) -> bool {
    match kind {
        AskKind::Resend => is_failed_app_msg(msg),
        AskKind::SendNew => is_failed_app_msg(msg) || msg.other_channel,
        AskKind::Trace => false,
    }
}

/// The buttons of a message sheet page with what each does.
fn msg_items(
    msg: &Message,
    detail: Option<&MsgDetail>,
    page: MsgPage,
) -> heapless::Vec<(Button, Action), 4> {
    let mut v = heapless::Vec::new();
    // At most 3 pushes on any path: the capacity cannot be exceeded.
    let mut add = |label: &str, a: Action| {
        let _ = v.push((Button::new(label), a));
    };
    match (page, msg.outgoing) {
        (MsgPage::Info, false) => {
            add("Path", Action::MsgPage);
            add("Close", Action::Close);
        }
        (MsgPage::Info, true) => {
            let tracked = detail.is_some_and(|d| d.repeats_tracked);
            if msg.delivery == Some(Delivery::Sending) {
                add("Close", Action::Close);
            } else {
                add(
                    if Sheet::can_retry(msg) {
                        "Retry"
                    } else {
                        "Resend"
                    },
                    if Sheet::can_retry(msg) {
                        Action::Retry
                    } else {
                        Action::Resend
                    },
                );
                add("Send as new", Action::SendNew);
                if tracked {
                    let n = detail.map_or(0, |d| d.repeats.len());
                    let more = if detail.is_some_and(|d| d.repeats_more) {
                        "+"
                    } else {
                        ""
                    };
                    let l = fmt!(28, "Repeats heard: {n}{more}");
                    add(&l, Action::MsgPage);
                } else {
                    add("Close", Action::Close);
                }
            }
        }
        (MsgPage::Detail, false) => {
            if matches!(msg.conv, ConvId::Dm(_)) {
                let waiting = detail.is_some_and(|d| d.trace == TraceView::Waiting);
                if waiting {
                    add("Tracing...", Action::Keep);
                } else {
                    add("Trace route", Action::Trace);
                }
            }
            add("Back", Action::MsgPage);
        }
        (MsgPage::Detail, true) => add("Back", Action::MsgPage),
    }
    v
}

fn ask_texts(kind: AskKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        AskKind::Resend => (
            "Send it again?",
            "It was delivered already. Repeaters that saw it ignore the copy.",
            "Send again",
        ),
        AskKind::SendNew => (
            "Send as new?",
            "It was delivered already. This sends the text as a new message.",
            "Send as new",
        ),
        AskKind::Trace => (
            "Send a trace?",
            "This transmits on air. The result shows on the Path page.",
            "Send trace",
        ),
    }
}

/// [`ask_texts`] for a message with [`asks_who`].
fn who_ask_texts(kind: AskKind, msg: &Message) -> (&'static str, &'static str, &'static str) {
    match kind {
        AskKind::SendNew if !is_failed_app_msg(msg) => (
            "Send as new?",
            "This may have been written to another channel. It goes to the one above now.",
            "Send as new",
        ),
        AskKind::Resend => (
            "Send it again?",
            "An app wrote it and it failed. It goes out only if this is still who you confirmed.",
            "Send again",
        ),
        AskKind::SendNew => (
            "Send as new?",
            "An app wrote it and it failed. This may not be who you confirmed then.",
            "Send as new",
        ),
        AskKind::Trace => ask_texts(kind),
    }
}

impl Sheet {
    /// Whether a message sheet offers Retry.
    pub fn can_retry(m: &Message) -> bool {
        m.outgoing && m.delivery == Some(Delivery::Failed) && matches!(m.conv, ConvId::Dm(_))
    }

    /// Highlighted button index.
    pub fn sel(&self) -> usize {
        match self {
            Sheet::Advert { sel }
            | Sheet::Message { sel, .. }
            | Sheet::Ask { sel, .. }
            | Sheet::Dialog { sel, .. }
            | Sheet::Confirm { sel, .. } => *sel,
            #[cfg(feature = "apps")]
            Sheet::Card { sel, .. } => *sel,
            Sheet::Contact { .. } => 0,
        }
    }

    /// Moves the highlight, without wrapping.
    pub fn step(&mut self, d: isize) {
        let n = self.view_buttons();
        match self {
            Sheet::Advert { sel }
            | Sheet::Message { sel, .. }
            | Sheet::Ask { sel, .. }
            | Sheet::Dialog { sel, .. }
            | Sheet::Confirm { sel, .. } => {
                *sel = sel.saturating_add_signed(d).min(n.saturating_sub(1));
            }
            #[cfg(feature = "apps")]
            Sheet::Card { sel, .. } => {
                *sel = sel.saturating_add_signed(d).min(n.saturating_sub(1));
            }
            Sheet::Contact { .. } => {}
        }
    }

    fn view_buttons(&self) -> usize {
        match self {
            Sheet::Advert { .. } => 3,
            Sheet::Message {
                msg, page, detail, ..
            } => msg_items(msg, detail.as_deref(), *page).len(),
            Sheet::Ask { .. } => 2,
            Sheet::Contact { .. } => 1,
            Sheet::Dialog { kind, .. } => kind.buttons().len(),
            Sheet::Confirm { change, .. } => change.buttons().len(),
            #[cfg(feature = "apps")]
            Sheet::Card { dialog, .. } => dialog.buttons().len(),
        }
    }

    /// The action of the highlighted button.
    pub fn chosen(&self) -> Action {
        match self {
            Sheet::Advert { sel } => match sel {
                0 => Action::ZeroHop,
                1 => Action::Flood,
                _ => Action::Close,
            },
            Sheet::Message {
                msg,
                sel,
                page,
                detail,
                ..
            } => msg_items(msg, detail.as_deref(), *page)
                .get(*sel)
                .map_or(Action::Close, |(_, a)| *a),
            Sheet::Ask { sel: 0, .. } => Action::AskYes,
            Sheet::Ask { .. } => Action::Close,
            Sheet::Contact { .. } => Action::Close,
            Sheet::Dialog { kind, sel } => kind.action(*sel),
            Sheet::Confirm { sel: 0, .. } => Action::Confirm,
            Sheet::Confirm { .. } => Action::Close,
            #[cfg(feature = "apps")]
            Sheet::Card { sel, .. } => Action::Card(*sel),
        }
    }

    fn view(&self) -> View {
        match self {
            Sheet::Advert { sel } => View {
                w: SHEET_W,
                body: None,
                body_h: 0,
                title: fmt!(32, "Send advert"),
                lines: Vec::new(),
                note: Some("Flood costs more airtime."),
                buttons: alloc::vec![
                    Button::new("Zero-hop"),
                    Button::new("Flood"),
                    Button::new("Cancel"),
                ],
                sel: *sel,
                accent: theme::HOME,
            },
            Sheet::Message {
                msg,
                sel,
                tz,
                page,
                detail,
            } => {
                let d = detail.as_deref();
                let mut lines = Vec::new();
                let mut body = None;
                let title = HString::try_from(match (page, msg.outgoing) {
                    (MsgPage::Info, _) => "Message",
                    (MsgPage::Detail, false) => "Path",
                    (MsgPage::Detail, true) => "Repeats",
                })
                .unwrap_or_default();
                if *page == MsgPage::Info {
                    lines.push(("Time", fmt!(40, "{}", format::date_time(msg.time, *tz))));
                    if msg.outgoing {
                        let st = status_words(msg);
                        lines.push(("Status", st));
                    } else {
                        let route = match msg.route {
                            Route::Direct => fmt!(40, "Direct"),
                            Route::Flood { hops } => {
                                fmt!(40, "Flood, {hops} hop{}", if hops == 1 { "" } else { "s" })
                            }
                            Route::Unknown => fmt!(40, "Unknown"),
                        };
                        lines.push(("Route", route));
                        let rssi = d.and_then(|d| d.rssi_dbm);
                        match (msg.snr_x4, rssi) {
                            (Some(s), Some(r)) => lines.push((
                                "Signal",
                                fmt!(40, "SNR {} dB, RSSI {r}", format::db_x4(s)),
                            )),
                            (Some(s), None) => {
                                lines.push(("Signal", fmt!(40, "SNR {} dB", format::db_x4(s))))
                            }
                            (None, Some(r)) => lines.push(("Signal", fmt!(40, "RSSI {r} dBm"))),
                            (None, None) => {}
                        }
                    }
                } else {
                    if msg.outgoing {
                        let n = d.map_or(0, |d| d.repeats.len());
                        let more = if d.is_some_and(|d| d.repeats_more) {
                            "+"
                        } else {
                            ""
                        };
                        lines.push(("Heard", fmt!(40, "{n}{more} repeaters")));
                    }
                    body = Some(detail_body(msg, d));
                }
                let body_h = body
                    .as_deref()
                    .map_or(0, |b| body_rows(b).min(BODY_ROWS_MAX) * BODY_LH);
                let buttons = msg_items(msg, d, *page)
                    .into_iter()
                    .map(|(b, _)| b)
                    .collect();
                View {
                    w: SHEET_W,
                    body,
                    body_h,
                    title,
                    lines,
                    note: None,
                    buttons,
                    sel: *sel,
                    accent: theme::CHATS,
                }
            }
            Sheet::Ask { kind, msg, sel, to } => {
                let (title, body, yes) = match to {
                    Some(_) => who_ask_texts(*kind, msg),
                    None => ask_texts(*kind),
                };
                let mut lines = Vec::new();
                if let Some(to) = to {
                    lines.push(("To", fmt!(40, "{to}")));
                }
                if *kind == AskKind::Trace {
                    lines.push(("To", fmt!(40, "{}", msg.sender)));
                }
                let mut b: HString<BODY_MAX> = HString::new();
                let _ = b.push_str(body);
                let n = body_rows_dialog(&b);
                View {
                    w: DIALOG_W,
                    body: Some(b),
                    body_h: n * BODY_LH,
                    title: HString::try_from(title).unwrap_or_default(),
                    lines,
                    note: None,
                    buttons: alloc::vec![Button::new(yes), Button::new("Cancel")],
                    sel: *sel,
                    accent: theme::CHATS,
                }
            }
            Sheet::Contact { contact: c } => {
                let mut lines = Vec::new();
                lines.push(("Name", fmt!(40, "{}", c.name)));
                lines.push(("Kind", fmt!(40, "{}", kind_word(c.kind))));
                lines.push(("Path", fmt!(40, "{}", path_word(c.path))));
                lines.push((
                    "Heard",
                    match c.last_heard_age_s {
                        None => fmt!(40, "never"),
                        Some(a) => fmt!(40, "{} ago", format::age(Some(a))),
                    },
                ));
                lines.push(("Key", format::hex_groups::<40>(&c.key_prefix8)));
                View {
                    w: SHEET_W,
                    body: None,
                    body_h: 0,
                    title: fmt!(32, "Contact"),
                    lines,
                    note: None,
                    buttons: alloc::vec![Button::new("Close")],
                    sel: 0,
                    accent: theme::CONTACTS,
                }
            }
            Sheet::Dialog { kind, sel } => {
                let body = kind.body();
                let n = body_rows_dialog(body);
                let mut lines = Vec::new();
                if let DialogKind::DeleteOld { count } = kind {
                    lines.push(("Folders", fmt!(40, "{count}")));
                }
                View {
                    w: DIALOG_W,
                    body: bstr(body),
                    body_h: n * BODY_LH,
                    title: fmt!(32, "{}", kind.title()),
                    lines,
                    note: None,
                    buttons: kind
                        .buttons()
                        .iter()
                        .map(|&label| Button::new(label))
                        .collect(),
                    sel: *sel,
                    accent: match kind {
                        DialogKind::AbortBackup | DialogKind::DeleteOld { .. } => theme::ERROR,
                        DialogKind::Lost | DialogKind::NotWritable | DialogKind::Unreadable(_) => {
                            theme::CONTACTS
                        }
                        _ => theme::INFO,
                    },
                }
            }
            Sheet::Confirm { change, sel } => {
                let body = change.body();
                let n = body.map_or(0, body_rows_dialog);
                View {
                    w: DIALOG_W,
                    body: body.and_then(bstr),
                    body_h: n * BODY_LH,
                    title: fmt!(32, "{}", change.title()),
                    lines: change.lines().into_iter().collect(),
                    note: None,
                    buttons: change
                        .buttons()
                        .iter()
                        .map(|&label| Button::new(label))
                        .collect(),
                    sel: *sel,
                    accent: theme::INFO,
                }
            }
            #[cfg(feature = "apps")]
            Sheet::Card { dialog, sel } => {
                let body = dialog.body();
                let n = body_rows_dialog(&body);
                View {
                    w: DIALOG_W,
                    body: bstr(&body),
                    body_h: n * BODY_LH,
                    title: dialog.title(),
                    lines: dialog.lines(),
                    note: None,
                    buttons: dialog
                        .buttons()
                        .iter()
                        .map(|&label| Button::new(label))
                        .collect(),
                    sel: *sel,
                    accent: dialog.accent(),
                }
            }
        }
    }

    /// Top of the first button for a sheet of the given contents whose top edge is `sheet_y`.
    fn buttons_top(v: &View, sheet_y: i32) -> i32 {
        sheet_y
            + SHEET_PAD_TOP
            + TITLE_H
            + v.lines.len() as i32 * LINE_H
            + v.body_h
            + if v.note.is_some() { LINE_H } else { 0 }
            + BTN_GAP
    }

    fn rect_for(v: &View) -> Rect {
        let h = Self::buttons_top(v, 0) + v.buttons.len() as i32 * BTN_PITCH + BTN_GAP;
        let y = CONTENT.y as i32 + (CONTENT.h as i32 - h) / 2;
        rect((320 - v.w) / 2, y, v.w, h)
    }

    /// Moves the highlight to button `i` (clamped to the buttons that exist).
    pub fn set_sel(&mut self, i: usize) {
        let n = self.view_buttons();
        match self {
            Sheet::Advert { sel }
            | Sheet::Message { sel, .. }
            | Sheet::Ask { sel, .. }
            | Sheet::Dialog { sel, .. }
            | Sheet::Confirm { sel, .. } => {
                *sel = i.min(n.saturating_sub(1));
            }
            #[cfg(feature = "apps")]
            Sheet::Card { sel, .. } => {
                *sel = i.min(n.saturating_sub(1));
            }
            Sheet::Contact { .. } => {}
        }
    }

    /// What a touch at (`x`, `y`) lands on. A button touch target is its full 28 px pitch across
    /// the whole sheet width.
    pub fn hit(&self, x: u16, y: u16) -> SheetHit {
        let v = self.view();
        let r = Self::rect_for(&v);
        if !r.contains(x as i32, y as i32) {
            return SheetHit::Outside;
        }
        let rel = y as i32 - Self::buttons_top(&v, r.y as i32);
        if rel >= 0 {
            let i = (rel / BTN_PITCH) as usize;
            if i < v.buttons.len() {
                return SheetHit::Button(i);
            }
        }
        SheetHit::Body
    }
}

/// Paints a sheet.
pub fn paint_sheet(p: &mut Paint<'_, '_>, sheet: &Sheet) {
    let v = sheet.view();
    let r = Sheet::rect_for(&v);
    p.cell(
        r,
        |h| {
            h.str(&v.title)
                .usize(v.sel)
                .str(v.body.as_deref().unwrap_or(""));
            for (k, val) in &v.lines {
                h.str(k).str(val);
            }
            for b in &v.buttons {
                h.str(&b.label);
            }
        },
        |c| {
            c.fill_rect(r, SURFACE);
            widgets::outline(c, r, v.accent);
            let (x, mut y) = (r.x as i32 + SHEET_INSET, r.y as i32 + SHEET_PAD_TOP);
            let inner = r.w as i32 - 2 * SHEET_INSET;
            widgets::label(c, Face::BodyBold, x, y, TITLE_H, inner, &v.title, TEXT);
            y += TITLE_H;
            for (k, val) in &v.lines {
                widgets::label(c, Face::Small, x, y, LINE_H, 52, k, TEXT2);
                let mono = *k == "Key";
                widgets::label(
                    c,
                    if mono { Face::Mono } else { Face::Body },
                    x + 56,
                    y,
                    LINE_H,
                    inner - 56,
                    val,
                    TEXT,
                );
                y += LINE_H;
            }
            if let Some(b) = v.body.as_deref() {
                let f = Face::Small.font();
                let mut row = 0;
                text::wrap(&f, b, inner as u32, &mut |range| {
                    // A message page's paragraph is cut at its height.
                    if row * BODY_LH < v.body_h {
                        let base = text::baseline_in(&f, y + row * BODY_LH, BODY_LH);
                        text::draw(c, &f, x, base, &b[range], TEXT2);
                    }
                    row += 1;
                });
                y += v.body_h;
            }
            if let Some(n) = v.note {
                widgets::label(c, Face::Small, x, y, LINE_H, inner, n, TEXT2);
                y += LINE_H;
            }
            y += BTN_GAP;
            for (i, b) in v.buttons.iter().enumerate() {
                let br = rect(x, y, inner, BTN_H);
                widgets::button(c, br, &b.label, i == v.sel, true, v.accent);
                y += BTN_PITCH;
            }
        },
    );
}

/// A short-lived banner over the tab strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    /// Chat to open on Enter/click, for a message toast.
    pub conv: Option<ConvId>,
    /// Bold first part (sender or headline).
    pub title: Name,
    /// Second part.
    pub text: HString<48>,
    /// Draw in the error colour.
    pub error: bool,
    /// Absolute time (ms) to disappear.
    pub until_ms: u32,
    /// When it appeared (ms), for the touch guard.
    pub shown_ms: u32,
}

/// The room for the words of a toast that opens no chat, its title and text.
pub const TOAST_W: u32 = 320 - 12 - 8;
/// The most of it that the title gets.
pub const TOAST_TITLE_W: u32 = TOAST_W * 2 / 3;
/// Between the two.
pub const TOAST_GAP: u32 = 8;

/// Paints the toast.
pub fn paint_toast(p: &mut Paint<'_, '_>, t: &Toast) {
    let r = TOAST;
    p.cell(
        r,
        |h| {
            h.str(&t.title)
                .str(&t.text)
                .bool(t.error)
                .bool(t.conv.is_some());
        },
        |c| {
            let accent = if t.error { ERROR } else { theme::CHATS };
            c.fill_rect(r, FOCUS);
            c.fill_rect(Rect::new(r.x, r.y, 4, r.h), accent);
            c.fill_rect(Rect::new(r.x, r.y + r.h - 1, r.w, 1), accent);
            let hint_w = if t.conv.is_some() {
                let f = Face::Small.font();
                let w = text::width(&f, "Enter: open") as i32;
                widgets::label_right(
                    c,
                    Face::Small,
                    312,
                    r.y as i32,
                    r.h as i32 - 1,
                    w,
                    "Enter: open",
                    TEXT2,
                );
                w + 12
            } else {
                0
            };
            let avail = TOAST_W as i32 - hint_w;
            let bold = Face::BodyBold.font();
            let tw = (text::width(&bold, &t.title) as i32).min(avail * 2 / 3);
            let end = widgets::label(
                c,
                Face::BodyBold,
                12,
                r.y as i32,
                r.h as i32 - 1,
                tw,
                &t.title,
                TEXT,
            );
            if !t.text.is_empty() {
                widgets::label(
                    c,
                    Face::Small,
                    end + 8,
                    r.y as i32,
                    r.h as i32 - 1,
                    (avail - (end - 12) - 8).max(0),
                    &t.text,
                    TEXT2,
                );
            }
        },
    );
}
