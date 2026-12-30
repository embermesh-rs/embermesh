//! Companion over a link with two apps (a fan-out such as USB plus Bluetooth): the contact dump
//! streams to the app that asked for it, while another app's commands are answered to that app.
//!
//! The link here models only the reply target of `em-app`'s `MultiLink` (a reply goes to the
//! target, a push to every app); its copies to the other app are tested in `em-app`.

use std::boxed::Box;
use std::collections::VecDeque;
use std::vec::Vec;

use meshcore::companion::*;
use meshcore::identity::LocalIdentity;
use meshcore::rng::{CryptoRng, Rng};

use super::*;
use crate::cli::CliCaps;
use crate::link::{ClientId, Frame, LinkBusy, LinkEvent, LinkTrust};
use crate::prefs::BuildDefaults;
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};

type Comp = CompanionRole<QueueRadio<32>, 24, 4>;
type Store = RamStorage<12, 6144>;

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

/// One app: what it sent, what it got, and how many more frames its transport takes.
#[derive(Default)]
struct App {
    rx: VecDeque<Frame>,
    got: Vec<Vec<u8>>,
    room: usize,
}

/// Two apps behind one link, routed by the reply target.
#[derive(Default)]
struct TwoApps {
    apps: [App; 2],
    target: Option<usize>,
    events: VecDeque<LinkEvent>,
    /// App 1 is a TCP client.
    untrusted_1: bool,
    /// Counts app 1's clients: raise it when one replaces another.
    session_1: u16,
}

impl TwoApps {
    fn take(&mut self, i: usize, frame: &[u8]) -> Result<(), LinkBusy> {
        let app = &mut self.apps[i];
        if app.room == 0 {
            return Err(LinkBusy);
        }
        app.room -= 1;
        app.got.push(frame.to_vec());
        Ok(())
    }
}

impl CompanionLink for TwoApps {
    fn is_connected(&self) -> bool {
        true
    }
    fn is_write_busy(&self) -> bool {
        match self.target {
            Some(i) => self.apps[i].room == 0,
            None => self.apps.iter().all(|a| a.room == 0),
        }
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        match self.target {
            Some(i) if frame.first().is_some_and(|&c| c < 0x80) => self.take(i, frame),
            _ => {
                let a = self.take(0, frame);
                let b = self.take(1, frame);
                a.or(b)
            }
        }
    }
    fn try_send_private(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        match self.target {
            Some(i) => self.take(i, frame),
            None => Ok(()),
        }
    }
    fn reply_target(&self) -> Option<ClientId> {
        self.target.map(|i| {
            let session = if i == 1 { self.session_1 } else { 0 };
            ClientId::default().with_session(session).via(i == 1)
        })
    }
    fn set_reply_target(&mut self, to: Option<ClientId>) {
        self.target = to.map(|c| usize::from(c.split().0));
        if self.reply_target() != to {
            self.target = None;
        }
    }
    fn try_recv(&mut self) -> Option<Frame> {
        self.try_recv_with_trust().map(|(f, _)| f)
    }
    /// App 1 is untrusted when `untrusted_1` is set (a TCP client).
    fn try_recv_with_trust(&mut self) -> Option<(Frame, LinkTrust)> {
        let (i, f) = (0..2).find_map(|i| self.apps[i].rx.pop_front().map(|f| (i, f)))?;
        self.target = Some(i);
        let trust = if i == 1 && self.untrusted_1 {
            LinkTrust::Untrusted
        } else {
            LinkTrust::Trusted
        };
        Some((f, trust))
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }
}

struct Node {
    role: Box<Comp>,
    rig: Rig,
    link: TwoApps,
    t: u32,
}

impl Node {
    fn new() -> Box<Self> {
        let b = BuildDefaults::default();
        let mut prefs = NodePrefs::companion(&b);
        prefs.v_contact_enabled = 0;
        let mut store = Store::new();
        block_on(crate::datastore::CompanionStore::new(&mut store, b).save_prefs(&prefs))
            .expect("seed prefs");
        let cfg = BootCfg {
            firmware_version: "v1.19.0-zephcore",
            build_date: "7 Dec 2026",
            manufacturer: "test",
            build: b,
            cli_caps: CliCaps::repeater(),
            build_epoch: 0,
            adv_blob_slots: 20,
        };
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(1_700_000_000);
        rig.rng = XorShiftRng(9);
        let mut link = TwoApps::default();
        let mut role = Box::new(Comp::blank(QueueRadio::new()));
        {
            let mut sys = rig.sys();
            sys.link = &mut link;
            block_on(role.boot_in_place(
                &mut store,
                &cfg,
                &mut sys,
                &mut TestCrypto(XorShiftRng(9 ^ 0x5555)),
            ))
            .expect("boot");
        }
        link.apps[0].room = usize::MAX;
        link.apps[1].room = usize::MAX;
        link.events.push_back(LinkEvent::Connected);
        let mut n = Box::new(Self {
            role,
            rig,
            link,
            t: 0,
        });
        n.step();
        n
    }

