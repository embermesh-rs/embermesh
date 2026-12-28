//! The companion role over the firmware's real fan-out, `MultiLink<MultiLink<USB, BLE>, TCP>`
//! with the real `TcpLink`, as on the XIAO ESP32-S3 WiFi companion: replies that carry the
//! Bluetooth PIN, signing replies and the contact dump go to the asking app only; a TCP client
//! cannot abort another app's dump or sync; the dump ends when its app leaves. With
//! `wifi.keyexport` on, a TCP app gets the private key it asks for, and nobody else does.

use std::boxed::Box;
use std::collections::VecDeque;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::vec::Vec;

use em_app::MESH;
use em_app::link::{MultiLink, TcpLink, TcpShared};
use embermesh::cli::CliCaps;
use embermesh::datastore::CompanionStore;
use embermesh::link::{CompanionLink, Frame, LinkBusy, LinkEvent};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use embermesh::role::{BootCfg, BootInPlace, MeshEvent, Role};
use embermesh::roles::companion::CompanionRole;
use embermesh::storage::ram::{RamStorage, block_on};
use embermesh::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
use meshcore::companion::*;
use meshcore::identity::LocalIdentity;
use meshcore::rng::{CryptoRng, Rng};

type Comp = CompanionRole<QueueRadio<32>, 24, 4>;
type Store = RamStorage<12, 6144>;
type Links = MultiLink<MultiLink<Leaf, Leaf>, TcpLink>;

/// A Bluetooth PIN that is not the default, so its bytes are easy to look for.
const PIN: u32 = 654_321;

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

/// A USB or Bluetooth link: trusted, takes `room` more frames.
#[derive(Default)]
struct Leaf {
    up: bool,
    room: usize,
    rx: VecDeque<Frame>,
    got: Vec<Vec<u8>>,
    events: VecDeque<LinkEvent>,
}

impl Leaf {
    fn connect(&mut self) {
        self.up = true;
        self.room = usize::MAX;
        self.events.push_back(LinkEvent::Connected);
    }
}

impl CompanionLink for Leaf {
    fn is_connected(&self) -> bool {
        self.up
    }
    fn is_write_busy(&self) -> bool {
        self.up && self.room == 0
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if !self.up {
            return Ok(());
        }
        if self.room == 0 {
            return Err(LinkBusy);
        }
        self.room -= 1;
        self.got.push(frame.to_vec());
        Ok(())
    }
    fn try_recv(&mut self) -> Option<Frame> {
        self.rx.pop_front()
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }
}

/// Which app sends a command.
#[derive(Clone, Copy)]
enum App {
    Usb,
    Ble,
    Tcp,
}

struct Node {
    role: Box<Comp>,
    rig: Rig,
    link: Links,
    tcp: &'static TcpShared,
    t: u32,
}

impl Node {
    /// USB, Bluetooth and TCP all connected.
    fn new() -> Box<Self> {
        Self::with_v_contact(0)
    }

