//! The companion's side of the on-device chat UI ([`UiRole`], feature `ui-tap`): drains the tap,
//! runs UI commands through the same send paths the app commands use, and lends the tables.
//!
//! A DM sent from the screen is registered in the ACK table like one from the app, so the app
//! may get a `SEND_CONFIRMED` for a tag it never saw; apps ignore unknown tags. Nothing here
//! logs: the commands carry message text.

use meshcore::advert::ADV_TYPE_NONE;
use meshcore::chat::{ChannelDetails, ContactInfo, MAX_TEXT_LEN, SendError, SendRoute};
use meshcore::radio::Radio;

use super::CompanionRole;
use crate::role::{Role, Sys};
use crate::ui_tap::{NodeFacts, TapSink, UiCommand, UiRefusal, UiReply, UiRole};

/// The role's send errors as the UI's refusals.
fn refusal(e: SendError) -> UiRefusal {
    match e {
        SendError::UnknownContact | SendError::BadKey => UiRefusal::NotFound,
        SendError::TooLong => UiRefusal::TooLong,
        SendError::NoPacket => UiRefusal::NoPacket,
    }
}

/// MHz or kHz as a float to the next unit down, rounded (prefs hold the radio as floats).
fn milli(x: f32) -> u32 {
    let v = x * 1000.0 + 0.5;
    // A float-to-int `as` saturates; negative and NaN become 0.
    v as u32
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    fn ui_send_dm(
        &mut self,
        to: &[u8; 6],
        attempt: u8,
        ts: Option<u32>,
        text: &[u8],
        sys: &mut Sys<'_>,
    ) -> UiReply {
        if text.len() > MAX_TEXT_LEN || (attempt > 3 && text.len() > MAX_TEXT_LEN - 2) {
            return UiReply::Refused(UiRefusal::TooLong);
        }
        let now = sys.env.ms.millis();
        self.chat(sys, |h, c| {
            let Some(i) = c.tables().contact_index(to, to.len()) else {
                return UiReply::Refused(UiRefusal::NotFound);
            };
            let key = c.contacts()[i].id.pub_key;
            let ts = ts.unwrap_or_else(|| c.unique_time());
            match c.send_message(h, &key, ts, attempt, text) {
                Ok(s) => {
                    if s.token != 0 {
                        h.add_pending_ack(s.token, key, now);
                    }
                    UiReply::DmSent {
                        ts,
                        ack: s.token,
                        flood: s.route == SendRoute::Flood,
                        timeout_ms: s.est_timeout_ms,
                    }
                }
                Err(e) => UiReply::Refused(refusal(e)),
            }
        })
    }

    fn ui_send_channel(&mut self, idx: u8, text: &[u8], sys: &mut Sys<'_>) -> UiReply {
        self.chat(sys, |h, c| {
            let Some(ch) = c
                .tables()
                .channel(usize::from(idx))
                .filter(|d| !d.is_empty_slot())
                .map(|d| d.channel.clone())
            else {
                return UiReply::Refused(UiRefusal::NotFound);
            };
            let ts = c.unique_time();
            let name = h.prefs.node_name;
            match c.send_group_message(h, ts, &ch, &name, text) {
                Ok(()) => UiReply::ChannelSent { ts },
                Err(e) => UiReply::Refused(refusal(e)),
            }
        })
    }
}

impl<R: Radio, const C: usize, const CH: usize> UiRole for CompanionRole<R, C, CH> {
    fn ui_drain(&mut self, sink: &mut dyn TapSink) {
        self.h().ui_tap.drain(sink);
    }

    fn ui_command(&mut self, cmd: &UiCommand<'_>, sys: &mut Sys<'_>) -> UiReply {
        // The radio would refuse the frame anyway; say why instead of queueing it.
        if !sys.radio.tx_gate().is_open() {
            return UiReply::Refused(UiRefusal::TxOff);
        }
        match *cmd {
            UiCommand::SendDm {
                to,
                attempt,
                ts,
                text,
            } => self.ui_send_dm(&to, attempt, ts, text, sys),
            UiCommand::SendChannel { idx, text } => self.ui_send_channel(idx, text, sys),
            UiCommand::Advert { flood } => {
                if self.send_self_advert(flood, sys) {
                    UiReply::AdvertSent
                } else {
                    UiReply::Refused(UiRefusal::NoPacket)
                }
            }
        }
    }