    fn step(&mut self) {
        self.rig.clock.set(self.t);
        for ev in [MeshEvent::LINK_RX, MeshEvent::TIMER] {
            let mut sys = self.rig.sys();
            sys.link = &mut self.link;
            self.role.on_event(ev, &mut sys);
        }
    }

    /// App `i` sends `frame`; one step.
    fn send(&mut self, i: usize, frame: &[u8]) {
        let f = Frame::from_slice(frame).expect("frame fits");
        self.link.apps[i].rx.push_back(f);
        self.step();
    }

    fn take_got(&mut self, i: usize) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.link.apps[i].got)
    }
}

fn add_contact(seed: u64) -> Vec<u8> {
    let key = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(seed)))
        .identity()
        .pub_key;
    let mut f = std::vec![CMD_ADD_UPDATE_CONTACT];
    f.extend_from_slice(&key);
    f.extend_from_slice(&[1, 0, 0xFF]);
    f.extend_from_slice(&[0; 64]);
    f.extend_from_slice(&[b'c'; 32]);
    f.extend_from_slice(&5u32.to_le_bytes());
    f
}

fn codes(frames: &[Vec<u8>]) -> Vec<u8> {
    frames.iter().map(|f| f[0]).collect()
}

#[test]
fn the_contact_dump_streams_to_the_app_that_asked_while_another_app_is_answered() {
    let mut n = Node::new();
    for i in 0..6 {
        n.send(0, &add_contact(700 + i));
    }
    assert_eq!(n.take_got(0), std::vec![std::vec![RESP_CODE_OK]; 6]);

    // App 0 asks for the dump but its transport takes only 3 frames for now.
    n.link.apps[0].room = 3;
    n.send(0, &[CMD_GET_CONTACTS]);
    assert_eq!(
        codes(&n.take_got(0)),
        [
            RESP_CODE_CONTACTS_START,
            RESP_CODE_CONTACT,
            RESP_CODE_CONTACT
        ]
    );
    assert!(n.role.iter.active);

    // App 1 sends a command mid-dump: its reply goes to it, and no dump frame does.
    n.send(1, &[CMD_DEVICE_QUERY, 3]);
    let got1 = n.take_got(1);
    assert_eq!(codes(&got1), [RESP_CODE_DEVICE_INFO]);
    // The commands' target is back after the dump's turn.
    assert_eq!(n.link.target, Some(1));

    // App 0 reads again: the rest of the dump reaches it, in order, and only it.
    n.link.apps[0].room = usize::MAX;
    for _ in 0..3 {
        n.t += LINK_RETRY_MS;
        n.step();
    }
    let rest = n.take_got(0);
    assert_eq!(codes(&rest[..4]), [RESP_CODE_CONTACT; 4]);
    assert_eq!(rest.last().map(|f| f[0]), Some(RESP_CODE_END_OF_CONTACTS));
    assert_eq!(rest.len(), 5);
    assert!(!n.role.iter.active);
    assert!(
        n.take_got(1)
            .iter()
            .all(|f| f[0] != RESP_CODE_CONTACT && f[0] != RESP_CODE_END_OF_CONTACTS)
    );
    assert_eq!(n.link.target, Some(1));
}

#[test]
fn a_stalled_dump_app_does_not_hold_up_another_apps_commands() {
    let mut n = Node::new();
    for i in 0..3 {
        n.send(0, &add_contact(800 + i));
    }
    n.take_got(0);
    n.link.apps[0].room = 1;
    n.send(0, &[CMD_GET_CONTACTS]);
    assert_eq!(codes(&n.take_got(0)), [RESP_CODE_CONTACTS_START]);
    // App 0 never reads again; app 1 is answered every time.
    for _ in 0..3 {
        n.send(1, &[CMD_DEVICE_QUERY, 3]);
        assert_eq!(codes(&n.take_got(1)), [RESP_CODE_DEVICE_INFO]);
    }
    assert!(n.role.iter.active);
    assert!(n.take_got(0).is_empty());
}

const APP_START: &[u8] = &[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b't'];