    /// [`new`](Self::new) with `v_contact_enabled` set to `v_contact`.
    fn with_v_contact(v_contact: u8) -> Box<Self> {
        let b = BuildDefaults::default();
        let mut prefs = NodePrefs::companion(&b);
        prefs.v_contact_enabled = v_contact;
        prefs.ble_pin = PIN;
        let mut store = Store::new();
        block_on(CompanionStore::new(&mut store, b).save_prefs(&prefs)).expect("seed prefs");
        let cfg = BootCfg {
            firmware_version: "v1.19.0-zephcore",
            build_date: "7 Dec 2026",
            manufacturer: "test",
            build: b,
            cli_caps: CliCaps {
                companion_wifi: true,
                ..CliCaps::repeater()
            },
            build_epoch: 0,
            adv_blob_slots: 20,
        };
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(1_700_000_000);
        rig.rng = XorShiftRng(9);
        let tcp: &'static TcpShared = Box::leak(Box::new(TcpShared::new()));
        let mut link = MultiLink::new(
            MultiLink::new(Leaf::default(), Leaf::default()),
            TcpLink(tcp),
        );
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
        link.a.a.connect();
        link.a.b.connect();
        tcp.on_connect();
        let mut n = Box::new(Self {
            role,
            rig,
            link,
            tcp,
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

    /// `app` sends `frame`; one step.
    fn send(&mut self, app: App, frame: &[u8]) {
        let f = Frame::from_slice(frame).expect("frame fits");
        match app {
            App::Usb => self.link.a.a.rx.push_back(f),
            App::Ble => self.link.a.b.rx.push_back(f),
            App::Tcp => self.tcp.rx.try_send(f).expect("tcp rx room"),
        }
        self.step();
    }

    /// What `app` received since the last call.
    fn got(&mut self, app: App) -> Vec<Vec<u8>> {
        match app {
            App::Usb => core::mem::take(&mut self.link.a.a.got),
            App::Ble => core::mem::take(&mut self.link.a.b.got),
            App::Tcp => core::iter::from_fn(|| self.tcp.tx.try_receive().ok())
                .map(|f| f.to_vec())
                .collect(),
        }
    }

    fn clear(&mut self) {
        for a in [App::Usb, App::Ble, App::Tcp] {
            self.got(a);
        }
    }
}

fn codes(frames: &[Vec<u8>]) -> Vec<u8> {
    frames.iter().map(|f| f[0]).collect()
}

/// Whether the PIN's bytes (as `DeviceInfo` carries it) appear in any frame.
fn holds_pin(frames: &[Vec<u8>]) -> bool {
    let pin = PIN.to_le_bytes();
    frames.iter().any(|f| f.windows(4).any(|w| w == pin))
}

fn add_contact(seed: u64) -> Vec<u8> {
    let key = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(seed)))
        .identity()
        .pub_key;
    let mut f = vec![CMD_ADD_UPDATE_CONTACT];
    f.extend_from_slice(&key);
    f.extend_from_slice(&[1, 0, 0xFF]);
    f.extend_from_slice(&[0; 64]);
    f.extend_from_slice(&[b'c'; 32]);
    f.extend_from_slice(&5u32.to_le_bytes());
    f
}

fn with_contacts(n: &mut Node, count: u64) {
    for i in 0..count {
        n.send(App::Usb, &add_contact(900 + i));
    }
    n.clear();
}

#[test]
fn the_bluetooth_pin_reaches_only_the_trusted_app_that_asked() {
    let mut n = Node::new();
    n.clear();
    for asker in [App::Ble, App::Usb] {
        n.send(asker, &[CMD_DEVICE_QUERY, 3]);
        let mine = n.got(asker);
        assert_eq!(codes(&mine), [RESP_CODE_DEVICE_INFO]);
        let d = DeviceInfo::decode(&mine[0]).expect("device info");
        assert_eq!(d.ble_pin, PIN, "the asking app gets the PIN");
        for other in [App::Usb, App::Ble, App::Tcp] {
            if !matches!((asker, other), (App::Ble, App::Ble) | (App::Usb, App::Usb)) {
                assert!(
                    n.got(other).is_empty(),
                    "no copy of DEVICE_INFO with the PIN"
                );
            }
        }
    }
    // Asked over TCP: the PIN is zeroed, and the copies (zeroed too) give nothing away.
    n.send(App::Tcp, &[CMD_DEVICE_QUERY, 3]);
    let tcp = n.got(App::Tcp);
    assert_eq!(codes(&tcp), [RESP_CODE_DEVICE_INFO]);
    assert_eq!(DeviceInfo::decode(&tcp[0]).expect("device info").ble_pin, 0);
    let (usb, ble) = (n.got(App::Usb), n.got(App::Ble));
    assert!(!holds_pin(&tcp) && !holds_pin(&usb) && !holds_pin(&ble));
}

#[test]
fn signing_replies_are_never_copied_to_another_app() {
    let mut n = Node::new();
    n.clear();
    n.send(App::Ble, &[CMD_SIGN_START]);
    n.send(App::Ble, &[CMD_SIGN_DATA, 1, 2, 3]);
    n.send(App::Ble, &[CMD_SIGN_FINISH]);
    assert_eq!(
        codes(&n.got(App::Ble)),
        [RESP_CODE_SIGN_START, RESP_CODE_OK, RESP_CODE_SIGNATURE]
    );
    assert!(n.got(App::Tcp).is_empty());
    assert!(n.got(App::Usb).is_empty());
    // An error in the session is not copied either.
    n.send(App::Usb, &[CMD_SIGN_FINISH]);
    assert_eq!(n.got(App::Usb), [vec![RESP_CODE_ERR, ERR_CODE_BAD_STATE]]);
    assert!(n.got(App::Tcp).is_empty() && n.got(App::Ble).is_empty());
    // Over TCP signing is refused, as before.
    n.send(App::Tcp, &[CMD_SIGN_START]);
    assert_eq!(codes(&n.got(App::Tcp)), [RESP_CODE_DISABLED]);
}

#[test]
fn the_contact_dump_goes_to_its_app_only_while_others_are_answered() {
    let mut n = Node::new();
    with_contacts(&mut n, 6);
    // Bluetooth asks; its link takes 3 frames for now.
    n.link.a.b.room = 3;
    n.send(App::Ble, &[CMD_GET_CONTACTS]);
    assert_eq!(
        codes(&n.got(App::Ble)),
        [
            RESP_CODE_CONTACTS_START,
            RESP_CODE_CONTACT,
            RESP_CODE_CONTACT
        ]
    );
    // TCP and USB send commands mid-dump: each gets its own reply, no dump frame.
    n.send(App::Tcp, &[CMD_GET_BATT_AND_STORAGE]);
    n.send(App::Usb, &[CMD_GET_BATT_AND_STORAGE]);
    let (tcp, usb) = (n.got(App::Tcp), n.got(App::Usb));
    let dump = [
        RESP_CODE_CONTACTS_START,
        RESP_CODE_CONTACT,
        RESP_CODE_END_OF_CONTACTS,
    ];
    assert!(codes(&tcp).iter().all(|c| !dump.contains(c)), "{tcp:02x?}");
    assert!(codes(&usb).iter().all(|c| !dump.contains(c)), "{usb:02x?}");
    assert!(codes(&tcp).contains(&RESP_CODE_BATT_AND_STORAGE));
    // A TCP APP_START does not abort the Bluetooth app's dump.
    n.send(App::Tcp, &[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b't']);
    n.clear_tcp_and_usb();
    // Bluetooth reads again: the rest of the dump, in order, to it only.
    n.link.a.b.room = usize::MAX;
    for _ in 0..4 {
        n.t += 20;
        n.step();
    }
    let rest = n.got(App::Ble);
    assert_eq!(codes(&rest[..4]), [RESP_CODE_CONTACT; 4]);
    assert_eq!(rest.last().map(|f| f[0]), Some(RESP_CODE_END_OF_CONTACTS));
    let (tcp, usb) = (n.got(App::Tcp), n.got(App::Usb));
    assert!(codes(&tcp).iter().all(|c| !dump.contains(c)), "{tcp:02x?}");
    assert!(codes(&usb).iter().all(|c| !dump.contains(c)), "{usb:02x?}");
}

#[test]
fn a_dump_tcp_asked_for_goes_to_tcp_only() {
    let mut n = Node::new();
    with_contacts(&mut n, 3);
    n.send(App::Tcp, &[CMD_GET_CONTACTS]);
    assert_eq!(
        codes(&n.got(App::Tcp)),
        [
            RESP_CODE_CONTACTS_START,
            RESP_CODE_CONTACT,
            RESP_CODE_CONTACT,
            RESP_CODE_CONTACT,
            RESP_CODE_END_OF_CONTACTS
        ]
    );
    assert!(n.got(App::Ble).is_empty() && n.got(App::Usb).is_empty());
}

/// A dump longer than the TCP queue reaches the client whole and in order, with a push sent
/// meanwhile, however slowly the client reads.
#[test]
fn a_long_dump_over_tcp_loses_nothing() {
    const N: usize = 15; // the test node holds 16
    for per_step in [1, 3, 100] {
        let mut n = Node::new();
        with_contacts(&mut n, N as u64);
        let dropped = n.tcp.dropped();
        n.send(App::Tcp, &[CMD_GET_CONTACTS]);
        let mut got = Vec::new();
        for i in 0..200 {
            if i == 1 {
                use embermesh::link::CompanionLink as _;
                n.link.try_send(&[0x83]).unwrap();
            }
            got.extend(core::iter::from_fn(|| n.tcp.tx.try_receive().ok()).take(per_step));
            n.t += 20;
            n.step();
        }
        let codes: Vec<u8> = got.iter().map(|f| f[0]).filter(|c| *c < 0x80).collect();
        assert_eq!(codes[0], RESP_CODE_CONTACTS_START);
        assert_eq!(codes[1..=N], [RESP_CODE_CONTACT; N]);
        assert_eq!(codes[N + 1..], [RESP_CODE_END_OF_CONTACTS]);
        let mut keys: Vec<_> = got
            .iter()
            .filter(|f| f[0] == RESP_CODE_CONTACT)
            .map(|f| f[1..33].to_vec())
            .collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), N, "each contact once");
        assert!(got.iter().any(|f| f[0] == 0x83), "the push was not lost");
        assert_eq!(n.tcp.dropped(), dropped);
    }
}