    fn ui_tables_gen(&self) -> u32 {
        self.handler().ui_gen
    }

    fn ui_for_each_contact(&mut self, f: &mut dyn FnMut(&ContactInfo)) {
        let t = self.zc.inner_mut().tables();
        t.contacts()
            .iter()
            .filter(|c| !c.is_empty_slot() && c.adv_type != ADV_TYPE_NONE)
            .for_each(f);
    }

    fn ui_for_each_channel(&mut self, f: &mut dyn FnMut(u8, &ChannelDetails)) {
        let t = self.zc.inner_mut().tables();
        for (i, d) in t.channels().iter().enumerate() {
            if d.is_empty_slot() {
                continue;
            }
            let Ok(i) = u8::try_from(i) else { break };
            f(i, d);
        }
    }

    fn ui_facts(&mut self, out: &mut NodeFacts, rtc_now: u32) {
        out.snap = crate::ui::UiSnap::default();
        Role::ui_snapshot(self, &mut out.snap, rtc_now);
        out.clock_valid = self.clock_valid(rtc_now);
        out.pub_key = self.identity().pub_key;
        let p = self.prefs();
        out.name = p.node_name;
        out.freq_khz = milli(p.freq);
        out.bw_hz = milli(p.bw);
        out.sf = p.sf;
        out.cr = p.cr;
        out.tx_dbm = p.tx_power_dbm;
        out.ble_pin = p.ble_pin;
        out.ble_disabled = p.ble_disabled != 0;
        let t = self.zc.inner_mut().tables();
        let n = t
            .contacts()
            .iter()
            .filter(|c| !c.is_empty_slot() && c.adv_type != ADV_TYPE_NONE)
            .count();
        out.contacts = u16::try_from(n).unwrap_or(u16::MAX);
    }
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::vec;
    use std::vec::Vec;

    use meshcore::companion::*;
    use meshcore::rng::{CryptoRng, Rng};
    use meshcore::txt::TXT_TYPE_PLAIN;

    use super::*;
    use crate::cli::CliCaps;
    use crate::datastore::CompanionStore;
    use crate::effects::Effects;
    use crate::prefs::{BuildDefaults, NodePrefs};
    use crate::role::{BootCfg, BootInPlace, MeshEvent};
    use crate::storage::ram::{RamStorage, block_on};
    use crate::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
    use crate::tx_guard::TxGate;
    use crate::ui_tap::{TapFrom, TapMsg};

    type Comp = CompanionRole<QueueRadio<32>, 24, 4>;
    const T0_RTC: u32 = 1_700_000_000;

    struct TestCrypto(XorShiftRng);
    impl Rng for TestCrypto {
        fn fill_bytes(&mut self, d: &mut [u8]) {
            self.0.fill_bytes(d);
        }
    }
    impl CryptoRng for TestCrypto {}

    struct Node {
        role: Box<Comp>,
        rig: Rig,
        t: u32,
    }

    impl Node {
        /// A booted, configured, app-connected companion (v-contact off).
        fn new(seed: u64) -> Self {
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
            rig.rtc = ManualRtc(T0_RTC);
            rig.rng = XorShiftRng(seed);
            let mut role = Box::new(Comp::blank(QueueRadio::new()));
            block_on(role.boot_in_place(
                &mut store,
                &cfg,
                &mut rig.sys(),
                &mut TestCrypto(XorShiftRng(seed ^ 0x5555)),
            ))
            .expect("boot");
            let mut n = Self { role, rig, t: 0 };
            n.rig.link.connect();
            n.step();
            n
        }

        fn step(&mut self) -> Effects {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            let fx = self
                .role
                .on_event(MeshEvent::LINK_RX | MeshEvent::TIMER, &mut sys);
            while self.rig.link.pop_tx().is_some() {}
            fx
        }

