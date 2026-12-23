//! Messages for the apps on the card (feature `apps`): a send that an app proposed and the owner
//! confirmed on the device.
//!
//! The owner confirms one recipient, but a phone or the mesh may change the contact and channel
//! tables until the message goes out, and again before a retry. So the history keeps with such a
//! message exactly who was confirmed ([`CardApp::Bound`]), and every send of it, the first and each
//! retry, becomes a [`UiCommand::SendBound`](embermesh::ui_tap::UiCommand::SendBound)
//! ([`Pending::bind`]). The role compares that with its live tables in the same call that sends.
//! The copies of the tables here only fill the confirmation page and are never what a send relies on.
//!
//! A channel message is never retried. A resend of one floods the identical packet, which only
//! those who hold the confirmed channel's secret can read.
//!
//! Who was confirmed is not written to the card, only that an app proposed the message. So after a
//! restart no such message can be retried or resent ([`CardApp::Lost`]). One that had not gone out
//! is journaled without a delivery state as well, which no other sent message has: it shows as
//! failed after a restart, and firmware that does not know the mark offers no retry of it.

use em_ui::model::{ConvId, ConvKind, MsgId, SendError, SendTarget};
use embermesh::ui_tap::UiBound;

use super::history::Entry;
use super::{Pending, State, UiHandle};

/// What the history knows about the app behind an outgoing message.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardApp {
    /// No app on the card was involved.
    No,
    /// An app proposed it and the owner confirmed this recipient ([`SendTarget::bind`]).
    Bound([u8; 32]),
    /// From an earlier boot: an app proposed it, and who the owner confirmed is not known any more.
    Lost,
}

impl Pending {
    /// The command to run for message `e`: a send of an app's message is bound to the recipient
    /// the owner confirmed. `None` when that is not known, so nothing may be sent.
    pub(super) fn bind(self, e: &Entry) -> Option<Self> {
        let bind = match e.card_app {
            CardApp::No => return Some(self),
            CardApp::Bound(b) => b,
            CardApp::Lost => return None,
        };
        Some(match self {
            Pending::Dm {
                id, attempt, ts, ..
            } => Pending::Bound {
                id,
                to: UiBound::Contact(bind),
                attempt,
                ts,
            },
            Pending::Channel { id, idx } => Pending::Bound {
                id,
                to: UiBound::Channel { idx, tag: bind },
                attempt: 0,
                ts: None,
            },
            p => p,
        })
    }

    /// The plain form of a bound send.
    pub(super) fn unbind(self) -> Self {
        match self {
            Pending::Bound {
                id,
                to: UiBound::Contact(key),
                attempt,
                ts,
            } => Pending::Dm {
                id,
                to: prefix(&key),
                attempt,
                ts,
            },
            Pending::Bound {
                id,
                to: UiBound::Channel { idx, .. },
                ..
            } => Pending::Channel { id, idx },
            p => p,
        }
    }
}

fn prefix(key: &[u8; 32]) -> [u8; 6] {
    let mut p = [0; 6];
    p.copy_from_slice(&key[..6]);
    p
}

impl State {
    /// The recipient behind `conv`, from the copied tables.
    pub(super) fn send_target(&self, conv: ConvId) -> Option<SendTarget> {
        match conv {
            ConvId::Dm(p) => {
                let mut same = self.contacts.iter().filter(|c| c.prefix == p);
                let c = same.next()?;
                if same.next().is_some() {
                    return None;
                }
                Some(SendTarget {
                    conv,
                    kind: ConvKind::Dm(c.kind),
                    name: c.name.clone(),
                    bind: c.key,
                })
            }
            ConvId::Channel(i) => self.channel(i).map(|c| SendTarget {
                conv,
                kind: ConvKind::Channel(c.kind),
                name: c.name.clone(),
                bind: c.tag,
            }),
        }
    }
}

impl UiHandle {
    /// Queues `text` to the confirmed recipient `to`.
    pub(super) fn queue_bound(&self, to: &SendTarget, text: &str) -> Result<MsgId, SendError> {
        if text.is_empty() || text.contains('\0') {
            return Err(SendError::Empty);
        }
        // The chat it is listed in and the key it goes to must be the same contact's.
        if matches!(to.conv, ConvId::Dm(p) if p != prefix(&to.bind)) {
            return Err(SendError::NotFound);
        }
        self.queue_send(to.conv, text, Some(to.bind))
    }
}