#[test]
fn the_dump_ends_when_its_app_leaves_while_another_stays() {
    let mut n = Node::new();
    with_contacts(&mut n, 6);
    n.link.a.b.room = 2;
    n.send(App::Ble, &[CMD_GET_CONTACTS]);
    assert_eq!(n.got(App::Ble).len(), 2);
    // Bluetooth drops; USB and TCP stay.
    n.link.a.b.up = false;
    n.link.a.b.events.push_back(LinkEvent::Disconnected);
    for _ in 0..4 {
        n.t += 20;
        n.step();
    }
    for app in [App::Usb, App::Tcp] {
        let got = n.got(app);
        assert!(
            codes(&got)
                .iter()
                .all(|&c| c != RESP_CODE_CONTACT && c != RESP_CODE_END_OF_CONTACTS),
            "{got:02x?}"
        );
    }
    // The dump is over: USB may start its own.
    n.send(App::Usb, &[CMD_GET_CONTACTS]);
    let usb = n.got(App::Usb);
    assert_eq!(usb[0][0], RESP_CODE_CONTACTS_START);
    assert_eq!(usb.last().map(|f| f[0]), Some(RESP_CODE_END_OF_CONTACTS));
}

/// A TCP client that replaces another, with one look of the node in between (the socket task waits
/// for it), gets nothing of the old client's dump, although USB and Bluetooth stay connected.
#[test]
fn a_new_tcp_client_gets_nothing_of_the_old_ones_dump() {
    let mut n = Node::new();
    with_contacts(&mut n, 20);
    n.clear();
    n.send(App::Tcp, &[CMD_GET_CONTACTS]);
    assert!(!n.tcp.tx.is_empty(), "the dump runs and waits for room");
    n.tcp.on_disconnect();
    n.t += 20;
    n.step();
    n.tcp.on_connect();
    for _ in 0..4 {
        n.t += 20;
        n.step();
        assert!(n.got(App::Tcp).is_empty());
    }
    // It gets a whole list of its own when it asks.
    n.send(App::Tcp, &[CMD_GET_CONTACTS]);
    assert_eq!(n.got(App::Tcp)[0][0], RESP_CODE_CONTACTS_START);
}