        fn cmd(&mut self, frame: &[u8]) {
            assert!(self.rig.link.push_rx(frame));
            self.step();
        }

        fn ui(&mut self, c: &UiCommand<'_>) -> UiReply {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            self.role.ui_command(c, &mut sys)
        }

        fn drain(&mut self) -> Rec {
            let mut r = Rec::default();
            self.role.ui_drain(&mut r);
            r
        }

        fn key(&self) -> [u8; 32] {
            self.role.identity().pub_key
        }

        fn prefix(&self) -> [u8; 6] {
            let mut p = [0; 6];
            p.copy_from_slice(&self.key()[..6]);
            p
        }
    }

    /// Runs both nodes for `ms`, delivering every transmitted frame to the other.
    fn run(a: &mut Node, b: &mut Node, ms: u32) {
        for _ in 0..ms / 10 {
            a.t += 10;
            b.t += 10;
            a.step();
            b.step();
            while let Some(f) = a.role.mesh.radio().tx_log.pop_front() {
                b.role.mesh.radio().push_rx(&f, 32, -60);
            }
            while let Some(f) = b.role.mesh.radio().tx_log.pop_front() {
                a.role.mesh.radio().push_rx(&f, 32, -60);
            }
        }
    }

    fn pair() -> (Node, Node) {
        let mut a = Node::new(1);
        let mut b = Node::new(2);
        for n in [&mut a, &mut b] {
            n.cmd(&[CMD_DEVICE_QUERY, 3]);
            n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
        }
        a.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        b.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        (a, b)
    }

    #[derive(Default)]
    struct Rec {
        msgs: Vec<(TapFrom, u8, u32, Vec<u8>)>,
        acks: Vec<u32>,
    }

    impl TapSink for Rec {
        fn message(&mut self, m: &TapMsg<'_>) {
            self.msgs
                .push((m.from, m.txt_type, m.sender_ts, m.text.to_vec()));
        }
        fn acked(&mut self, ack: u32, _rtt_ms: u32) {
            self.acks.push(ack);
        }
        fn dropped(&mut self, _n: u16) {}
    }

    #[test]
    fn received_dm_and_channel_message_are_tapped() {
        let (mut a, mut b) = pair();
        a.drain();
        let mut f = vec![CMD_SEND_TXT_MSG, TXT_TYPE_PLAIN, 0];
        f.extend_from_slice(&(T0_RTC + 3).to_le_bytes());
        f.extend_from_slice(&a.key()[..6]);
        f.extend_from_slice(b"hello a");
        b.cmd(&f);
        let mut g = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
        g.extend_from_slice(&(T0_RTC + 4).to_le_bytes());
        g.extend_from_slice(b"to all");
        b.cmd(&g);
        run(&mut a, &mut b, 3000);
        let r = a.drain();
        let dm = r
            .msgs
            .iter()
            .find(|m| m.0 == TapFrom::Contact(b.prefix()))
            .expect("DM tapped");
        assert_eq!((dm.1, dm.2), (TXT_TYPE_PLAIN, T0_RTC + 3));
        assert_eq!(meshcore::txt::c_str(&dm.3), b"hello a");
        let ch = r
            .msgs
            .iter()
            .find(|m| m.0 == TapFrom::Channel(0))
            .expect("channel message tapped");
        assert!(meshcore::txt::c_str(&ch.3).ends_with(b": to all"));
        // Drained: the ring is empty now.
        assert!(a.drain().msgs.is_empty());
        // The app's offline queue still holds both.
        assert_eq!(a.role.handler().offline_queue_len(), 2);
    }