/// Before a record of `e` goes to the card: an app's message that has not gone out gets no
/// delivery state, so that nothing offers to retry it after a restart, when its recipient cannot
/// be checked any more.
#[cfg(any(test, feature = "sd"))]
pub(super) fn hide_unsent(e: &Entry, r: &mut em_sdstore::LogRecord) {
    use em_ui::model::Delivery;
    if e.card_app != CardApp::No && matches!(e.delivery, Some(Delivery::Sending | Delivery::Failed))
    {
        r.delivery = em_sdstore::Delivery::None;
    }
}

/// Before the message record of `e` goes to the card, and after its sender is set: marks an app's
/// message as one.
#[cfg(any(test, feature = "sd"))]
pub(super) fn mark(e: &Entry, r: &mut em_sdstore::LogRecord) {
    if e.card_app != CardApp::No {
        // An own message has no sender name, so there is room for the mark.
        let _ = r.mark_by_card_app();
    }
}

/// After `e` was read from its record `r` on the card: undoes [`hide_unsent`], and an app's message
/// is one again, without its recipient.
#[cfg(any(test, feature = "sd"))]
pub(super) fn restore(e: &mut Entry, r: &em_sdstore::LogRecord) {
    let unsent = e.outgoing && e.delivery.is_none();
    if unsent {
        e.delivery = Some(em_ui::model::Delivery::Failed);
    }
    if unsent || r.by_card_app() {
        e.card_app = CardApp::Lost;
    }
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::vec::Vec;

    use em_ui::model::{ChannelKind, ContactKind, Message, StorageState, StorageStatus, UiNode};
    use embermesh::cli::CliCaps;
    use embermesh::datastore::CompanionStore;
    use embermesh::prefs::{BuildDefaults, NodePrefs};
    use embermesh::role::{BootCfg, BootInPlace, MeshEvent, Role, Sys};
    use embermesh::roles::companion::CompanionRole;
    use embermesh::storage::ram::{RamStorage, block_on};
    use embermesh::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
    use embermesh::ui_tap::{NodeFacts, TapSink, UiCommand, UiRefusal, UiReply, UiRole};
    use meshcore::advert::{ADV_TYPE_CHAT, ADV_TYPE_ROOM};
    use meshcore::chat::{ChannelDetails, ContactInfo};
    use meshcore::companion::*;
    use meshcore::identity::LocalIdentity;
    use meshcore::rng::{CryptoRng, Rng};

    use super::super::sd::SdShared;
    use super::super::{HISTORY_CAP, PENDING_CAP, PlatformFacts, UiBridge};
    use super::*;
    use crate::signals::MeshSignals;
    use em_ui::model::Delivery;

    type Comp = CompanionRole<QueueRadio<32>, 24, 4>;

    const RTC: u32 = 1_700_000_000;
    const FACTS: PlatformFacts = PlatformFacts {
        firmware: "fw",
        build: "b",
        battery: None,
        gps: None,
        ble: em_ui::model::BleInfo {
            enabled: true,
            connected: false,
            bonded: None,
            pin: None,
        },
        radio_state: None,
        system: None,
    };
    const TEAM: ConvId = ConvId::Channel(1);
    const SECRET: [u8; 16] = [0x21; 16];

    struct TestCrypto(XorShiftRng);
    impl Rng for TestCrypto {
        fn fill_bytes(&mut self, d: &mut [u8]) {
            self.0.fill_bytes(d);
        }
    }
    impl CryptoRng for TestCrypto {}

    /// What the bridge asked of the role, and whether a packet came of it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Ran {
        Dm(bool),
        Channel(bool),
        Bound(Result<(), UiRefusal>),
        Resend(bool),
        Other,
    }

    /// The real companion role, noting each command.
    struct Spy<'a>(&'a mut Comp, &'a mut Vec<Ran>);

    impl UiRole for Spy<'_> {
        fn ui_drain(&mut self, sink: &mut dyn TapSink) {
            self.0.ui_drain(sink);
        }
        fn ui_command(&mut self, cmd: &UiCommand<'_>, sys: &mut Sys<'_>) -> UiReply {
            let r = self.0.ui_command(cmd, sys);
            let refused = match r {
                UiReply::Refused(why) => Err(why),
                _ => Ok(()),
            };
            self.1.push(match cmd {
                UiCommand::SendDm { .. } => Ran::Dm(refused.is_ok()),
                UiCommand::SendChannel { .. } => Ran::Channel(refused.is_ok()),
                UiCommand::SendBound { .. } => Ran::Bound(refused),
                UiCommand::Resend { .. } => Ran::Resend(refused.is_ok()),
                _ => Ran::Other,
            });
            r
        }
        fn ui_tables_gen(&self) -> u32 {
            self.0.ui_tables_gen()
        }
        fn ui_for_each_contact(&mut self, f: &mut dyn FnMut(&ContactInfo)) {
            self.0.ui_for_each_contact(f);
        }
        fn ui_for_each_channel(&mut self, f: &mut dyn FnMut(u8, &ChannelDetails)) {
            self.0.ui_for_each_channel(f);
        }
        fn ui_facts(&mut self, out: &mut NodeFacts, rtc_now: u32) {
            self.0.ui_facts(out, rtc_now);
        }
        fn sd_root_key(&self) -> zeroize::Zeroizing<[u8; 32]> {
            self.0.sd_root_key()
        }
    }

    /// A companion with the contact "Bob" and the channel "team" in slot 1, a phone that changes
    /// its tables, and the bridge.
    struct T {
        role: Box<Comp>,
        rig: Rig,
        bridge: &'static UiBridge,
        ui: UiHandle,
        t: u32,
        ran: Vec<Ran>,
    }

    fn bob() -> [u8; 32] {
        LocalIdentity::from_seed(&[7; 32]).identity().pub_key
    }

    /// Another key with the first six bytes of Bob's.
    fn twin() -> [u8; 32] {
        let mut k = LocalIdentity::from_seed(&[8; 32]).identity().pub_key;
        k[..6].copy_from_slice(&bob()[..6]);
        k
    }

    fn dm() -> ConvId {
        ConvId::Dm(prefix(&bob()))
    }

    impl T {
        fn new() -> Self {
            Self::with_cap(HISTORY_CAP)
        }

        fn with_cap(cap: usize) -> Self {
            let b = BuildDefaults::default();
            let mut p = NodePrefs::companion(&b);
            p.v_contact_enabled = 0;
            let mut store = RamStorage::<12, 6144>::new();
            block_on(CompanionStore::new(&mut store, b).save_prefs(&p)).expect("seed prefs");
            let cfg = BootCfg {
                firmware_version: "test",
                build_date: "test",
                manufacturer: "test",
                build: b,
                cli_caps: CliCaps::repeater(),
                build_epoch: 0,
                adv_blob_slots: 20,
            };
            let mut rig = Rig::new();
            rig.rtc = ManualRtc(RTC);
            let mut role = Box::new(Comp::blank(QueueRadio::new()));
            block_on(role.boot_in_place(
                &mut store,
                &cfg,
                &mut rig.sys(),
                &mut TestCrypto(XorShiftRng(9)),
            ))
            .expect("boot");
            rig.link.connect();
            let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
            let bridge: &'static UiBridge = Box::leak(Box::new(UiBridge::with_capacity(mesh, cap)));
            let mut t = Self {
                role,
                rig,
                bridge,
                ui: bridge.handle(),
                t: 0,
                ran: Vec::new(),
            };
            t.step();
            t.name_node(b"Node");
            t.contact(&bob(), b"Bob", ADV_TYPE_CHAT);
            t.channel(1, b"team", &SECRET);
            t.x();
            t
        }

        fn step(&mut self) {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            self.role
                .on_event(MeshEvent::LINK_RX | MeshEvent::TIMER, &mut sys);
            while self.rig.link.pop_tx().is_some() {}
        }

        /// The phone's command, run by the role; the bridge does not see it yet.
        fn phone(&mut self, frame: &[u8]) {
            assert!(self.rig.link.push_rx(frame));
            self.step();
        }

        fn contact(&mut self, key: &[u8; 32], name: &[u8], adv: u8) {
            let mut f = [
                &[CMD_ADD_UPDATE_CONTACT][..],
                key,
                &[adv, 0, 0xFF],
                &[0; 64],
            ]
            .concat();
            let mut n = [0; 32];
            n[..name.len()].copy_from_slice(name);
            f.extend_from_slice(&n);
            f.extend_from_slice(&RTC.to_le_bytes());
            self.phone(&f);
        }

        fn forget(&mut self, key: &[u8; 32]) {
            self.phone(&[&[CMD_REMOVE_CONTACT][..], key].concat());
        }

        fn channel(&mut self, idx: u8, name: &[u8], secret: &[u8; 16]) {
            let mut n = [0; 32];
            n[..name.len()].copy_from_slice(name);
            self.phone(&[&[CMD_SET_CHANNEL, idx][..], &n, secret].concat());
        }

        fn name_node(&mut self, name: &[u8]) {
            self.phone(&[&[CMD_SET_ADVERT_NAME][..], name].concat());
        }

        /// The mesh step: one exchange. Returns what the role was asked to do.
        fn x(&mut self) -> Vec<Ran> {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            self.bridge
                .exchange(&mut Spy(&mut self.role, &mut self.ran), &mut sys, &FACTS);
            core::mem::take(&mut self.ran)
        }

        fn target(&self, conv: ConvId) -> SendTarget {
            self.ui.send_target(conv).expect("known")
        }

        fn delivery(&self, id: MsgId) -> Option<Delivery> {
            self.ui.message(id).and_then(|m| m.delivery)
        }

        fn page(&self, conv: ConvId, before: Option<MsgId>, max: usize) -> Vec<Message> {
            let mut v = Vec::new();
            let n = self
                .ui
                .messages(conv, before, max, &mut |m| v.push(m.clone()));
            assert_eq!(n, v.len());
            v
        }
    }

    const SENT: Ran = Ran::Bound(Ok(()));
    const NO_MATCH: Ran = Ran::Bound(Err(UiRefusal::NotFound));

    #[test]
    fn a_target_says_what_is_shown_and_a_bound_message_goes_out_marked() {
        let mut t = T::new();
        let to = t.target(dm());
        assert_eq!(to.kind, ConvKind::Dm(ContactKind::Companion));
        assert_eq!((to.name.as_str(), to.bind == bob()), ("Bob", true));
        let team = t.target(TEAM);
        assert_eq!(team.kind, ConvKind::Channel(ChannelKind::Private));
        assert_eq!(team.name.as_str(), "team");
        // The tag is the documented hash.
        let mut secret = [0; 32];
        secret[..16].copy_from_slice(&SECRET);
        let mut name = [0; 32];
        name[..4].copy_from_slice(b"team");
        let mut tag = [0; 32];
        meshcore::crypto::sha256_into(&mut tag, &[b"embermesh/ui/channel", &secret, &name]);
        assert!(team.bind == tag);
        assert!(t.ui.send_target(ConvId::Dm([9; 6])).is_none());
        assert!(t.ui.send_target(ConvId::Channel(3)).is_none());
        // Neither the key nor the tag is ever printed.
        assert!(!std::format!("{to:?}{team:?}").contains("bind"));

        for to in [to, team] {
            let id = t.ui.send_bound(&to, "hello").expect("queued");
            let m = t.ui.message(id).expect("shown at once");
            assert_eq!(m.delivery, Some(Delivery::Sending));
            assert!(m.by_card_app && m.outgoing && !m.via_app);
            assert_eq!((m.conv, m.text.as_str()), (to.conv, "hello"));
            assert_eq!(t.x(), [SENT]);
            assert_eq!(t.delivery(id), Some(Delivery::Sent));
            assert!(t.ui.message(id).is_some_and(|m| m.by_card_app));
        }
    }

    #[test]
    fn the_owners_own_messages_are_sent_as_before() {
        let mut t = T::new();
        for (conv, ran) in [(dm(), Ran::Dm(true)), (TEAM, Ran::Channel(true))] {
            let id = t.ui.send_text(conv, "typed").expect("queued");
            assert!(t.ui.message(id).is_some_and(|m| !m.by_card_app));
            assert_eq!(t.x(), [ran]);
        }
    }

    /// What the phone does to the tables, with its name for a failed test.
    type Change = (&'static str, fn(&mut T));

    /// Changes of the tables after which Bob is not exactly the contact that was confirmed.
    const CONTACT_CHANGES: [Change; 5] = [
        ("deleted", |t| t.forget(&bob())),
        ("replaced by one with the same prefix", |t| {
            t.forget(&bob());
            t.contact(&twin(), b"Bob", ADV_TYPE_CHAT);
        }),
        ("a second one with the same prefix", |t| {
            t.contact(&twin(), b"Eve", ADV_TYPE_CHAT);
        }),
        ("a hidden slot with the same prefix", |t| {
            t.phone(&[&[CMD_SEND_ANON_REQ][..], &twin(), &[1]].concat());
        }),
        ("now a room server", |t| {
            t.contact(&bob(), b"Bob", ADV_TYPE_ROOM);
        }),
    ];

    #[test]
    fn a_changed_contact_gets_nothing_and_neither_does_a_retry() {
        for (what, change) in CONTACT_CHANGES {
            let mut t = T::new();
            let to = t.target(dm());
            // Changed between the call and the mesh step.
            let id = t.ui.send_bound(&to, "for bob").expect("queued");
            change(&mut t);
            assert_eq!(t.x(), [NO_MATCH], "{what}");
            assert_eq!(t.delivery(id), Some(Delivery::Failed), "{what}");
            assert!(t.x().is_empty(), "nothing is tried again by itself");
            t.ui.retry(id).expect("queued");
            assert_eq!(t.x(), [NO_MATCH], "{what}: retry");
            assert_eq!(t.delivery(id), Some(Delivery::Failed), "{what}: retry");
        }
    }

    #[test]
    fn a_contact_changed_after_a_send_gets_no_retry_and_no_resend() {
        for (what, change) in CONTACT_CHANGES {
            let mut t = T::new();
            let to = t.target(dm());
            let id = t.ui.send_bound(&to, "for bob").expect("queued");
            assert_eq!(t.x(), [SENT]);
            change(&mut t);
            t.ui.resend(id).expect("queued");
            assert_eq!(t.x(), [NO_MATCH], "{what}: resend");
            assert_eq!(t.delivery(id), Some(Delivery::Failed));
            t.ui.retry(id).expect("queued");
            assert_eq!(t.x(), [NO_MATCH], "{what}: retry");
        }
    }

    #[test]
    fn a_contact_changed_before_the_call_gets_nothing() {
        for (what, change) in CONTACT_CHANGES {
            let mut t = T::new();
            let to = t.target(dm());
            change(&mut t);
            t.x();
            // The bridge may know already (no such contact); else the role refuses.
            if t.ui.send_bound(&to, "for bob").is_ok() {
                assert_eq!(t.x(), [NO_MATCH], "{what}");
            } else {
                assert!(t.x().is_empty() && t.page(dm(), None, 8).is_empty());
            }
        }
    }

    #[test]
    fn a_renamed_contact_is_still_the_same_one() {
        let mut t = T::new();
        let to = t.target(dm());
        let id = t.ui.send_bound(&to, "for bob").expect("queued");
        t.contact(&bob(), b"Robert", ADV_TYPE_CHAT);
        assert_eq!(t.x(), [SENT]);
        assert_eq!(t.target(dm()).name.as_str(), "Robert");
        t.ui.resend(id).expect("queued");
        assert_eq!(t.x(), [SENT]);
    }

    #[test]
    fn every_change_of_a_name_or_a_key_moves_the_revisions() {
        // The page that asks reads the tables again only then.
        let changes: [Change; 7] = [
            ("contact renamed", |t| {
                t.contact(&bob(), b"Robert", ADV_TYPE_CHAT);
            }),
            ("contact with another key", |t| {
                t.forget(&bob());
                t.contact(&twin(), b"Bob", ADV_TYPE_CHAT);
            }),
            ("contact gone", |t| t.forget(&bob())),
            ("a second contact", |t| {
                t.contact(&twin(), b"Bob", ADV_TYPE_CHAT);
            }),
            ("channel renamed", |t| t.channel(1, b"crew", &SECRET)),
            ("channel with another secret", |t| {
                t.channel(1, b"team", &[0x22; 16]);
            }),
            ("a second channel", |t| t.channel(2, b"team", &[0x33; 16])),
        ];
        for (what, change) in changes {
            let mut t = T::new();
            let at = |t: &T| {
                let r = t.ui.revisions();
                (r.contacts, r.channels)
            };
            let before = at(&t);
            t.x();
            assert_eq!(at(&t), before, "{what}: nothing changed yet");
            change(&mut t);
            t.x();
            assert_ne!(at(&t), before, "{what}");
        }
    }

    #[test]
    fn two_contacts_with_one_prefix_are_no_target() {
        let mut t = T::new();
        t.contact(&twin(), b"Eve", ADV_TYPE_CHAT);
        t.x();
        assert!(t.ui.send_target(dm()).is_none());
    }

    #[test]
    fn a_retry_goes_out_once_the_confirmed_contact_is_back() {
        let mut t = T::new();
        let to = t.target(dm());
        let id = t.ui.send_bound(&to, "for bob").expect("queued");
        t.forget(&bob());
        assert_eq!(t.x(), [NO_MATCH]);
        t.contact(&bob(), b"Bob", ADV_TYPE_CHAT);
        t.ui.retry(id).expect("queued");
        assert_eq!(t.x(), [SENT]);
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
        // Unanswered it fails, and the next retry is the next attempt of the same message.
        let time = t.ui.message(id).map(|m| m.time);
        t.t += 600_000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        t.ui.retry(id).expect("queued");
        assert_eq!(t.x(), [SENT]);
        assert_eq!(t.ui.message(id).map(|m| m.time), time);
    }

    #[test]
    fn a_reused_channel_slot_gets_nothing() {
        let changes: [Change; 4] = [
            ("deleted", |t| t.channel(1, b"", &[0; 16])),
            ("another secret", |t| t.channel(1, b"team", &[0x22; 16])),
            ("another name", |t| t.channel(1, b"public", &SECRET)),
            ("both", |t| t.channel(1, b"other", &[0x22; 16])),
        ];
        for (what, change) in changes {
            let mut t = T::new();
            let to = t.target(TEAM);
            let id = t.ui.send_bound(&to, "for the team").expect("queued");
            change(&mut t);
            assert_eq!(t.x(), [NO_MATCH], "{what}");
            assert_eq!(t.delivery(id), Some(Delivery::Failed), "{what}");
            assert_eq!(t.ui.retry(id), Err(SendError::NotFound), "{what}");
            assert_eq!(t.ui.resend(id), Err(SendError::NotFound), "{what}");
            assert!(t.x().is_empty());
        }
        // Another slot is none of its business.
        let mut t = T::new();
        let to = t.target(TEAM);
        t.ui.send_bound(&to, "for the team").expect("queued");
        t.channel(2, b"new", &[0x33; 16]);
        assert_eq!(t.x(), [SENT]);
    }

    #[test]
    fn a_resend_to_a_reused_channel_slot_is_the_old_packet() {
        let mut t = T::new();
        let to = t.target(TEAM);
        let id = t.ui.send_bound(&to, "for the team").expect("queued");
        assert_eq!(t.x(), [SENT]);
        t.channel(1, b"team", &[0x22; 16]);
        t.ui.resend(id).expect("queued");
        assert_eq!(t.x(), [Ran::Resend(true)], "never encrypted anew");
    }

    #[test]
    fn a_channel_message_that_no_longer_fits_is_not_cut() {
        let mut t = T::new();
        let to = t.target(TEAM);
        let max = t.ui.max_text_bytes(TEAM);
        let text = "a".repeat(max);
        let id = t.ui.send_bound(&to, &text).expect("fits");
        t.name_node(b"Node2");
        assert_eq!(t.x(), [Ran::Bound(Err(UiRefusal::TooLong))]);
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        t.name_node(b"Node");
        t.ui.send_bound(&to, &text).expect("fits");
        assert_eq!(t.x(), [SENT]);
    }

    #[test]
    fn what_cannot_be_sent_as_shown_is_refused_and_stores_nothing() {
        let mut t = T::new();
        let to = t.target(dm());
        assert_eq!(t.ui.send_bound(&to, ""), Err(SendError::Empty));
        assert_eq!(t.ui.send_bound(&to, "a\0b"), Err(SendError::Empty));
        assert_eq!(
            t.ui.send_bound(&to, &"a".repeat(161)),
            Err(SendError::TooLong)
        );
        // Listed in one chat, sent to another.
        let mixed = SendTarget {
            bind: LocalIdentity::from_seed(&[8; 32]).identity().pub_key,
            ..to
        };
        assert_eq!(t.ui.send_bound(&mixed, "x"), Err(SendError::NotFound));
        assert!(t.x().is_empty());
        assert_eq!(t.ui.message_range(), None);
    }

    #[test]
    fn a_full_queue_is_busy_and_stores_nothing() {
        let mut t = T::new();
        let to = t.target(dm());
        for _ in 0..PENDING_CAP {
            t.ui.send_bound(&to, "x").expect("queued");
        }
        let range = t.ui.message_range();
        assert_eq!(t.ui.send_bound(&to, "x"), Err(SendError::Busy));
        assert_eq!(t.ui.message_range(), range);
        assert_eq!(t.x(), [SENT; PENDING_CAP]);
        // A retry that finds the queue full stays failed.
        let id = t.ui.send_bound(&to, "x").expect("queued");
        t.forget(&bob());
        assert_eq!(t.x(), [NO_MATCH]);
        t.contact(&bob(), b"Bob", ADV_TYPE_CHAT);
        t.x();
        for _ in 0..PENDING_CAP {
            t.ui.send_bound(&to, "x").expect("queued");
        }
        assert_eq!(t.ui.retry(id), Err(SendError::Busy));
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
    }

    #[test]
    fn the_phones_message_is_never_taken_for_the_apps() {
        let mut t = T::new();
        let to = t.target(dm());
        let id = t.ui.send_bound(&to, "same words").expect("queued");
        assert_eq!(t.x(), [SENT]);
        let ts = t.ui.message(id).expect("held").time;
        let f = [
            &[CMD_SEND_TXT_MSG, 0, 1][..],
            &ts.to_le_bytes(),
            &bob()[..6],
            b"same words",
        ]
        .concat();
        t.phone(&f);
        t.x();
        let marks: Vec<_> = t
            .page(dm(), None, 8)
            .iter()
            .map(|m| (m.by_card_app, m.via_app))
            .collect();
        assert_eq!(marks, [(true, false), (false, true)]);
    }

    #[test]
    fn after_a_restart_no_message_of_an_app_can_be_sent_again() {
        let ready = StorageStatus {
            state: StorageState::Ready,
            ..StorageStatus::default()
        };
        let mut t = T::new();
        let sd = SdShared::new(t.bridge);
        sd.set_boot_nonce(1);
        sd.set_status(ready);
        t.x();
        let to = t.target(dm());
        t.ui.send_bound(&to, "sent").expect("queued");
        t.x();
        t.ui.send_bound(&to, "refused").expect("queued");
        t.ui.send_text(dm(), "typed").expect("queued");
        t.forget(&bob());
        t.x();
        t.contact(&bob(), b"Bob", ADV_TYPE_CHAT);
        t.x();
        let team = t.target(TEAM);
        t.ui.send_bound(&team, "to the team").expect("queued");
        t.ui.send_text(dm(), "typed too").expect("queued");
        t.x();
        t.ui.send_bound(&to, "waiting").expect("queued");
        let mut recs: heapless::Vec<_, 32> = heapless::Vec::new();
        sd.take_records(&mut recs);
        for r in recs
            .iter()
            .filter(|r| r.kind == em_sdstore::RecordKind::Msg)
        {
            assert_eq!(r.by_card_app(), !r.text().starts_with(b"typed"));
            assert!(!r.via_app && r.sender().is_empty());
        }

        let newest_first: Vec<_> = recs.iter().rev().cloned().collect();
        let mut t = T::new();
        assert_eq!(SdShared::new(t.bridge).preload_older(&newest_first), 6);
        let got = t.page(dm(), None, 8);
        let shown: Vec<_> = got.iter().map(|m| (m.text.as_str(), m.delivery)).collect();
        assert_eq!(
            shown,
            [
                ("sent", Some(Delivery::Sent)),
                ("refused", Some(Delivery::Failed)),
                ("typed", Some(Delivery::Failed)),
                ("typed too", Some(Delivery::Sent)),
                ("waiting", Some(Delivery::Failed)),
            ]
        );
        let marks: Vec<_> = got.iter().map(|m| m.by_card_app).collect();
        assert_eq!(marks, [true, true, false, false, true]);
        for i in [0, 1, 4] {
            assert_eq!(t.ui.retry(got[i].id), Err(SendError::NotFound));
            assert_eq!(t.ui.resend(got[i].id), Err(SendError::NotFound));
        }
        let team = t.page(TEAM, None, 8);
        assert_eq!(team.len(), 1);
        assert!(team[0].by_card_app && team[0].delivery == Some(Delivery::Sent));
        assert_eq!(t.ui.resend(team[0].id), Err(SendError::NotFound));
        t.ui.retry(got[2].id).expect("the owner's own, as before");
        t.ui.resend(got[3].id).expect("the owner's own, as before");
        assert_eq!(t.x(), [Ran::Dm(true), Ran::Dm(true)]);
    }

    /// What an app's feed does with the range: at most 32 ids after `after`, at most 8 messages.
    fn since(t: &T, after: MsgId) -> (Vec<MsgId>, MsgId, bool) {
        let Some((old, new)) = t.ui.message_range() else {
            return (Vec::new(), after, false);
        };
        let lost = after.0 + 1 < old.0;
        let mut last = MsgId(after.0.max(old.0 - 1));
        let mut got = Vec::new();
        for i in (last.0 + 1..=new.0).take(32) {
            if got.len() == 8 {
                break;
            }
            got.push(t.ui.message(MsgId(i)).expect("every id between").id);
            last = MsgId(i);
        }
        (got, last, lost)
    }

    #[test]
    fn the_range_follows_the_history_through_empty_full_and_wrapped() {
        let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
        let cold: &'static UiBridge = Box::leak(Box::new(UiBridge::new(mesh)));
        assert_eq!(cold.handle().message_range(), None, "before the first step");

        let mut t = T::with_cap(10);
        assert_eq!(t.ui.message_range(), None, "empty");
        let to = t.target(dm());
        let send = |t: &mut T| {
            let id = t.ui.send_bound(&to, "x").expect("queued");
            t.x();
            id
        };
        let first = send(&mut t);
        assert_eq!(t.ui.message_range(), Some((first, first)));
        for _ in 1..10 {
            send(&mut t);
        }
        let full = (first, MsgId(first.0 + 9));
        assert_eq!(t.ui.message_range(), Some(full), "exactly full");
        let (got, last, lost) = since(&t, first);
        assert_eq!((got.len(), last, lost), (8, MsgId(first.0 + 8), false));
        for _ in 0..13 {
            send(&mut t);
        }
        let (old, new) = t.ui.message_range().expect("held");
        assert_eq!((old.0, new.0), (first.0 + 13, first.0 + 22), "wrapped");
        assert!(t.ui.message(MsgId(old.0 - 1)).is_none());
        assert!(t.ui.message(MsgId(new.0 + 1)).is_none());
        // Behind the oldest: it starts there, says so, and reaches the newest.
        let (got, last, lost) = since(&t, last);
        assert_eq!((got[0], got.len(), lost), (old, 8, true));
        let (got, last, lost) = since(&t, last);
        assert_eq!((got.len(), last, lost), (2, new, false));
        assert_eq!(since(&t, last), (Vec::new(), new, false));

        // Pages backwards: at most what was asked for, any id is safe to ask with.
        let page = t.page(dm(), None, 8);
        assert_eq!((page.len(), page[7].id), (8, new));
        let page = t.page(dm(), Some(page[0].id), 8);
        assert_eq!((page.len(), page[0].id), (2, old));
        assert!(t.page(dm(), Some(old), 8).is_empty());
        assert!(t.page(dm(), Some(MsgId(0)), 8).is_empty());
        assert_eq!(t.page(dm(), Some(MsgId(new.0 + 500)), 8).len(), 8);
    }
}