/// The same while a reply to USB waits for its busy link, which holds up all other replies: the
/// new client gets none of the old dump once USB reads again, and USB gets its reply.
#[test]
fn a_busy_usb_app_does_not_keep_the_old_clients_dump_alive() {
    for look_between in [true, false] {
        let mut n = Node::new();
        with_contacts(&mut n, 20);
        n.send(App::Tcp, &[CMD_GET_CONTACTS]);
        assert!(!n.tcp.tx.is_empty(), "the dump runs and waits for room");
        n.link.a.a.room = 0;
        n.send(App::Usb, &[CMD_GET_BATT_AND_STORAGE]);
        n.tcp.on_disconnect();
        if look_between {
            n.t += 20;
            n.step();
        }
        n.tcp.on_connect();
        n.t += 20;
        n.step();
        n.link.a.a.room = usize::MAX;
        for _ in 0..4 {
            n.t += 20;
            n.step();
        }
        assert_eq!(codes(&n.got(App::Usb)), [RESP_CODE_BATT_AND_STORAGE]);
        let dump = [
            RESP_CODE_CONTACTS_START,
            RESP_CODE_CONTACT,
            RESP_CODE_END_OF_CONTACTS,
        ];
        let tcp = codes(&n.got(App::Tcp));
        assert!(tcp.iter().all(|c| !dump.contains(c)), "{tcp:02x?}");
    }
}