    #[test]
    fn ui_dm_goes_out_and_its_ack_is_tapped() {
        let (mut a, mut b) = pair();
        a.drain();
        let r = a.ui(&UiCommand::SendDm {
            to: b.prefix(),
            attempt: 0,
            ts: None,
            text: b"hi b",
        });
        let UiReply::DmSent {
            ts,
            ack,
            timeout_ms,
            ..
        } = r
        else {
            panic!("not sent: {r:?}");
        };
        assert!(ts >= T0_RTC && ack != 0 && timeout_ms > 0);
        run(&mut a, &mut b, 4000);
        let rb = b.drain();
        assert!(
            rb.msgs
                .iter()
                .any(|m| m.0 == TapFrom::Contact(a.prefix()) && m.2 == ts)
        );
        assert_eq!(a.drain().acks, [ack], "the matched ACK is tapped once");

        // A given timestamp is kept (a retry).
        let r = a.ui(&UiCommand::SendDm {
            to: b.prefix(),
            attempt: 1,
            ts: Some(ts),
            text: b"hi b",
        });
        assert!(matches!(r, UiReply::DmSent { ts: t, .. } if t == ts));
    }

    #[test]
    fn ui_channel_and_advert_commands_queue_packets() {
        let (mut a, _b) = pair();
        while a.role.mesh.radio().tx_log.pop_front().is_some() {}
        assert!(matches!(
            a.ui(&UiCommand::SendChannel { idx: 0, text: b"x" }),
            UiReply::ChannelSent { .. }
        ));
        assert_eq!(
            a.ui(&UiCommand::Advert { flood: false }),
            UiReply::AdvertSent
        );
        for _ in 0..300 {
            a.t += 10;
            a.step();
        }
        assert!(a.role.mesh.radio().tx_log.len() >= 2);
    }

    #[test]
    fn ui_commands_are_refused_with_a_reason() {
        let (mut a, b) = pair();
        assert_eq!(
            a.ui(&UiCommand::SendDm {
                to: [0xEE; 6],
                attempt: 0,
                ts: None,
                text: b"x",
            }),
            UiReply::Refused(UiRefusal::NotFound)
        );
        assert_eq!(
            a.ui(&UiCommand::SendChannel { idx: 3, text: b"x" }),
            UiReply::Refused(UiRefusal::NotFound)
        );
        let long = [b'a'; MAX_TEXT_LEN + 1];
        assert_eq!(
            a.ui(&UiCommand::SendDm {
                to: b.prefix(),
                attempt: 0,
                ts: None,
                text: &long,
            }),
            UiReply::Refused(UiRefusal::TooLong)
        );
        assert_eq!(
            a.ui(&UiCommand::SendDm {
                to: b.prefix(),
                attempt: 4,
                ts: None,
                text: &long[..MAX_TEXT_LEN - 1],
            }),
            UiReply::Refused(UiRefusal::TooLong),
            "past the third retry the attempt byte costs two text bytes"
        );
        a.rig.radio.gate = TxGate::Unconfigured;
        for c in [
            UiCommand::Advert { flood: true },
            UiCommand::SendChannel { idx: 0, text: b"x" },
        ] {
            assert_eq!(a.ui(&c), UiReply::Refused(UiRefusal::TxOff));
        }
    }

    #[test]
    fn tables_gen_moves_on_contact_changes_and_tables_are_lent() {
        let mut a = Node::new(1);
        let mut b = Node::new(2);
        let g0 = a.role.ui_tables_gen();
        let mut n = 0;
        a.role.ui_for_each_contact(&mut |_| n += 1);
        assert_eq!(n, 0);
        b.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        assert_ne!(a.role.ui_tables_gen(), g0);
        let mut keys = Vec::new();
        a.role.ui_for_each_contact(&mut |c| keys.push(c.id.pub_key));
        assert_eq!(keys, [b.key()]);
        let mut chans = Vec::new();
        a.role
            .ui_for_each_channel(&mut |i, d| chans.push((i, d.name_bytes().to_vec())));
        assert_eq!(chans, [(0, b"Public".to_vec())]);

        let mut f = NodeFacts::default();
        a.role.ui_facts(&mut f, T0_RTC + 10);
        assert_eq!(f.pub_key, a.key());
        assert_eq!(f.contacts, 1);
        assert!(f.clock_valid);
        assert!(f.freq_khz > 100_000 && f.bw_hz > 1000 && f.sf >= 5);
        assert_eq!(f.snap.recent_count, 1);
        assert!(a.role.ui_role().is_some(), "the companion offers a UI side");
    }
}