#[test]
fn a_tcp_app_start_leaves_another_apps_dump_and_sync_alone() {
    let mut n = Node::new();
    n.link.untrusted_1 = true;
    for i in 0..4 {
        n.send(0, &add_contact(820 + i));
    }
    n.take_got(0);
    // App 0 (Bluetooth) is mid-dump and mid-sync.
    n.link.apps[0].room = 2;
    n.send(0, &[CMD_GET_CONTACTS]);
    assert!(n.role.iter.active);
    n.role.h().sync_pending = true;
    n.role.h().hold_msgwait = false;
    // The TCP client starts its session.
    n.send(1, APP_START);
    assert!(n.role.iter.active, "the Bluetooth app's dump goes on");
    assert!(n.role.h().sync_pending);
    assert!(!n.role.h().hold_msgwait);
    n.take_got(1);
    // The dump completes to app 0.
    n.take_got(0);
    n.link.apps[0].room = usize::MAX;
    n.t += LINK_RETRY_MS;
    n.step();
    assert_eq!(
        n.take_got(0).last().map(|f| f[0]),
        Some(RESP_CODE_END_OF_CONTACTS)
    );
    assert!(n.take_got(1).iter().all(|f| f[0] != RESP_CODE_CONTACT));
}

#[test]
fn a_tcp_app_start_ends_the_dump_it_asked_for() {
    let mut n = Node::new();
    n.link.untrusted_1 = true;
    for i in 0..4 {
        n.send(0, &add_contact(840 + i));
    }
    n.link.apps[1].room = 2;
    n.send(1, &[CMD_GET_CONTACTS]);
    assert!(n.role.iter.active);
    n.link.apps[1].room = usize::MAX;
    n.link.apps[1]
        .rx
        .push_back(Frame::from_slice(APP_START).expect("fits"));
    n.step();
    assert!(!n.role.iter.active);
    assert!(
        n.take_got(1)
            .iter()
            .all(|f| f[0] != RESP_CODE_END_OF_CONTACTS)
    );
}

#[test]
fn a_trusted_app_start_still_resets_the_session() {
    let mut n = Node::new();
    for i in 0..4 {
        n.send(0, &add_contact(860 + i));
    }
    n.link.apps[0].room = 2;
    n.send(0, &[CMD_GET_CONTACTS]);
    n.role.h().sync_pending = true;
    n.send(1, APP_START);
    assert!(!n.role.iter.active);
    assert!(!n.role.h().sync_pending);
    assert!(n.role.h().hold_msgwait);
}

/// Queues two messages for the apps, told apart by their second byte.
fn with_two_messages(n: &mut Node) {
    for i in 1..=2 {
        n.role
            .h()
            .offline
            .push(&[RESP_CODE_CONTACT_MSG_RECV_V3, i], &mut false);
    }
}

/// App `i` asks for the next message; what it got.
fn sync_next(n: &mut Node, i: usize) -> Vec<u8> {
    n.take_got(i);
    n.send(i, &[CMD_SYNC_NEXT_MESSAGE]);
    n.take_got(i).remove(0)
}

#[test]
fn a_message_its_client_never_confirmed_goes_to_the_client_that_replaced_it() {
    let mut n = Node::new();
    n.link.untrusted_1 = true;
    with_two_messages(&mut n);
    assert_eq!(sync_next(&mut n, 1), [RESP_CODE_CONTACT_MSG_RECV_V3, 1]);
    // Another TCP client takes over; app 0 stays connected, so no session ends.
    n.link.session_1 += 1;
    assert_eq!(sync_next(&mut n, 1), [RESP_CODE_CONTACT_MSG_RECV_V3, 1]);
    // Its own requests confirm as always.
    assert_eq!(sync_next(&mut n, 1), [RESP_CODE_CONTACT_MSG_RECV_V3, 2]);
    assert_eq!(sync_next(&mut n, 1), [RESP_CODE_NO_MORE_MESSAGES]);
}

#[test]
fn a_replaced_tcp_client_leaves_another_apps_pending_message_alone() {
    let mut n = Node::new();
    n.link.untrusted_1 = true;
    with_two_messages(&mut n);
    assert_eq!(sync_next(&mut n, 0), [RESP_CODE_CONTACT_MSG_RECV_V3, 1]);
    n.link.session_1 += 1;
    n.send(1, APP_START);
    // App 0 is still there, so its next request confirms the message.
    assert_eq!(sync_next(&mut n, 0), [RESP_CODE_CONTACT_MSG_RECV_V3, 2]);
    assert_eq!(sync_next(&mut n, 0), [RESP_CODE_NO_MORE_MESSAGES]);
}

#[test]
fn two_connected_apps_that_sync_in_turns_still_empty_the_queue() {
    let mut n = Node::new();
    with_two_messages(&mut n);
    assert_eq!(sync_next(&mut n, 0), [RESP_CODE_CONTACT_MSG_RECV_V3, 1]);
    assert_eq!(sync_next(&mut n, 1), [RESP_CODE_CONTACT_MSG_RECV_V3, 2]);
    assert_eq!(sync_next(&mut n, 0), [RESP_CODE_NO_MORE_MESSAGES]);
}