/// A node with one message stored for the apps: the v-contact's answer to a command.
fn with_message() -> Box<Node> {
    with_messages(&["get name"])
}

/// A node with one message stored for each of `commands`: the v-contact's answers.
fn with_messages(commands: &[&str]) -> Box<Node> {
    let mut n = Node::with_v_contact(1);
    n.send(App::Usb, &[CMD_GET_CONTACTS]);
    let contacts = n.got(App::Usb);
    let v = contacts
        .iter()
        .find(|f| f[0] == RESP_CODE_CONTACT)
        .expect("the v-contact is listed");
    for (i, command) in (0u32..).zip(commands) {
        let mut f = vec![CMD_SEND_TXT_MSG, 0, 0];
        f.extend_from_slice(&(1_700_000_000 + i).to_le_bytes());
        f.extend_from_slice(&v[1..7]);
        f.extend_from_slice(command.as_bytes());
        n.send(App::Usb, &f);
        n.t += 1000;
        n.step();
    }
    n.clear();
    n
}

/// `app` asks for the next message; the answer it got.
fn sync_next(n: &mut Node, app: App) -> Vec<u8> {
    n.clear();
    n.send(app, &[CMD_SYNC_NEXT_MESSAGE]);
    n.got(app)
        .into_iter()
        .find(|f| f[0] < 0x80)
        .expect("an answer")
}

#[test]
fn a_new_tcp_client_gets_the_message_the_old_one_never_confirmed() {
    let mut n = with_message();
    let first = sync_next(&mut n, App::Tcp);
    assert_ne!(first, [RESP_CODE_NO_MORE_MESSAGES]);
    n.tcp.on_disconnect();
    n.t += 20;
    n.step();
    n.tcp.on_connect();
    assert_eq!(sync_next(&mut n, App::Tcp), first, "sent again");
    // The new client's own request confirms it.
    assert_eq!(sync_next(&mut n, App::Tcp), [RESP_CODE_NO_MORE_MESSAGES]);
}

#[test]
fn usb_gets_the_message_a_bluetooth_app_left_with_unconfirmed() {
    let mut n = with_message();
    let first = sync_next(&mut n, App::Ble);
    assert_ne!(first, [RESP_CODE_NO_MORE_MESSAGES]);
    n.link.a.b.up = false;
    n.link.a.b.events.push_back(LinkEvent::Disconnected);
    assert_eq!(sync_next(&mut n, App::Usb), first, "sent again");
    assert_eq!(sync_next(&mut n, App::Usb), [RESP_CODE_NO_MORE_MESSAGES]);
}

/// The stored messages in `frames`.
fn messages(frames: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    frames
        .into_iter()
        .filter(|f| {
            matches!(
                f[0],
                RESP_CODE_CONTACT_MSG_RECV | RESP_CODE_CONTACT_MSG_RECV_V3
            )
        })
        .collect()
}

#[test]
fn a_message_the_full_tcp_queue_cannot_take_is_kept_and_reaches_every_app_once() {
    let mut n = with_message();
    let filler = || Frame::from_slice(&[PUSH_CODE_MSG_WAITING]).expect("fits");
    while n.tcp.tx.try_send(filler()).is_ok() {}
    // The TCP app does not read. It asks twice, as an app does that waited in vain.
    for _ in 0..2 {
        n.send(App::Tcp, &[CMD_SYNC_NEXT_MESSAGE]);
    }
    assert!(messages(n.got(App::Tcp)).is_empty(), "no room for it");
    // It reads again: the message is still there.
    n.send(App::Tcp, &[CMD_SYNC_NEXT_MESSAGE]);
    let tcp = messages(n.got(App::Tcp));
    assert_eq!(tcp.len(), 1, "the message was lost");
    // USB and Bluetooth got their one copy, with that answer.
    assert_eq!(messages(n.got(App::Usb)), tcp);
    assert_eq!(messages(n.got(App::Ble)), tcp);
    for app in [App::Tcp, App::Ble, App::Usb] {
        assert_eq!(sync_next(&mut n, app), [RESP_CODE_NO_MORE_MESSAGES]);
    }
}

/// The socket task: takes the next frame for the TCP app. Asking for one also says that the frame
/// before it is in the socket.
fn socket_takes(n: &Node) -> Option<Vec<u8>> {
    let mut cx = Context::from_waker(Waker::noop());
    match pin!(n.tcp.next_tx()).poll(&mut cx) {
        Poll::Ready(f) => Some(f.to_vec()),
        Poll::Pending => None,
    }
}

/// A TCP app that stopped reading asks again and again, its queue has room, and then the node
/// closes the connection: no message is lost, wherever the unsent answer was.
#[test]
fn repeated_requests_of_a_stalled_tcp_client_lose_no_message() {
    for in_the_tasks_hands in [false, true] {
        let mut n = with_messages(&["get name", "ver"]);
        n.send(App::Tcp, &[CMD_SYNC_NEXT_MESSAGE]);
        if in_the_tasks_hands {
            assert_eq!(messages(socket_takes(&n).into_iter().collect()).len(), 1);
        }
        for _ in 0..3 {
            n.send(App::Tcp, &[CMD_SYNC_NEXT_MESSAGE]);
        }
        // Nothing more went to anyone, and the other apps are answered meanwhile.
        let usb = messages(n.got(App::Usb));
        assert_eq!(usb.len(), 1);
        assert_eq!(messages(n.got(App::Ble)), usb);
        for app in [App::Usb, App::Ble] {
            n.send(app, &[CMD_GET_BATT_AND_STORAGE]);
            assert!(codes(&n.got(app)).contains(&RESP_CODE_BATT_AND_STORAGE));
        }
        n.tcp.on_disconnect();
        n.t += 10_000;
        n.step();
        n.tcp.on_connect();
        assert_eq!(sync_next(&mut n, App::Tcp), usb[0], "the first was lost");
        let second = messages(vec![sync_next(&mut n, App::Tcp)]);
        assert_eq!(second.len(), 1, "the second was lost");
        assert_ne!(second, usb);
        assert_eq!(sync_next(&mut n, App::Tcp), [RESP_CODE_NO_MORE_MESSAGES]);
    }
}

/// A TCP app that reads, but sends its requests without waiting for the answers, gets every answer
/// in order; USB and Bluetooth get one copy of each message.
#[test]
fn quick_requests_over_a_healthy_tcp_link_are_all_answered_in_order() {
    let mut n = with_messages(&["get name", "ver"]);
    for command in [
        CMD_SYNC_NEXT_MESSAGE,
        CMD_SYNC_NEXT_MESSAGE,
        CMD_GET_BATT_AND_STORAGE,
        CMD_SYNC_NEXT_MESSAGE,
    ] {
        let f = Frame::from_slice(&[command]).expect("fits");
        n.tcp.rx.try_send(f).expect("tcp rx room");
    }
    MESH.raise(MeshEvent::LINK_RX);
    let mut tcp = Vec::new();
    // Only this test takes the events: the mesh side runs when it is woken, as on the board.
    while MESH.take().contains(MeshEvent::LINK_RX) {
        n.step();
        tcp.extend(core::iter::from_fn(|| socket_takes(&n)).filter(|f| f[0] < 0x80));
    }
    assert_eq!(
        codes(&tcp),
        [
            RESP_CODE_CONTACT_MSG_RECV,
            RESP_CODE_CONTACT_MSG_RECV,
            RESP_CODE_BATT_AND_STORAGE,
            RESP_CODE_NO_MORE_MESSAGES
        ]
    );
    let sent = messages(tcp);
    assert_ne!(sent[0], sent[1]);
    assert_eq!(messages(n.got(App::Usb)), sent);
    assert_eq!(messages(n.got(App::Ble)), sent);
}

#[test]
fn a_message_for_a_busy_usb_or_bluetooth_app_waits_and_arrives_once() {
    for app in [App::Usb, App::Ble] {
        let mut n = with_message();
        let leaf = |n: &mut Node, room| match app {
            App::Usb => n.link.a.a.room = room,
            _ => n.link.a.b.room = room,
        };
        leaf(&mut n, 0);
        n.send(app, &[CMD_SYNC_NEXT_MESSAGE]);
        assert!(n.got(app).is_empty());
        // The app asks again before the first answer went out.
        n.send(app, &[CMD_SYNC_NEXT_MESSAGE]);
        leaf(&mut n, usize::MAX);
        n.t += 20;
        n.step();
        let got = n.got(app);
        assert_eq!(
            got.last().map(Vec::as_slice),
            Some(&[RESP_CODE_NO_MORE_MESSAGES][..])
        );
        assert_eq!(messages(got).len(), 1);
    }
}

impl Node {
    fn clear_tcp_and_usb(&mut self) {
        self.got(App::Tcp);
        self.got(App::Usb);
    }
}

/// How many frames are the private key.
fn keys(frames: &[Vec<u8>]) -> usize {
    codes(frames)
        .iter()
        .filter(|&&c| c == RESP_CODE_PRIVATE_KEY)
        .count()
}

/// `n` with `wifi.keyexport` set over `app`, everything sent so far read.
fn set_keyexport(n: &mut Node, app: App) {
    n.send(app, b"\x42set wifi.keyexport 1");
    assert_eq!(n.role.prefs().wifi_key_export, 1);
    n.clear();
}

#[test]
fn the_key_tcp_asks_for_reaches_tcp_only_and_only_with_the_setting_on() {
    let mut n = Node::new();
    n.clear();
    // Off (the default): refused, and TCP cannot turn it on.
    n.send(App::Tcp, &[CMD_EXPORT_PRIVATE_KEY]);
    assert_eq!(n.got(App::Tcp), [vec![RESP_CODE_DISABLED]]);
    n.send(App::Tcp, b"\x42set wifi.keyexport 1");
    n.clear();
    n.send(App::Tcp, &[CMD_EXPORT_PRIVATE_KEY]);
    assert_eq!(n.got(App::Tcp), [vec![RESP_CODE_DISABLED]]);
    // On, set over Bluetooth: the whole key, to TCP alone.
    set_keyexport(&mut n, App::Ble);
    n.send(App::Tcp, &[CMD_EXPORT_PRIVATE_KEY]);
    let tcp = n.got(App::Tcp);
    assert_eq!((keys(&tcp), tcp.len(), tcp[0].len()), (1, 1, 65));
    assert!(n.got(App::Usb).is_empty() && n.got(App::Ble).is_empty());
}

#[test]
fn a_key_asked_over_usb_or_bluetooth_never_reaches_tcp() {
    for on in [false, true] {
        let mut n = Node::new();
        if on {
            set_keyexport(&mut n, App::Usb);
        }
        n.clear();
        for asker in [App::Usb, App::Ble] {
            n.send(asker, &[CMD_EXPORT_PRIVATE_KEY]);
            assert_eq!(keys(&n.got(asker)), 1);
            for other in [App::Usb, App::Ble, App::Tcp] {
                assert!(n.got(other).is_empty(), "no copy of the key");
            }
        }
        // Bluetooth asks but is busy, so the key waits; a TCP command meanwhile does not
        // draw it to TCP.
        n.link.a.b.room = 0;
        n.send(App::Ble, &[CMD_EXPORT_PRIVATE_KEY]);
        n.send(App::Tcp, &[CMD_GET_BATT_AND_STORAGE]);
        n.link.a.b.room = usize::MAX;
        n.t += 20;
        n.step();
        assert_eq!(keys(&n.got(App::Ble)), 1);
        assert_eq!(keys(&n.got(App::Tcp)), 0);
        assert_eq!(keys(&n.got(App::Usb)), 0);
        // Bluetooth asks, is busy, and leaves: the key goes to nobody.
        n.link.a.b.room = 0;
        n.send(App::Ble, &[CMD_EXPORT_PRIVATE_KEY]);
        n.link.a.b.up = false;
        n.link.a.b.events.push_back(LinkEvent::Disconnected);
        n.t += 20;
        n.step();
        assert_eq!(keys(&n.got(App::Tcp)) + keys(&n.got(App::Usb)), 0);
    }
}

#[test]
fn a_key_whose_tcp_client_left_reaches_nobody() {
    let ask = || Frame::from_slice(&[CMD_EXPORT_PRIVATE_KEY]).expect("fits");
    let nobody = |n: &mut Node| {
        n.t += 20;
        n.step();
        for app in [App::Usb, App::Ble, App::Tcp] {
            assert_eq!(keys(&n.got(app)), 0);
        }
    };
    let mut n = Node::new();
    set_keyexport(&mut n, App::Usb);
    // It left before the node read the command, with and without a new client.
    n.tcp.rx.try_send(ask()).expect("room");
    n.tcp.on_disconnect();
    nobody(&mut n);
    n.tcp.on_connect();
    n.tcp.rx.try_send(ask()).expect("room");
    n.tcp.on_disconnect();
    n.tcp.on_connect();
    nobody(&mut n);
    // It left with the key still in its queue: the next client does not get it.
    n.send(App::Tcp, &[CMD_EXPORT_PRIVATE_KEY]);
    n.tcp.on_disconnect();
    n.tcp.on_connect();
    nobody(&mut n);
    // The new client is served when it asks itself.
    n.send(App::Tcp, &[CMD_EXPORT_PRIVATE_KEY]);
    assert_eq!(keys(&n.got(App::Tcp)), 1);
    // It leaves between the command and the reply: the link drops the key for everyone.
    n.tcp.rx.try_send(ask()).expect("room");
    assert!(n.link.try_recv().is_some());
    n.tcp.on_disconnect();
    assert!(n.link.try_send_private(&[RESP_CODE_PRIVATE_KEY, 1]).is_ok());
    assert!(n.tcp.tx.is_empty());
    n.tcp.on_connect();
    nobody(&mut n);
}
