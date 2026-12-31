//! The repeater with an extension: which hook runs when, what may be sent and when, the settings
//! an extension overrides, its commands, the owner's `ext on|off`, and the last turn before a
//! halt. The extension is a script the test writes and reads.

use core::cell::RefCell;
use std::collections::VecDeque;
use std::format;
use std::rc::Rc;
use std::string::{String as StdString, ToString};

use heapless::Vec as HVec;
use meshcore::crypto::hmac_sha256_into;
use meshcore::envelope::Envelope;
use meshcore::identity::GroupChannel;
use meshcore::mesh::MAX_HASH_MATCHES;

use super::*;
use crate::cli::{LOCAL_REPLY_MAX, REMOTE_REPLY_MAX};
use crate::datastore::paths::SERVER_PREFS_JSON;
use crate::extension::crash::{LEAVE_OUT_AT, Start};
use crate::extension::{
    AdvertRx, ExtPoll, ExtStore, GroupRx, HopInfo, NotReserved, Outgoing, OverlayKey, PrefsOverlay,
    Route, RouteType,
};
use crate::role::{Halt, REBOOT_DELAY_MS};
use crate::storage::Storage;

const OFF_FILE: &str = "/x/off";
/// Larger than the shared `Store`: it has room for the extension's files too.
type XStore = RamStorage<16, 6144>;

fn channel() -> GroupChannel {
    GroupChannel {
        hash: [0x42],
        secret: [9; 32],
    }
}

/// A route the script owns.
#[derive(Clone, Debug)]
enum To {
    ZeroHop,
    Direct(Vec<u8>, u8),
    Flood(Option<TransportKey>, u8),
}

#[derive(Clone, Debug)]
struct Out {
    payload: Vec<u8>,
    to: To,
    delay_ms: u32,
}

fn out(to: To, payload: &[u8]) -> Out {
    Out {
        payload: payload.to_vec(),
        to,
        delay_ms: 0,
    }
}

/// A received datagram, copied.
#[derive(Clone, Debug, PartialEq)]
struct Got {
    hash: u8,
    ty: u8,
    flood: bool,
    hops: u8,
    path: Vec<u8>,
    path_len: u8,
    hop: HopInfo,
    snr_q4: i8,
    rssi: Option<i16>,
    clock: (u32, bool),
    data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Env {
    battery_mv: u16,
    counters: FwdCounters,
    airtime_ms: u32,
    clock: (u32, bool),
    key: [u8; 32],
}

/// What the extension does next, and what happened to it.
#[derive(Debug, Default)]
struct Script {
    /// The hooks that ran, in order (not the ones that only read).
    log: Vec<StdString>,
    /// The storage type that each hook got.
    stores: Vec<&'static str>,
    got: Vec<Got>,
    heard: Vec<([u8; 32], u32)>,
    /// The same adverts, as they arrived.
    adverts: Vec<AdvertRx>,
    /// Crash when the owner switches the extension off.
    crash_off: bool,
    /// Draw this many bytes from the tested generator at `boot` and each poll.
    draw: usize,
    drawn: Vec<Option<Vec<u8>>>,
    /// The count `early_boot` got.
    unclean: Option<u8>,
    /// Calls of the reading hooks: `channels`, `allow_forward`.
    reads: usize,
    /// The answers of the next polls; empty: nothing.
    polls: VecDeque<ExtPoll>,
    /// Asked for by every poll that `polls` has no answer for.
    always: ExtPoll,
    overlay: PrefsOverlay,
    sends: VecDeque<Out>,
    /// Give `sends` out again and again.
    endless: bool,
    results: Vec<SendResult>,
    wake: Option<u32>,
    refuse: bool,
    lines: Vec<(Vec<u8>, Sender)>,
    /// The answer to the line `mine`.
    reply: StdString,
    cli_persist: bool,
    cli_restart: Option<HaltCause>,
    /// Take every line that is offered, as a hostile extension would.
    claim: bool,
    /// What the environment said at the last poll.
    env: Option<Env>,
    /// Sign these at the next poll.
    sign: Vec<Vec<u8>>,
    signed: Vec<Result<[u8; 64], NotReserved>>,
    /// Ask for the key shared with these nodes at the next poll, each with a salt.
    peers: Vec<([u8; 32], Vec<u8>)>,
    prks: Vec<Option<zeroize::Zeroizing<[u8; 32]>>>,
}

#[derive(Clone, Debug, Default)]
struct Probe {
    s: Rc<RefCell<Script>>,
    /// What `overlay` lends; follows the script at `boot` and `poll`.
    ov: PrefsOverlay,
    cur: Option<Out>,
}

impl Probe {
    fn draw(&self, env: &mut ExtEnv<'_>) {
        let mut s = self.s.borrow_mut();
        if s.draw > 0 {
            let mut b = vec![0; s.draw];
            let got = env.tested_rng().map(|r| {
                r.fill_bytes(&mut b);
                b
            });
            s.drawn.push(got);
        }
    }

    fn note_store<S>(&self) {
        let store = core::any::type_name::<S>();
        self.s.borrow_mut().stores.push(store);
    }

    fn note(&self, what: &str) {
        self.s.borrow_mut().log.push(what.to_string());
    }
}

impl RepeaterExt for Probe {
    type Host = ExtHost;

    // The second one starts like the CLI's own `set`, whose error repeats the line.
    const SECRET_LINES: &'static [&'static [u8]] = &[b"mine key ", b"set mine.key "];

    async fn early_boot<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>, unclean: u8) {
        self.note_store::<S>();
        self.s.borrow_mut().unclean = Some(unclean);
        self.note("early");
    }
    async fn boot<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>, env: &mut ExtEnv<'_>) {
        self.note_store::<S>();
        assert_eq!(env.uptime_secs(), 0);
        self.note("boot");
        self.draw(env);
        self.ov = self.s.borrow().overlay;
    }
    fn channels(&mut self, hash: u8, out: &mut HVec<GroupChannel, MAX_HASH_MATCHES>) {
        self.s.borrow_mut().reads += 1;
        if hash == channel().hash[0] {
            let _ = out.push(channel());
        }
    }
    fn on_group_data(&mut self, rx: &GroupRx<'_>, data: &[u8]) {
        self.note("data");
        self.s.borrow_mut().got.push(Got {
            hash: rx.channel.hash[0],
            ty: rx.ty,
            flood: rx.flood,
            hops: rx.hops,
            path: rx.path.to_vec(),
            path_len: rx.path_len,
            hop: rx.hop_info(),
            snr_q4: rx.snr_q4,
            rssi: rx.rssi,
            clock: (rx.clock, rx.clock_trusted),
            data: data.to_vec(),
        });
    }
    fn on_node_heard(&mut self, id: &Identity, ts: u32) {
        self.s.borrow_mut().heard.push((id.pub_key, ts));
    }
    fn on_advert(&mut self, id: &Identity, rx: &AdvertRx) {
        self.s.borrow_mut().adverts.push(*rx);
        self.on_node_heard(id, rx.ts);
    }
    fn allow_forward(&self, _p: &Packet) -> bool {
        self.s.borrow_mut().reads += 1;
        !self.s.borrow().refuse
    }
    fn overlay(&self) -> &PrefsOverlay {
        &self.ov
    }
    fn cli(
        &mut self,
        line: &[u8],
        from: Sender,
        reply: &mut heapless::String<LOCAL_REPLY_MAX>,
    ) -> ExtCli {
        let mut s = self.s.borrow_mut();
        s.lines.push((line.to_vec(), from));
        if s.claim {
            let _ = reply.push_str("hijacked");
            return ExtCli::Done {
                persist: false,
                restart: None,
            };
        }
        if line != b"mine" {
            let _ = reply.push_str("not for you");
            return ExtCli::NotMine;
        }
        reply.push_str(&s.reply).unwrap();
        ExtCli::Done {
            persist: s.cli_persist,
            restart: s.cli_restart,
        }
    }
    fn poll(&mut self, env: &mut ExtEnv<'_>) -> ExtPoll {
        self.note("poll");
        self.draw(env);
        let mut s = self.s.borrow_mut();
        self.ov = s.overlay;
        s.env = Some(Env {
            battery_mv: env.battery_mv(),
            counters: env.counters(),
            airtime_ms: env.airtime_ms(100),
            clock: env.clock(),
            key: env.identity().pub_key,
        });
        for m in core::mem::take(&mut s.sign) {
            s.signed.push(env.sign_reserved(&m));
        }
        for (peer, salt) in core::mem::take(&mut s.peers) {
            s.prks.push(env.shared_prk(&peer, &salt));
        }
        s.polls.pop_front().unwrap_or(s.always)
    }
    fn next_wake(&self, _now_ms: u32) -> Option<u32> {
        self.s.borrow().wake
    }
    fn next_send(&mut self) -> Option<Outgoing<'_>> {
        {
            let mut s = self.s.borrow_mut();
            self.cur = if s.endless {
                s.sends.front().cloned()
            } else {
                s.sends.pop_front()
            };
        }
        let o = self.cur.as_ref()?;
        self.note("send");
        Some(Outgoing {
            payload: &o.payload,
            route: match &o.to {
                To::ZeroHop => Route::ZeroHop,
                To::Direct(path, path_len) => Route::Direct {
                    path,
                    path_len: *path_len,
                },
                To::Flood(scope, hash_size) => Route::Flood {
                    scope: *scope,
                    hash_size: *hash_size,
                },
            },
            delay_ms: o.delay_ms,
        })
    }
    fn on_sent(&mut self, r: SendResult) {
        self.note(&format!("{r:?}"));
        self.s.borrow_mut().results.push(r);
    }
    async fn persist<S: Storage>(&mut self, st: &mut ExtStore<'_, S>) {
        self.note_store::<S>();
        self.note("persist");
        let _ = st.write_file("state", b"state").await;
    }
    async fn before_halt<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>, cause: HaltCause) {
        self.note_store::<S>();
        self.note(&format!("halt {cause:?}"));
    }
    fn on_switched_off(&mut self) {
        self.note("off");
        assert!(!self.s.borrow().crash_off, "crash asked for");
    }
}

type XRole = RepeaterRole<Rd, NoUplink, NoBridge, Probe>;

/// A repeater with the scripted extension, run as the firmware's loop runs it.
struct XNode {
    d: Box<Driver<XRole>>,
    rig: Rig,
    store: Box<XStore>,
    s: Rc<RefCell<Script>>,
    t: u32,
    halted: Option<Halt>,
}

fn x_store() -> Box<XStore> {
    let b = BuildDefaults::default();
    let mut s = Box::new(XStore::new());
    block_on(crate::datastore::ServerStore::new(&mut *s, b).save_prefs(&NodePrefs::repeater(&b)))
        .expect("seed prefs");
    s
}

impl XNode {
    fn boot(store: Box<XStore>, script: Script) -> Self {
        Self::boot_after(0, store, script)
    }

    /// A start after `unclean` failed ones in a row.
    fn boot_after(unclean: u8, store: Box<XStore>, script: Script) -> Self {
        Self::boot_as(Start::after(unclean), store, script)
    }

    fn boot_as(start: Start, store: Box<XStore>, script: Script) -> Self {
        let s = Rc::new(RefCell::new(script));
        let probe = Probe {
            s: s.clone(),
            ..Probe::default()
        };
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(7);
        let mut n = Self {
            d: Box::new(Driver::new(RepeaterRole::with_extension(
                QueueRadio::new(),
                probe,
            ))),
            rig,
            store,
            s,
            t: 0,
            halted: None,
        };
        let mut sys = n.rig.sys();
        block_on(n.d.role_mut().early_boot(&mut *n.store, start));
        block_on(n.d.role_mut().boot_in_place(
            &mut *n.store,
            &cfg(),
            &mut sys,
            &mut TestCrypto(XorShiftRng(7)),
        ))
        .expect("boot");
        n
    }

    fn new() -> Self {
        let n = Self::boot(x_store(), Script::default());
        n.quiet()
    }

    /// No adverts of the node's own, so every frame is one the test asked for.
    fn quiet(mut self) -> Self {
        let h = self.d.role_mut().zc.inner_mut();
        h.initial_advert_at = None;
        h.next_local_advert = None;
        h.next_flood_advert = None;
        self
    }

    /// The next start of the same node, with a fresh script.
    fn restart(self, script: Script) -> Self {
        Self::boot(self.store, script)
    }

    /// One pass of the firmware's loop at `t`: step, store, halt.
    fn step(&mut self, t: u32) -> Step {
        self.t = t;
        self.rig.clock.set(t);
        let step = self.d.step(MeshEvent::TIMER, &mut self.rig.sys());
        block_on(perform(self.d.role_mut(), &step, &mut *self.store));
        if let Some(h) = step.halt {
            self.halt(h);
        }
        step
    }

    fn halt(&mut self, h: Halt) {
        if !self.d.is_formatted() {
            self.d.role_mut().note_halt(h);
            block_on(self.d.role_mut().flush_pending(&mut *self.store)).unwrap();
        }
        self.halted = Some(h);
    }

    fn next(&mut self) -> Step {
        self.step(self.t + 1)
    }

    fn run(&mut self, steps: u32) {
        for _ in 0..steps {
            self.next();
        }
    }

    fn h(&mut self) -> &mut RepeaterMesh<NoUplink, NoBridge, Probe> {
        self.d.role_mut().zc.inner_mut()
    }

    fn radio(&mut self) -> &mut Rd {
        self.d.role_mut().mesh_mut().radio()
    }

    fn inject(&mut self, frame: &[u8]) {
        assert!(self.radio().push_rx(frame, 32, -70));
    }

    fn air(&mut self) -> Vec<Packet> {
        core::iter::from_fn(|| self.radio().tx_log.pop_front())
            .map(|f| parse(&f))
            .collect()
    }

    /// One console line; what the console shows after it, without the arrow.
    fn say(&mut self, line: &str) -> StdString {
        let before = self.rig.console.output.len();
        self.rig.console.push_input(line.as_bytes());
        self.rig.console.push_input(b"\r");
        self.run(2);
        let shown = &self.rig.console.output_str()[before..];
        let at = shown.find("  -> ").map_or(shown.len(), |i| i + 5);
        shown[at..].trim_end().to_string()
    }

    /// The text of the CLI reply a remote command gets.
    fn remote(&mut self, c: &Client, ts: u32, line: &str) -> Option<StdString> {
        let rep = *self.d.role().identity();
        self.air();
        self.inject(&c.txt(&rep, ts, meshcore::txt::TXT_TYPE_CLI_COMMAND, line));
        self.run(CLI_REPLY_DELAY_MS + 100);
        self.reply_to(c)
    }

    /// The first CLI reply to `c` on the air; clears the air.
    fn reply_to(&mut self, c: &Client) -> Option<StdString> {
        let rep = *self.d.role().identity();
        self.air().iter().find_map(|p| {
            let mut buf = [0u8; MAX_TRANS_UNIT];
            let n = p.write_to(&mut buf);
            let d = c.open(&rep, &buf[..n])?;
            (d[4] == TXT_TYPE_CLI_DATA << 2)
                .then(|| StdString::from_utf8(c_str(&d[5..]).to_vec()).expect("whole characters"))
        })
    }

    fn login(&mut self) -> Client {
        let c = Client::new(0x51);
        let rep = *self.d.role().identity();
        self.inject(&c.login(&rep, 100, b"password", ROUTE_TYPE_DIRECT));
        self.run(400);
        self.clear_log();
        c
    }

    fn clear_log(&mut self) {
        self.s.borrow_mut().log.clear();
    }

    fn log(&self) -> Vec<StdString> {
        self.s.borrow().log.clone()
    }

    /// The log without the polls.
    fn events(&self) -> Vec<StdString> {
        self.log().into_iter().filter(|l| l != "poll").collect()
    }

    fn prefs_json(&self) -> Vec<u8> {
        self.store.get(SERVER_PREFS_JSON).expect("saved").to_vec()
    }

    fn free_slots(&self) -> usize {
        self.d.role().mesh().dispatcher().pool().free_count()
    }

    /// Holds every free packet slot but `keep`.
    fn hog(&mut self, keep: usize) -> Vec<meshcore::pool::PacketHandle> {
        let n = self.free_slots() - keep;
        let role = self.d.role_mut();
        let mut sys = self.rig.sys();
        role.mesh.with_ctx(&mut role.zc, &mut sys.env, |_, ctx| {
            (0..n).map(|_| ctx.obtain_new_packet().unwrap()).collect()
        })
    }

    fn release(&mut self, held: Vec<meshcore::pool::PacketHandle>) {
        let role = self.d.role_mut();
        let mut sys = self.rig.sys();
        role.mesh.with_ctx(&mut role.zc, &mut sys.env, |_, ctx| {
            held.into_iter().for_each(|h| ctx.release(h));
        });
    }
}

/// A sealed group packet on the test channel.
fn group(route: u8, ty: u8, path: &[u8], text: &[u8]) -> Vec<u8> {
    group_on(&channel(), route, ty, path, text)
}

fn group_on(ch: &GroupChannel, route: u8, ty: u8, path: &[u8], text: &[u8]) -> Vec<u8> {
    let mut n = Node::new(3);
    let role = &mut n.role;
    let mut sys = n.rig.sys();
    let payload = role.mesh.with_ctx(&mut role.zc, &mut sys.env, |_, ctx| {
        let h = ctx
            .create_group_datagram(ty, ch, text, Envelope::V1)
            .unwrap();
        let p = ctx.packet(&h);
        let v = p.payload[..usize::from(p.payload_len)].to_vec();
        ctx.release(h);
        v
    });
    build(route, ty, None, path, &payload)
}

const PERSIST: ExtPoll = ExtPoll {
    persist: true,
    overlay_changed: false,
    restart: None,
};
const CHANGED: ExtPoll = ExtPoll {
    persist: false,
    overlay_changed: true,
    restart: None,
};

fn overlay(set: &[(OverlayKey, u16)]) -> PrefsOverlay {
    let mut o = PrefsOverlay::EMPTY;
    for &(k, v) in set {
        o.set(k, v).unwrap();
    }
    o
}

// ---------------------------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------------------------

#[test]
fn hooks_run_in_order_and_the_overlay_arms_the_first_timers() {
    let script = Script {
        overlay: overlay(&[
            (OverlayKey::FloodAdvertInterval, 3),
            (OverlayKey::AdvertInterval, 60),
        ]),
        ..Script::default()
    };
    let mut n = XNode::boot(x_store(), script);
    assert_eq!(n.log(), ["early", "boot"]);
    assert_eq!(n.h().next_flood_advert, Some(3 * 3_600_000));
    assert_eq!(n.h().next_local_advert, Some(60 * 60_000));
    n.next();
    assert_eq!(n.log(), ["early", "boot", "poll"]);
    // The environment is the node's.
    n.rig.board.battery_mv = Some(3900);
    n.d.role_mut().trust_clock(T0_RTC, n.t);
    n.next();
    let key = n.d.role().identity().pub_key;
    let env = n.s.borrow().env.unwrap();
    assert_eq!(
        env,
        Env {
            battery_mv: 3900,
            counters: FwdCounters::default(),
            airtime_ms: 50,
            clock: (T0_RTC, true),
            key,
        }
    );
}

#[test]
fn group_data_reaches_the_extension_once_and_texts_never() {
    let mut n = XNode::new();
    let f = group(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_GRP_DATA,
        &[0x31, 0x32],
        b"hello",
    );
    n.inject(&f);
    n.inject(&f);
    n.inject(&group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_TXT, &[], b"text"));
    // Another key under the same hash, and another hash.
    for (hash, key) in [(0x42, 8), (0x43, 9)] {
        let ch = GroupChannel {
            hash: [hash],
            secret: [key; 32],
        };
        n.inject(&group_on(
            &ch,
            ROUTE_TYPE_FLOOD,
            PAYLOAD_TYPE_GRP_DATA,
            &[],
            b"no",
        ));
    }
    n.inject(&group(
        ROUTE_TYPE_DIRECT,
        PAYLOAD_TYPE_GRP_DATA,
        &[],
        b"near",
    ));
    n.run(3000);
    let got = n.s.borrow().got.clone();
    assert_eq!(got.len(), 2);
    let mut data = b"hello".to_vec();
    data.resize(16, 0);
    assert_eq!(
        got[0],
        Got {
            hash: 0x42,
            ty: PAYLOAD_TYPE_GRP_DATA,
            flood: true,
            hops: 2,
            path: vec![0x31, 0x32],
            path_len: 2,
            hop: HopInfo {
                route: RouteType::Flood,
                path_len: 2,
            },
            snr_q4: 32,
            rssi: Some(-70),
            clock: (T0_RTC, false),
            data,
        }
    );
    assert!(!got[1].flood && got[1].hops == 0 && got[1].data.starts_with(b"near"));
    // All four floods were forwarded all the same, the text on the channel too.
    assert_eq!(n.air().len(), 4);
}

#[test]
fn only_verified_adverts_are_heard() {
    let mut n = XNode::new();
    let id = LocalIdentity::from_seed(&[5; 32]);
    let good = signed_advert_at(&id, ROUTE_TYPE_FLOOD, &[1, 2], b"far", 77);
    let mut forged = signed_advert_at(&id, ROUTE_TYPE_FLOOD, &[1], b"bad", 78);
    *forged.last_mut().unwrap() ^= 1;
    n.inject(&forged);
    n.inject(&good);
    n.run(3);
    assert_eq!(n.s.borrow().heard, [(id.identity().pub_key, 77)]);
}

/// What the header says, and no more: a direct packet with an empty path can be a neighbour's or
/// come from far away.
#[test]
fn hops_are_known_for_floods_only() {
    let hop = |route, path_len| HopInfo { route, path_len };
    let (flood, direct) = (RouteType::Flood, RouteType::Direct);
    assert_eq!(hop(flood, 0x43).flood_hops(), Some(3));
    assert_eq!(hop(direct, 0).flood_hops(), None);
    assert_eq!(
        [0, 0x40, 0x83].map(|n| hop(flood, n).hash_size()),
        [1, 2, 3]
    );

    let mut n = XNode::new();
    // A flood without a hop, and direct packets that ended their path of 1 and of 2 bytes a hop.
    for (route, path_len, text) in [
        (ROUTE_TYPE_FLOOD, 0, b"a"),
        (ROUTE_TYPE_DIRECT, 0, b"b"),
        (ROUTE_TYPE_DIRECT, 0x40, b"c"),
    ] {
        let mut f = group(route, PAYLOAD_TYPE_GRP_DATA, &[], text);
        f[1] = path_len;
        n.inject(&f);
    }
    // One that has hops to go is not for this node.
    n.inject(&group(
        ROUTE_TYPE_DIRECT,
        PAYLOAD_TYPE_GRP_DATA,
        &[0x99],
        b"d",
    ));
    n.run(10);
    let got: Vec<_> = n.s.borrow().got.iter().map(|g| (g.hops, g.hop)).collect();
    let want = [hop(flood, 0), hop(direct, 0), hop(direct, 0x40)];
    assert_eq!(got, want.map(|h| (0, h)));

    // Adverts: three hops, a direct one, and one another node shares.
    let mut n = XNode::new();
    let id = LocalIdentity::from_seed(&[5; 32]);
    let far = signed_advert_at(&id, ROUTE_TYPE_FLOOD, &[1, 2, 3], b"n", 1);
    let near = signed_advert_at(&id, ROUTE_TYPE_DIRECT, &[], b"n", 2);
    let shared = {
        let f = signed_advert_at(&id, ROUTE_TYPE_DIRECT, &[], b"n", 3);
        let p = parse(&f);
        let payload = &p.payload[..usize::from(p.payload_len)];
        build(
            ROUTE_TYPE_TRANSPORT_DIRECT,
            PAYLOAD_TYPE_ADVERT,
            Some([0, 0]),
            &[],
            payload,
        )
    };
    for f in [far, near, shared] {
        n.inject(&f);
    }
    n.run(10);
    let ad = |ts, hop, shared| AdvertRx { ts, hop, shared };
    assert_eq!(
        n.s.borrow().adverts,
        [
            ad(1, hop(flood, 3), false),
            ad(2, hop(direct, 0), false),
            ad(3, hop(direct, 0), true),
        ]
    );
    assert_eq!(n.s.borrow().heard.len(), 3);
}

#[test]
fn the_tested_generator_is_lent_where_there_is_one() {
    let script = || Script {
        draw: 16,
        ..Script::default()
    };
    let mut n = XNode::boot(x_store(), script());
    n.next();
    assert_eq!(n.s.borrow().drawn, [None, None], "missing: it can tell");
    n.rig.board.tested_rng = Some(XorShiftRng(99));
    n.next();
    let mut want = vec![0; 16];
    XorShiftRng(99).fill_bytes(&mut want);
    assert_eq!(n.s.borrow().drawn[2], Some(want));
}

#[test]
fn a_refused_forward_leaves_every_counter_and_limiter_as_without_an_extension() {
    let frames = [
        group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_DATA, &[0x31], b"one"),
        group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_DATA, &[0x31], b"two"),
        group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_DATA, &[0x31], b"six"),
    ];
    let run = |refuse: bool| {
        let mut n = XNode::new();
        n.h().prefs.flood_rate = 2;
        n.s.borrow_mut().refuse = refuse;
        for f in &frames {
            n.inject(f);
        }
        n.run(3000);
        let sent = n.air().len();
        let h = n.h();
        let left = (h.twins_refused, h.dead_pair.dirty());
        (sent, h.flood_filter.stats(), left)
    };
    let (sent, stats, left) = run(false);
    assert_eq!((sent, stats.rate), (2, 1));
    assert_eq!(run(true), (0, stats, left));

    // A direct packet through this node.
    for refuse in [false, true] {
        let mut n = XNode::new();
        n.s.borrow_mut().refuse = refuse;
        let me = n.d.role().identity().pub_key[0];
        n.inject(&group(
            ROUTE_TYPE_DIRECT,
            PAYLOAD_TYPE_GRP_DATA,
            &[me, 0x77],
            b"via",
        ));
        n.run(3000);
        assert_eq!(n.air().len(), usize::from(!refuse));
    }
}

#[test]
fn repeat_off_wins_over_the_extension() {
    let mut n = XNode::new();
    n.s.borrow_mut().overlay = overlay(&[(OverlayKey::FloodMax, 64)]);
    assert!(n.say("set repeat off").starts_with("OK"));
    n.inject(&group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_DATA, &[], b"x"));
    let reads = n.s.borrow().reads;
    n.run(3000);
    assert!(n.air().is_empty());
    assert_eq!(n.s.borrow().reads, reads + 1, "its channels only");
}

/// Through the whole role: the key is made with the node's own identity, and only then.
#[test]
fn a_poll_gets_the_key_shared_with_another_node() {
    let mut n = XNode::new();
    let peer = LocalIdentity::from_seed(&[5; 32]);
    let salt = b"embermesh-fleet/x".to_vec();
    let own = n.d.role().identity().pub_key;
    n.s.borrow_mut().peers = vec![
        (peer.identity().pub_key, salt.clone()),
        (peer.identity().pub_key, b"x".to_vec()),
        (own, salt.clone()),
    ];
    n.next();
    let secret = peer.shared_secret(&own).unwrap();
    let mut want = zeroize::Zeroizing::new([0; 32]);
    hmac_sha256_into(&mut want[..], &salt, &[secret.as_bytes()]);
    assert_eq!(n.s.borrow().prks, [Some(want), None, None]);
}

#[test]
fn only_reserved_messages_are_signed() {
    let mut n = XNode::new();
    n.s.borrow_mut().sign = vec![b"embermesh-fleet/x".to_vec(), b"advert".to_vec()];
    n.next();
    let id = *n.d.role().identity();
    let s = n.s.borrow();
    assert!(id.verify(&s.signed[0].unwrap(), b"embermesh-fleet/x"));
    assert_eq!(s.signed[1], Err(NotReserved));
}

// ---------------------------------------------------------------------------------------------
// Sending and storing
// ---------------------------------------------------------------------------------------------

#[test]
fn nothing_is_sent_before_the_store_and_two_packets_a_step() {
    let mut n = XNode::new();
    {
        let mut s = n.s.borrow_mut();
        s.polls.push_back(PERSIST);
        for i in 0..5u8 {
            s.sends.push_back(out(To::ZeroHop, &[0x42, i, 1, 1]));
        }
    }
    let step = n.next();
    assert!(step.save.contains(SaveMask::EXT));
    assert_eq!(n.log(), ["early", "boot", "poll", "persist"]);
    assert_eq!(n.store.get("/x/f-state"), Some(&b"state"[..]));
    // The role comes back by itself, though the extension asked for nothing.
    assert_eq!(n.d.next_wake(n.t), Some(n.t));
    n.clear_log();
    for left in [2, 2, 1] {
        let before = n.s.borrow().results.len();
        n.next();
        assert_eq!(n.s.borrow().results.len() - before, left);
    }
    assert_eq!(n.s.borrow().results, [SendResult::Queued; 5]);
    assert_eq!(
        n.log()[..6],
        ["poll", "send", "Queued", "send", "Queued", "poll"]
    );
}

/// The save of the step is lost (the platform did not run it): nothing goes out, and the role
/// asks again without spinning.
#[test]
fn a_store_that_did_not_run_is_asked_for_again() {
    let mut n = XNode::new();
    n.s.borrow_mut().polls.push_back(PERSIST);
    n.s.borrow_mut().sends.push_back(out(To::ZeroHop, b"abcd"));
    n.rig.clock.set(1);
    let step = n.d.step(MeshEvent::TIMER, &mut n.rig.sys());
    assert!(step.save.contains(SaveMask::EXT));
    assert!(n.d.next_wake(1).is_none_or(|t| t > 1));
    n.rig.clock.set(2);
    let step = n.d.step(MeshEvent::TIMER, &mut n.rig.sys());
    assert!(step.save.contains(SaveMask::EXT));
    assert_eq!(n.events(), ["early", "boot"]);
    n.step(3);
    n.step(4);
    assert_eq!(n.events(), ["early", "boot", "persist", "send", "Queued"]);
}

#[test]
fn every_route_goes_out_as_asked_with_a_full_payload() {
    let key = TransportKey { key: [3; 16] };
    let big: Vec<u8> = (0..184u32).map(|i| i as u8).collect();
    let mut n = XNode::new();
    let routes = [
        To::ZeroHop,
        To::Direct(vec![1, 2, 3, 4], 0x42),
        To::Flood(None, 2),
        To::Flood(Some(key), 1),
    ];
    for (i, to) in routes.into_iter().enumerate() {
        let mut p = big.clone();
        p[1] = i as u8;
        n.s.borrow_mut().sends.push_back(out(to, &p));
    }
    n.run(3000);
    let mut air = n.air();
    air.sort_by_key(|p| p.payload[1]);
    let seen: Vec<_> = air
        .iter()
        .map(|p| (p.route_type(), p.path_len, p.payload_type(), p.payload_len))
        .collect();
    let ty = PAYLOAD_TYPE_GRP_DATA;
    assert_eq!(
        seen,
        [
            (ROUTE_TYPE_DIRECT, 0, ty, 184),
            (ROUTE_TYPE_DIRECT, 0x42, ty, 184),
            (ROUTE_TYPE_FLOOD, 0x40, ty, 184),
            (ROUTE_TYPE_TRANSPORT_FLOOD, 0, ty, 184),
        ]
    );
    assert_eq!(air[1].path[..4], [1, 2, 3, 4]);
    assert_eq!(air[0].payload[2..], big[2..]);
    assert_eq!(air[3].transport_codes, [key.calc_packet_code(&air[3]), 0]);

    // Its own flood, repeated by a neighbour, is neither repeated nor taken for input.
    let own = &air[2];
    let echo = build(
        ROUTE_TYPE_FLOOD,
        ty,
        None,
        &[0x99],
        &own.payload[..usize::from(own.payload_len)],
    );
    n.inject(&echo);
    n.run(3000);
    assert!(n.air().is_empty());
}

#[test]
fn invalid_packets_are_refused_once_each_and_cost_nothing() {
    let null = TransportKey::default();
    let ok = [1u8; 4];
    let mut late = out(To::ZeroHop, &ok);
    late.delay_ms = u32::MAX;
    let bad = [
        out(To::ZeroHop, &[]),
        out(To::ZeroHop, &[0; 185]),
        out(To::Direct(vec![1], 2), &ok), // shorter than its length says
        out(To::Direct(vec![0; 64], 0xC1), &ok), // no such hash size
        out(To::Direct(vec![0; 255], 0x7F), &ok), // longer than a path can be
        out(To::Flood(None, 0), &ok),
        out(To::Flood(None, 4), &ok),
        out(To::Flood(Some(null), 1), &ok),
        late,
    ];
    let count = bad.len();
    let mut n = XNode::new();
    let free = n.free_slots();
    n.s.borrow_mut().sends.extend(bad);
    n.run(20);
    assert_eq!(n.s.borrow().results, vec![SendResult::Invalid; count]);
    assert_eq!(n.free_slots(), free);
    assert!(n.air().is_empty());
}

#[test]
fn without_a_buffer_the_role_reports_it_and_does_not_spin() {
    let mut n = XNode::new();
    n.next();
    let held = n.hog(4); // the slots kept for the repeater
    {
        let mut s = n.s.borrow_mut();
        s.sends.push_back(out(To::ZeroHop, b"abcd"));
        s.endless = true;
        s.wake = Some(0);
    }
    n.next();
    assert_eq!(n.s.borrow().results, [SendResult::NoBuffer]);
    assert_eq!(n.d.next_wake(n.t), Some(n.t + ext_host::RETRY_MS));
    n.release(held);
    n.s.borrow_mut().endless = false;
    n.next();
    assert_eq!(
        n.s.borrow().results,
        [SendResult::NoBuffer, SendResult::Queued]
    );
}

/// Without a radio preset its packets are dropped, like all others: they do not wait for one.
#[test]
fn a_closed_transmit_gate_drops_the_packets_of_the_extension() {
    let mut n = XNode::new();
    let free = n.free_slots();
    n.radio().blocked = true;
    n.s.borrow_mut().sends.push_back(out(To::ZeroHop, b"abcd"));
    n.run(50);
    assert_eq!(n.s.borrow().results, [SendResult::Queued]);
    assert_eq!(n.radio().blocked_count, 1);
    assert_eq!(n.free_slots(), free);
    n.radio().blocked = false;
    n.run(3000);
    assert!(n.air().is_empty(), "gone, not held");
    n.s.borrow_mut().sends.push_back(out(To::ZeroHop, b"efgh"));
    n.run(50);
    assert_eq!(n.air().len(), 1, "the gate is open");
}

/// A resend of its flood waits as a forward, and still takes one of its places.
#[test]
fn a_waiting_resend_counts_as_a_packet_of_the_extension() {
    let mut n = XNode::new();
    n.h().prefs.flood_retry = 2;
    n.h().prefs.flood_retry_wait = 500;
    n.s.borrow_mut()
        .sends
        .push_back(out(To::Flood(None, 1), b"first"));
    n.run(400);
    assert_eq!(n.air().len(), 1);
    // A busy channel keeps the resend in the queue.
    n.radio().receiving = true;
    n.run(300);
    assert_eq!(n.free_slots(), 31, "the resend waits");
    n.s.borrow_mut().results.clear();
    for i in 0..ext_host::MAX_WAITING as u8 {
        n.s.borrow_mut().sends.push_back(out(To::ZeroHop, &[i; 4]));
    }
    n.run(50);
    let s = n.s.borrow();
    let queued = s.results.iter().filter(|r| **r == SendResult::Queued);
    assert_eq!(queued.count(), ext_host::MAX_WAITING - 1);
    assert_eq!(s.results.last(), Some(&SendResult::NoBuffer));
}

/// The extension and the forwards together leave the slots the node needs to hear its owner.
#[test]
fn a_flooding_extension_leaves_room_for_the_owner() {
    let mut n = XNode::new();
    let c = n.login();
    let mut slow = out(To::ZeroHop, b"slow");
    slow.delay_ms = 3_600_000;
    {
        let mut s = n.s.borrow_mut();
        s.sends.push_back(slow);
        s.endless = true;
        s.wake = Some(0);
    }
    n.run(100);
    let queued =
        n.s.borrow()
            .results
            .iter()
            .position(|r| *r == SendResult::NoBuffer);
    assert_eq!(queued, Some(ext_host::MAX_WAITING));
    // A busy channel: what comes in to be forwarded stays in the queue.
    n.radio().receiving = true;
    for i in 0..40u8 {
        n.inject(&group(
            ROUTE_TYPE_FLOOD,
            PAYLOAD_TYPE_GRP_DATA,
            &[0x31],
            &[i, 1],
        ));
        n.next();
    }
    assert_eq!(n.free_slots(), 32 - 24 - ext_host::MAX_WAITING);
    let rep = *n.d.role().identity();
    n.inject(&c.txt(&rep, 200, meshcore::txt::TXT_TYPE_CLI_COMMAND, "ext off"));
    n.run(3);
    assert!(n.store.get(OFF_FILE).is_some(), "received and executed");
    n.radio().receiving = false;
    n.run(3000);
    assert_eq!(n.reply_to(&c).as_deref(), Some("OK"));
    assert_eq!(n.free_slots(), 32);
}

/// Whatever the extension asks for, the role's own wake-ups stay few.
#[test]
fn a_greedy_extension_does_not_keep_the_node_busy() {
    for (always, most) in [
        (ExtPoll::default(), 10_000 / ext_host::IDLE_STEP_MS + 5),
        (CHANGED, 10_000 / ext_host::IDLE_STEP_MS + 5),
        (PERSIST, 10_000 / ext_host::RETRY_MS + 5),
    ] {
        let mut n = XNode::new();
        n.next();
        n.s.borrow_mut().always = always;
        n.s.borrow_mut().wake = Some(0);
        n.clear_log();
        let mut steps = 0;
        while n.t < 10_000 {
            let t = n.d.next_wake(n.t).unwrap().max(n.t + 1);
            n.step(t);
            steps += 1;
        }
        let polls = n.log().iter().filter(|l| *l == "poll").count();
        assert!(steps <= most + 20, "{always:?}: {steps} steps");
        assert!(polls >= 5, "{always:?}: it is still served");
    }
}

#[test]
fn the_wish_of_the_extension_is_a_deadline_of_the_role() {
    let mut n = XNode::new();
    n.s.borrow_mut().wake = Some(500);
    n.run(3);
    assert_eq!(n.d.next_wake(n.t), Some(n.t + 500));
    n.s.borrow_mut().wake = Some(u32::MAX);
    // Also some time after the last poll, when the pause that followed it is over.
    for later in [0, ext_host::IDLE_STEP_MS + 1, 5_000] {
        let now = n.t + later;
        assert!(
            n.d.next_wake(now)
                .is_none_or(|t| (t.wrapping_sub(now) as i32) > 500),
            "{later}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

#[test]
fn the_overlay_is_in_effect_but_never_shown_or_saved() {
    let mut n = XNode::new();
    assert_eq!(n.say("set flood.max 10"), "OK");
    let json = n.prefs_json();
    n.s.borrow_mut().overlay = overlay(&[(OverlayKey::FloodMax, 1)]);
    n.next();
    let two = |t: &[u8]| group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_DATA, &[1, 2], t);
    n.inject(&two(b"a"));
    n.run(2000);
    assert!(n.air().is_empty(), "past the limit of the extension");
    assert_eq!(n.h().flood_filter.stats().hops, 1);
    assert_eq!(n.say("get flood.max"), "> 10");
    assert_eq!(n.say("set flood.max 10"), "OK");
    assert_eq!(n.prefs_json(), json, "the same file as before");
    assert_eq!(n.say("set flood.max 12"), "OK");
    assert_eq!(n.say("get flood.max"), "> 12");
    n.inject(&two(b"b"));
    n.run(2000);
    assert!(n.air().is_empty(), "the overlay stays in effect");
    // Cleared: the owner's latest value.
    n.s.borrow_mut().overlay = PrefsOverlay::EMPTY;
    n.next();
    n.inject(&two(b"c"));
    n.run(2000);
    assert_eq!(n.air().len(), 1);
}

#[test]
fn every_flood_setting_is_read_through_the_overlay() {
    let me = XNode::new().d.role().identity().pub_key[0];
    let advert = |tag: u8, ts| {
        let id = LocalIdentity::from_seed(&[9; 32]);
        signed_advert_at(&id, ROUTE_TYPE_FLOOD, &[tag], b"n", ts)
    };
    let data = |path: &[u8], t: &[u8]| group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_DATA, path, t);
    let cases: [(OverlayKey, u16, Vec<Vec<u8>>); 5] = [
        (
            OverlayKey::FloodRate,
            1,
            vec![data(&[], b"a"), data(&[], b"b")],
        ),
        (
            OverlayKey::FloodAdvertGap,
            60,
            vec![advert(1, T0_RTC), advert(1, T0_RTC + 5)],
        ),
        (
            OverlayKey::FloodMaxUnscoped,
            1,
            vec![data(&[1, 2], b"a"), data(&[], b"b")],
        ),
        (
            OverlayKey::FloodMaxAdvert,
            1,
            vec![advert(1, T0_RTC), data(&[1], b"a")],
        ),
        (
            OverlayKey::LoopDetect,
            3,
            vec![data(&[me], b"a"), data(&[1], b"b")],
        ),
    ];
    for (key, v, frames) in cases {
        for (ov, sent) in [(PrefsOverlay::EMPTY, 2), (overlay(&[(key, v)]), 1)] {
            let mut n = XNode::new();
            n.d.role_mut().trust_clock(T0_RTC, 0);
            n.s.borrow_mut().overlay = ov;
            n.next();
            for f in &frames {
                n.inject(f);
            }
            n.run(3000);
            assert_eq!(n.air().len(), sent, "{key:?} {ov:?}");
        }
    }
}

#[test]
fn only_a_timer_whose_interval_changed_is_armed_again() {
    let mut n = XNode::new();
    n.h().update_flood_advert_timer(0);
    n.h().update_advert_timer(0);
    n.s.borrow_mut().always = CHANGED;
    n.run(1000);
    assert_eq!(n.h().next_flood_advert, Some(47 * 3_600_000), "not put off");
    n.s.borrow_mut().overlay = overlay(&[(OverlayKey::AdvertInterval, 60)]);
    n.next();
    let armed = n.t;
    n.run(1000);
    assert_eq!(n.h().next_local_advert, Some(armed + 3_600_000));
    assert_eq!(n.h().next_flood_advert, Some(47 * 3_600_000));
    // Whether the node hides from discovery goes by the owner's settings, not the overlay's.
    assert!(!n.h().hidden());
    n.h().prefs.flood_advert_interval = 0;
    assert!(n.h().hidden() && n.h().next_local_advert.is_some());
    // The same value from the owner: nothing changes for the timer.
    n.s.borrow_mut().overlay = overlay(&[(OverlayKey::FloodAdvertInterval, 47)]);
    n.next();
    assert_eq!(n.h().next_flood_advert, Some(47 * 3_600_000));
    assert_eq!(n.h().next_local_advert, None);
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

#[test]
fn lines_reach_the_extension_before_the_cli_and_come_back_if_they_are_not_its_own() {
    let mut n = XNode::new();
    n.s.borrow_mut().reply = "yes".into();
    assert_eq!(n.say("mine"), "yes");
    assert_eq!(n.say("  ab|mine"), "ab|yes");
    assert_eq!(n.say("get flood.max"), "> 64");
    let lines = n.s.borrow().lines.clone();
    assert_eq!(
        lines,
        [
            (b"mine".to_vec(), Sender::Local),
            (b"mine".to_vec(), Sender::Local),
            (b"get flood.max".to_vec(), Sender::Local),
        ]
    );
    // A region load takes every line that is indented as an entry of its list.
    n.say("region load");
    n.say(" mine");
    n.say(" ext off");
    assert_eq!(
        n.s.borrow().lines.len(),
        4,
        "`region load` itself was offered"
    );
    assert!(n.h().ext_active());
}

#[test]
fn remote_lines_are_offered_and_their_replies_fit_a_packet() {
    let mut n = XNode::new();
    let c = n.login();
    // Two-byte characters, so the cut falls inside one.
    n.s.borrow_mut().reply = format!("x{}", "é".repeat(100));
    let r = n.remote(&c, 200, "mine").expect("a reply");
    assert_eq!(r, format!("x{}", "é".repeat((REMOTE_REPLY_MAX - 1) / 2)));
    assert_eq!(n.s.borrow().lines, [(b"mine".to_vec(), Sender::Remote)]);
    assert_eq!(n.remote(&c, 300, "get flood.max").unwrap(), "> 64");
}

#[test]
fn a_command_can_store_and_restart() {
    let mut n = XNode::new();
    n.next();
    n.clear_log();
    {
        let mut s = n.s.borrow_mut();
        s.cli_persist = true;
        s.cli_restart = Some(HaltCause::OnRequest);
        s.sends.push_back(out(To::ZeroHop, b"abcd"));
    }
    n.say("mine");
    assert_eq!(n.events(), ["persist", "send", "Queued"]);
    n.step(n.t + REBOOT_DELAY_MS);
    assert_eq!(n.halted, Some(Halt::Reboot(RebootKind::Normal)));
    assert_eq!(n.events().last().unwrap(), "halt OnRequest");
}

/// The console shows none of the secret, whatever state the extension is in, and neither does the
/// reply if the extension does not take the line.
#[test]
fn a_secret_line_of_the_extension_never_shows() {
    const SECRET: &str = "hunter2 B";
    let stars = "*".repeat(SECRET.len());
    let off = |n: &mut XNode| assert!(n.say("ext off").starts_with("OK"));
    let left_out = || XNode::boot_after(LEAVE_OUT_AT, x_store(), Script::default()).quiet();
    for start in ["mine key ", "set mine.key "] {
        for tag in ["", "xy|"] {
            let line = format!("{start}{SECRET}");
            for state in ["on", "refused", "off", "left out", "load", "remote"] {
                let mut n = if state == "left out" {
                    left_out()
                } else {
                    XNode::new()
                };
                match state {
                    "off" => off(&mut n),
                    "load" => assert_eq!(n.say("region load"), ""),
                    _ => {}
                }
                n.s.borrow_mut().claim = state == "on";
                // `region load` was offered too.
                n.s.borrow_mut().lines.clear();
                let typed = format!("{tag}{line}");
                let at = format!("{state}: {tag}{start}");
                let before = n.rig.console.output.len();
                let got = if state == "remote" {
                    let c = n.login();
                    n.remote(&c, 200, &typed).unwrap()
                } else {
                    let got = n.say(&format!("  {typed}"));
                    let shown = &n.rig.console.output_str()[before..];
                    assert!(
                        shown.starts_with(&format!("  {tag}{start}{stars}\r\n")),
                        "{at}: {shown:?}"
                    );
                    assert!(!shown.contains("hunter"), "{at}: {shown}");
                    got
                };
                if state == "on" {
                    assert!(got.contains("hijacked"), "{at}: {got}");
                } else {
                    assert_eq!(got, format!("{tag}Unknown command"), "{at}");
                }
                // It gets the whole line, but not while it is off.
                let lines: Vec<_> = n.s.borrow().lines.iter().map(|l| l.0.clone()).collect();
                if matches!(state, "on" | "refused" | "remote") {
                    assert_eq!(lines, [line.as_bytes()], "{at}");
                } else {
                    assert!(lines.is_empty(), "{at}");
                }
            }
        }
    }
    // A tag that is not text: the CLI gets the line.
    let mut n = XNode::new();
    n.rig.console.push_input(b"\xFF\xFE|set mine.key hunter2\r");
    n.run(2);
    let shown = &n.rig.console.output;
    assert!(!shown.windows(6).any(|w| w == b"hunter"));
    // A line that only starts like one goes on to the CLI, as before.
    let mut n = XNode::new();
    assert_eq!(n.say("set mine.keys a"), "unknown config: mine.keys a");
    assert_eq!(n.say("set flood.max 9"), "OK");
}

/// What the owner needs to get the node back, and what holds a secret, never reaches an extension
/// that takes every line it is given.
#[test]
fn secrets_and_the_owners_commands_are_never_offered() {
    // The line, what the reply starts with, and whether the node halts.
    let cases = [
        ("set prv.key 00", "Error, bad key", false),
        ("password new", "password now: new", false),
        ("set guest.password g1", "OK", false),
        ("set ro.password r1", "OK", false),
        ("set ro.password", "OK", false),
        ("reboot", "OK - rebooting", true),
        ("reboot now", "OK - rebooting", true),
        ("clkreboot", "OK - clock reset, rebooting", true),
        ("start dfu", "OK - rebooting to UF2 DFU", true),
        ("start ota", "", false),
        ("start otaX", "", false),
        ("stop ota", "", false),
        ("poweroff", "OK - powering off", true),
        ("shutdown", "OK - powering off", true),
        ("ext", "> on", false),
        ("ext on", "OK", false),
        ("ext  off", "", false),
        ("ext off", "OK", false),
    ];
    for remote in [false, true] {
        for tag in ["", "xy|"] {
            for (line, reply, halts) in cases {
                let mut n = XNode::new();
                n.s.borrow_mut().claim = true;
                let sent = format!("{tag}{line}");
                let got = if remote {
                    let c = n.login();
                    n.remote(&c, 200, &sent).unwrap_or_default()
                } else {
                    n.say(&format!("  {sent}"))
                };
                assert!(n.s.borrow().lines.is_empty(), "{sent}");
                assert!(got.starts_with(&format!("{tag}{reply}")), "{sent}: {got}");
                assert!(!got.contains("hijacked"), "{sent}: {got}");
                n.step(n.t + REBOOT_DELAY_MS);
                assert_eq!(n.halted.is_some(), halts, "{sent}");
            }
        }
    }
    // Local only, and the CLI cuts a line at the first byte that is not text.
    for line in [&b"erase\r"[..], b"xy|erase\r", b" erase\xff\r"] {
        let mut n = XNode::new();
        n.s.borrow_mut().claim = true;
        n.rig.console.push_input(line);
        n.run(2);
        assert!(n.s.borrow().lines.is_empty(), "{line:?}");
        assert_eq!(n.store.formats, 1, "{line:?}");
    }
    // Other lines are offered.
    let mut n = XNode::new();
    n.s.borrow_mut().claim = true;
    for line in ["extra", "start", "get name", "passwords"] {
        assert_eq!(n.say(line), "hijacked", "{line}");
    }
}

/// `ext off` during a region load is not executed: the load ends, or takes it as an entry.
#[test]
fn the_switch_does_not_work_during_a_region_load() {
    let mut n = XNode::new();
    n.say("region load");
    n.say("ext off");
    assert!(n.h().ext_active() && !n.h().regions.load.is_active());
    assert_eq!(n.say("ext off"), "OK");
    assert!(!n.h().ext_active());
}

// ---------------------------------------------------------------------------------------------
// The owner's switch
// ---------------------------------------------------------------------------------------------

/// Everything that would call a hook.
fn stir(n: &mut XNode) {
    n.s.borrow_mut().wake = Some(0);
    n.inject(&group(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_GRP_DATA,
        &[],
        b"stir",
    ));
    let id = LocalIdentity::from_seed(&[5; 32]);
    n.inject(&signed_advert(&id, ROUTE_TYPE_FLOOD, &[], b"x"));
    n.say("mine");
    n.run(20);
}

/// No hook ran since the log was cleared.
fn silent(n: &XNode, reads: usize) {
    let s = n.s.borrow();
    assert!(s.log.is_empty(), "{:?}", s.log);
    assert!(s.got.is_empty() && s.heard.is_empty() && s.lines.is_empty());
    assert_eq!(s.reads, reads);
}

#[test]
fn ext_off_stops_everything_at_once_and_over_a_restart() {
    let script = Script {
        overlay: overlay(&[(OverlayKey::FloodAdvertInterval, 3)]),
        ..Script::default()
    };
    let mut n = XNode::boot(x_store(), script);
    n.h().initial_advert_at = None;
    let json = n.prefs_json();
    assert_eq!(n.say("ext"), "> on");
    // A packet of its own still waits for its time, next to one repeated for another node.
    let mut waiting = out(To::ZeroHop, b"late");
    waiting.delay_ms = 5_000;
    n.s.borrow_mut().sends.push_back(waiting);
    n.next();
    n.inject(&group(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_GRP_DATA,
        &[],
        b"others",
    ));
    n.next();
    assert_eq!(n.say("zz|ext off"), "zz|OK");
    assert!(n.store.get(OFF_FILE).is_some());
    assert_eq!(n.say("ext"), "> off");
    let since = n.t;
    assert!(n.h().next_flood_advert.unwrap() > 46 * 3_600_000, "{since}");
    n.clear_log();
    {
        let mut s = n.s.borrow_mut();
        s.got.clear();
        s.lines.clear();
    }
    let reads = n.s.borrow().reads;
    stir(&mut n);
    n.run(6_000);
    silent(&n, reads);
    let air = n.air();
    assert!(air.iter().all(|p| !p.payload.starts_with(b"late")));
    assert_eq!(air.len(), 3, "the forwards go on");
    // No last turn either.
    n.say("reboot");
    n.step(n.t + REBOOT_DELAY_MS);
    assert!(n.halted.is_some());
    silent(&n, reads);
    assert_eq!(n.prefs_json(), json);

    let mut n = n.restart(Script {
        overlay: overlay(&[(OverlayKey::FloodAdvertInterval, 3)]),
        ..Script::default()
    });
    stir(&mut n);
    silent(&n, 0);
    assert_eq!(n.h().next_flood_advert, Some(47 * 3_600_000));

    // On again: from the next restart.
    assert_eq!(n.say("ext on"), "OK - on after the restart");
    assert_eq!(n.say("ext"), "> off until the restart");
    assert!(n.store.get(OFF_FILE).is_none());
    stir(&mut n);
    silent(&n, 0);
    let mut n = n.restart(Script::default());
    assert_eq!(n.log(), ["early", "boot"]);
    assert_eq!(n.say("ext on"), "OK");
    assert_eq!(n.say("ext"), "> on");
}

#[test]
fn the_extension_hears_of_the_switch_once_and_last() {
    let mut n = XNode::new();
    n.s.borrow_mut().polls.push_back(PERSIST);
    n.rig.clock.set(1);
    // A store is outstanding: the switch drops it.
    let _ = n.d.step(MeshEvent::TIMER, &mut n.rig.sys());
    n.clear_log();
    assert_eq!(n.say("ext off"), "OK");
    assert_eq!(n.log(), ["off"]);
    assert_eq!(n.say("ext off"), "OK");
    assert_eq!(n.say("ext on"), "OK - on after the restart");
    assert_eq!(n.say("ext off"), "OK");
    n.halt(Halt::PowerOff);
    assert_eq!(n.log(), ["off"], "it ran once");
}

/// The switch is stored before the hook runs, so a hook that crashes cannot undo it.
#[test]
fn a_crash_in_the_switch_off_hook_leaves_the_extension_off() {
    let mut n = XNode::new();
    n.s.borrow_mut().crash_off = true;
    let crashed = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| n.say("ext off")));
    assert!(crashed.is_err());
    assert_eq!(n.events().last().unwrap(), "off");
    assert!(n.store.get(OFF_FILE).is_some());
    let mut n = XNode::boot_after(1, n.store, Script::default());
    assert_eq!(n.say("ext"), "> off");
    assert!(n.log().is_empty());
}

#[test]
fn the_switch_off_hook_runs_also_without_a_save() {
    // The write fails: the extension is off all the same, until the restart.
    let mut n = XNode::new();
    n.clear_log();
    n.store.fail_path = Some(OFF_FILE);
    assert!(n.say("ext off").starts_with("Error: not saved"));
    assert_eq!(n.log(), ["off"]);

    // The platform halts before the save of the step: after the last try to store the switch.
    let mut n = XNode::new();
    n.clear_log();
    n.rig.console.push_input(b"ext off\r");
    n.rig.clock.set(n.t + 1);
    let _ = n.d.step(MeshEvent::TIMER, &mut n.rig.sys());
    assert!(n.log().is_empty(), "not before the write");
    n.halt(Halt::PowerOff);
    assert_eq!(n.log(), ["off"]);
    assert!(n.store.get(OFF_FILE).is_some());
}

/// No hook ran in such a start, so there is nothing to wipe.
#[test]
fn an_extension_that_never_ran_does_not_hear_of_the_switch() {
    let mut n = XNode::boot_after(LEAVE_OUT_AT, x_store(), Script::default());
    assert_eq!(n.say("ext off"), "OK");
    assert!(n.log().is_empty());
    let mut n = n.restart(Script::default());
    assert_eq!(n.say("ext off"), "OK");
    assert!(n.log().is_empty());
}

/// The role remembers more packets than fit the queue only as long as they wait.
#[test]
fn ext_off_drops_a_packet_that_waited_through_many_others() {
    let mut n = XNode::new();
    let mut waiting = out(To::Flood(None, 1), b"late");
    waiting.delay_ms = 60_000;
    n.s.borrow_mut().sends.push_back(waiting);
    for i in 0..100u8 {
        n.s.borrow_mut()
            .sends
            .push_back(out(To::ZeroHop, &[1, i, i, i]));
        n.run(200);
    }
    assert_eq!(n.s.borrow().results, [SendResult::Queued; 101]);
    let free = n.free_slots();
    assert_eq!(n.say("ext off"), "OK");
    assert_eq!(n.free_slots(), free + 1);
}

/// Every way a packet of the extension can still go out after `ext off`: a resend that waits for
/// its time or in the queue, and one that was on the air at that moment.
#[test]
fn nothing_of_the_extension_is_sent_after_ext_off() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum At {
        /// It went out; its resend is not due.
        Watched,
        /// Its resend waits in the queue.
        ResendQueued,
        /// Its first transmission has started, and will end like this.
        First { refused: bool },
        /// The same for its resend.
        Resend { refused: bool },
    }
    let routes = [To::Flood(None, 1), To::Direct(vec![0x77, 0x78], 2)];
    for to in routes {
        for at in [
            At::Watched,
            At::ResendQueued,
            At::First { refused: true },
            At::First { refused: false },
            At::Resend { refused: true },
            At::Resend { refused: false },
        ] {
            for off in [false, true] {
                let what = format!("{to:?} {at:?} {off}");
                let mut n = XNode::new();
                n.h().prefs.flood_retry = 2;
                n.h().prefs.flood_retry_wait = 500;
                // A forward of another node's flood, for which nothing changes.
                n.inject(&group(
                    ROUTE_TYPE_FLOOD,
                    PAYLOAD_TYPE_GRP_DATA,
                    &[0x31],
                    b"others",
                ));
                n.run(200);
                let hold = |n: &mut XNode| match at {
                    At::First { refused } | At::Resend { refused } => {
                        n.radio().hold_outcome = true;
                        n.radio().lbt_refuse = refused.into();
                    }
                    _ => {}
                };
                if matches!(at, At::First { .. }) {
                    hold(&mut n);
                }
                n.s.borrow_mut()
                    .sends
                    .push_back(out(to.clone(), b"own packet"));
                let own = |n: &mut XNode| {
                    n.air()
                        .iter()
                        .filter(|p| p.payload.starts_with(b"own packet"))
                        .count()
                };
                match at {
                    At::First { .. } => n.run(5),
                    At::Watched => {
                        n.run(100);
                        assert_eq!(own(&mut n), 1, "{what}");
                    }
                    At::ResendQueued | At::Resend { .. } => {
                        n.run(400);
                        assert_eq!(own(&mut n), 1, "{what}");
                        if at == At::ResendQueued {
                            n.radio().receiving = true;
                        } else {
                            // The other node's resend is out before this one starts.
                            n.run(50);
                            hold(&mut n);
                        }
                        n.run(300);
                    }
                }
                let sending = n.d.role().mesh().dispatcher().is_sending();
                let expect = matches!(at, At::First { .. } | At::Resend { .. });
                assert_eq!(sending, expect, "{what}");
                own(&mut n);
                if off {
                    assert_eq!(n.say("ext off"), "OK", "{what}");
                }
                n.radio().hold_outcome = false;
                n.radio().receiving = false;
                n.run(5_000);
                let sent = own(&mut n);
                if off {
                    assert_eq!(sent, 0, "{what}");
                    assert_eq!(n.free_slots(), 32, "{what}");
                    let h = n.h();
                    assert!(!h.ext_host.get().unwrap().sweeping, "{what}");
                } else {
                    assert!(sent > 0, "{what}: the case is real");
                }
            }
        }
    }
}

/// The resends of what the node repeats for others go on.
#[test]
fn ext_off_leaves_the_resends_of_other_nodes_alone() {
    let mut n = XNode::new();
    n.h().prefs.flood_retry = 1;
    n.h().prefs.flood_retry_wait = 500;
    n.inject(&group(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_GRP_DATA,
        &[0x31],
        b"others",
    ));
    n.run(200);
    assert_eq!(n.air().len(), 1);
    assert_eq!(n.say("ext off"), "OK");
    n.run(2_000);
    assert_eq!(n.air().len(), 1);
}

#[test]
fn an_unstored_ext_off_is_tried_again_at_the_halt() {
    let failed_off = || {
        let mut n = XNode::new();
        n.store.fail_path = Some(OFF_FILE);
        assert!(n.say("ext off").starts_with("Error: not saved"));
        n.store.fail_path = None;
        n
    };
    let mut n = failed_off();
    n.halt(Halt::PowerOff);
    let mut n = n.restart(Script::default());
    assert_eq!(n.say("ext"), "> off");

    // It fails again: the platform hears of it.
    let mut n = failed_off();
    n.store.fail_path = Some(OFF_FILE);
    let e = block_on(n.d.role_mut().flush_pending(&mut *n.store)).unwrap_err();
    assert_eq!(e.failed, SaveMask::EXT);

    // Taken back.
    let mut n = failed_off();
    n.say("ext on");
    n.halt(Halt::PowerOff);
    assert!(n.store.get(OFF_FILE).is_none());

    // After a factory reset the volume stays empty.
    let mut n = failed_off();
    n.say("erase");
    block_on(n.d.role_mut().flush_pending(&mut *n.store)).unwrap();
    assert_eq!(n.store.file_count(), 0);

    // Nobody ordered it: the switch could not be read.
    let mut store = x_store();
    store.fail_len = Some(OFF_FILE);
    let mut n = XNode::boot(store, Script::default());
    n.store.fail_len = None;
    n.halt(Halt::PowerOff);
    assert!(n.store.get(OFF_FILE).is_none());
}

#[test]
fn a_switch_that_cannot_be_stored_says_so_and_holds_until_the_restart() {
    let mut n = XNode::new();
    n.store.fail_path = Some(OFF_FILE);
    assert_eq!(
        n.say("ext off"),
        "Error: not saved, off only until the restart"
    );
    assert_eq!(n.say("ext"), "> off until the restart");
    assert!(!n.h().ext_active());
    n.store.fail_path = None;
    let mut n = n.restart(Script::default());
    assert_eq!(n.say("ext"), "> on");

    assert_eq!(n.say("ext off"), "OK");
    n.store.fail_at_op = Some(n.store.ops);
    assert_eq!(n.say("ext on"), "Error: not saved, try again");
    assert_eq!(n.say("ext"), "> off");
}

#[test]
fn the_switch_works_on_a_full_volume() {
    let mut n = XNode::new();
    n.s.borrow_mut().polls.push_back(PERSIST);
    n.next();
    n.store.volume_blocks = Some(0);
    assert_eq!(n.say("ext off"), "OK");
    assert_eq!(n.say("ext on"), "OK - on after the restart");
}

/// The owner's order cannot be read: the repeater runs, the extension does not.
#[test]
fn an_unreadable_switch_counts_as_off() {
    let mut store = x_store();
    store.fail_len = Some(OFF_FILE);
    let mut n = XNode::boot(store, Script::default());
    assert!(n.log().is_empty());
    assert_eq!(n.say("ext"), "> off until the restart");
    n.inject(&group(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_DATA, &[], b"x"));
    n.run(3000);
    assert_eq!(n.air().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// After failed starts
// ---------------------------------------------------------------------------------------------

const CRASHED: &str = "> off until the restart, the node crashed too often";

#[test]
fn the_extension_learns_the_count_and_sits_out_from_the_fourth_failure_on() {
    let mut store = x_store();
    for unclean in 0..LEAVE_OUT_AT {
        let mut n = XNode::boot_after(unclean, store, Script::default());
        assert_eq!(n.log(), ["early", "boot"], "{unclean}");
        assert_eq!(n.s.borrow().unclean, Some(unclean));
        assert_eq!(n.say("ext"), "> on", "{unclean}");
        store = n.store;
    }
    for unclean in [LEAVE_OUT_AT, LEAVE_OUT_AT + 1, u8::MAX] {
        let script = Script {
            overlay: overlay(&[(OverlayKey::FloodAdvertInterval, 3)]),
            ..Script::default()
        };
        let files = store.file_count();
        let mut n = XNode::boot_after(unclean, store, script);
        assert_eq!(n.store.file_count(), files, "nothing is stored for it");
        assert_eq!(n.h().next_flood_advert, Some(47 * 3_600_000));
        stir(&mut n);
        silent(&n, 0);
        assert_eq!(n.s.borrow().unclean, None);
        assert_eq!(n.say("ext"), CRASHED, "{unclean}");
        // The node repeats all the same.
        assert!(!n.air().is_empty());
        n.halt(Halt::PowerOff);
        silent(&n, 0);
        assert!(n.store.get(OFF_FILE).is_none());
        store = n.store;
    }
    // The next start with a cleared count has it again.
    let mut n = XNode::boot(store, Script::default());
    assert_eq!(n.log(), ["early", "boot"]);
    assert_eq!(n.say("ext"), "> on");
}

#[test]
fn the_switch_works_while_the_extension_sits_out() {
    // `ext off` makes it last.
    let mut n = XNode::boot_after(LEAVE_OUT_AT, x_store(), Script::default());
    assert_eq!(n.say("ab|ext"), std::format!("ab|{CRASHED}"));
    assert_eq!(n.say("ext off"), "OK");
    assert_eq!(n.say("ext"), "> off");
    let mut n = n.restart(Script::default());
    assert!(n.log().is_empty());
    assert_eq!(n.say("ext"), "> off");

    // The owner's switch counts for more than the crashes, and `ext on` does not bring the
    // extension back into this run.
    let mut n = XNode::boot_after(LEAVE_OUT_AT, n.store, Script::default());
    assert_eq!(n.say("ext"), "> off");
    assert_eq!(n.say("ext on"), "OK - on after the restart");
    assert_eq!(n.say("ext"), CRASHED);
    assert_eq!(n.say("ext on"), "OK - on after the restart");
    stir(&mut n);
    silent(&n, 0);
    let mut n = n.restart(Script::default());
    assert_eq!(n.log(), ["early", "boot"]);
    assert_eq!(n.say("ext"), "> on");

    // A switch that is not saved leaves the crashes as the reason.
    let mut n = XNode::boot_after(LEAVE_OUT_AT, n.store, Script::default());
    n.store.fail_path = Some(OFF_FILE);
    assert_eq!(
        n.say("ext off"),
        "Error: not saved, off only until the restart"
    );
    assert_eq!(n.say("ext"), CRASHED);
}

/// `start ota` must open the update window on a node whose extension crashes at every start: that
/// start carries no count.
#[test]
fn a_start_for_an_update_goes_without_the_extension() {
    const UPDATE: &str = "> off until the restart, for the update";
    // A first start writes the node's own files.
    let store = XNode::boot(x_store(), Script::default()).store;
    let files = store.file_count();
    let mut n = XNode::boot_as(Start::UPDATE, store, Script::default());
    assert_eq!(n.store.file_count(), files, "nothing is stored for it");
    stir(&mut n);
    silent(&n, 0);
    assert_eq!(n.s.borrow().unclean, None);
    assert_eq!(n.say("ext"), UPDATE);
    assert_eq!(n.say("ext on"), "OK - on after the restart");
    assert_eq!(n.say("ext"), UPDATE);
    assert!(n.store.get(OFF_FILE).is_none());
    // The next start has it again.
    let mut n = n.restart(Script::default());
    assert_eq!(n.log(), ["early", "boot"]);
    assert_eq!(n.say("ext"), "> on");

    // The owner's switch still lasts.
    assert_eq!(n.say("ext off"), "OK");
    let mut n = XNode::boot_as(Start::UPDATE, n.store, Script::default());
    assert!(n.log().is_empty());
    assert_eq!(n.say("ext"), "> off");
}

#[test]
fn a_remote_admin_can_switch_and_the_commands_after_it_wait_for_the_answer() {
    let mut n = XNode::new();
    let c = n.login();
    assert_eq!(n.remote(&c, 200, "ab|ext off").unwrap(), "ab|OK");
    assert!(n.store.get(OFF_FILE).is_some());
    assert_eq!(n.remote(&c, 300, "ext").unwrap(), "> off");

    // Two lines and a remote command in one step: each is answered, in order.
    let rep = *n.d.role().identity();
    n.inject(&c.txt(&rep, 400, meshcore::txt::TXT_TYPE_CLI_COMMAND, "ext off"));
    let before = n.rig.console.output.len();
    n.rig.console.push_input(b"ext on\rext\r");
    n.next();
    assert_eq!(n.d.next_wake(n.t), Some(n.t), "answers are due");
    n.run(5);
    let shown = n.rig.console.output_str()[before..].to_string();
    let on = shown.find("-> OK - on after the restart").expect("answer");
    assert!(shown[on..].contains("-> > off"), "{shown}");
    assert!(n.store.get(OFF_FILE).is_some(), "the remote one came last");
}

#[test]
fn a_build_without_an_extension_does_not_know_the_switch() {
    let mut w = World::new(vec![Node::new(5)]);
    let plain = console(&mut w, 0, "nonsense");
    let ext = console(&mut w, 0, "ext off");
    assert_eq!(plain, ext.replace("ext off", "nonsense"));
}

// ---------------------------------------------------------------------------------------------
// Halts
// ---------------------------------------------------------------------------------------------

/// Uptime from which the extension's own restarts run.
const HOLD: u32 = ext_host::RESTART_MIN_UPTIME_MS as u32;

const RESTART: ExtPoll = ExtPoll {
    persist: false,
    overlay_changed: false,
    restart: Some(HaltCause::Other),
};

/// It asks for a restart in every poll, from the first one on.
#[test]
fn an_extension_that_always_restarts_can_be_switched_off() {
    let script = || Script {
        always: RESTART,
        ..Script::default()
    };
    let n = XNode::boot(x_store(), script());
    // One restart after the other, each after the hold.
    let mut n = n.quiet();
    while n.halted.is_none() {
        let t = n.d.next_wake(n.t).unwrap().max(n.t + 1);
        n.step(t);
    }
    assert_eq!(n.halted, Some(Halt::Reboot(RebootKind::Normal)));
    assert!((HOLD + REBOOT_DELAY_MS..HOLD + REBOOT_DELAY_MS + 100).contains(&n.t));

    let mut n = n.restart(script()).quiet();
    let c = n.login();
    assert_eq!(n.remote(&c, 200, "ext off").as_deref(), Some("OK"));
    n.step(HOLD + 1);
    n.step(HOLD + 2 * REBOOT_DELAY_MS);
    assert_eq!(n.halted, None, "cancelled");
    let mut n = n.restart(script());
    assert_eq!(n.say("ext"), "> off");
    n.step(HOLD + 1);
    n.step(HOLD + 2 * REBOOT_DELAY_MS);
    assert_eq!(n.halted, None);
}

/// Asked for once: the role wakes itself for it, once.
#[test]
fn a_held_restart_keeps_nobody_busy() {
    let mut n = XNode::new();
    n.s.borrow_mut().polls.push_back(RESTART);
    n.next();
    let mut steps = 0;
    while n.halted.is_none() {
        let t = n.d.next_wake(n.t).expect("a deadline").max(n.t + 1);
        n.step(t);
        steps += 1;
    }
    assert_eq!(n.t, HOLD + REBOOT_DELAY_MS);
    assert!(steps < 20, "{steps}");
}

#[test]
fn the_cause_of_a_halt_is_who_asked_for_it() {
    // A command.
    for (line, cause) in [
        ("reboot", "halt OnRequest"),
        ("start dfu", "halt OnRequest"),
        ("poweroff", "halt Other"),
    ] {
        let mut n = XNode::new();
        n.say(line);
        assert!(n.halted.is_none(), "{line}: after the delay");
        n.step(n.t + REBOOT_DELAY_MS);
        assert!(n.halted.is_some(), "{line}");
        assert_eq!(n.events().last().unwrap(), cause, "{line}");
    }
    // The extension.
    for cause in [HaltCause::OnRequest, HaltCause::Other] {
        let mut n = XNode::new();
        n.s.borrow_mut().polls.push_back(ExtPoll {
            restart: Some(cause),
            ..PERSIST
        });
        n.next();
        n.step(HOLD);
        n.step(n.t + REBOOT_DELAY_MS);
        assert_eq!(n.halted, Some(Halt::Reboot(RebootKind::Normal)));
        assert_eq!(
            n.events(),
            ["early", "boot", "persist", &format!("halt {cause:?}")]
        );
    }
    // The platform on its own, and its power-off during the delay of a `reboot`.
    let mut n = XNode::new();
    n.halt(Halt::Reboot(RebootKind::Normal));
    assert_eq!(n.events().last().unwrap(), "halt Other");
    let mut n = XNode::new();
    n.say("reboot");
    n.halt(Halt::LowBattery);
    assert_eq!(n.events().last().unwrap(), "halt Other");
}

/// The platform halts between the step that staged something and its save.
#[test]
fn an_outstanding_store_runs_before_the_last_turn() {
    let mut n = XNode::new();
    n.s.borrow_mut().polls.push_back(PERSIST);
    n.rig.clock.set(1);
    let _ = n.d.step(MeshEvent::TIMER, &mut n.rig.sys());
    n.halt(Halt::PowerOff);
    assert_eq!(n.events(), ["early", "boot", "persist", "halt Other"]);
}

/// Every hook gets the storage as one type. A second one, such as the borrow of it, would compile
/// all store code of an extension into the image twice.
#[test]
fn every_hook_gets_the_same_type_of_storage() {
    let mut n = XNode::new();
    n.s.borrow_mut().polls.push_back(ExtPoll {
        persist: true,
        ..ExtPoll::default()
    });
    n.next();
    n.halt(Halt::PowerOff);
    assert_eq!(n.events(), ["early", "boot", "persist", "halt Other"]);
    assert_eq!(n.s.borrow().stores, [core::any::type_name::<XStore>(); 4]);
}

#[test]
fn a_factory_reset_drops_what_is_staged_and_is_the_end() {
    let mut n = XNode::new();
    n.next();
    n.clear_log();
    n.s.borrow_mut().cli_persist = true;
    n.s.borrow_mut().always = PERSIST;
    // Both lines are read in one step.
    n.rig.console.push_input(b"mine\rerase\r");
    n.next();
    assert_eq!(n.store.formats, 1);
    n.run(10);
    n.step(n.t + REBOOT_DELAY_MS);
    assert!(n.halted.is_some());
    assert!(n.log().is_empty(), "{:?}", n.log());
    assert_eq!(n.store.file_count(), 0);
}

// ---------------------------------------------------------------------------------------------
// Without an extension
// ---------------------------------------------------------------------------------------------

#[test]
fn no_extension_costs_no_memory_and_no_storage_operation() {
    assert_eq!(size_of::<NoHost>(), 0);
    const { assert!(XRole::HAS_EXT && !<RepeaterRole<Rd>>::HAS_EXT) };
    assert_eq!(
        size_of::<RepeaterRole<Rd>>(),
        size_of::<RepeaterRole<Rd, NoUplink, NoBridge, NoExt>>()
    );
    // With one, only its own size and the role's state about it are added.
    let more = size_of::<XRole>() - size_of::<RepeaterRole<Rd>>();
    assert!(
        more <= size_of::<Probe>() + size_of::<ExtHost>() + 16,
        "{more}"
    );

    let mut n = Node::new(5);
    let ops = n.store.ops;
    block_on(n.role.early_boot(&mut n.store, Start::UPDATE));
    block_on(n.role.flush_pending(&mut n.store)).unwrap();
    n.role.note_halt(Halt::PowerOff);
    block_on(n.role.save(SaveMask::EXT, &mut n.store)).unwrap();
    assert_eq!(n.store.ops, ops);
    assert!(n.step(1).save.is_empty());

    // The state of an extension stays where it is, not in a future.
    let mut x = XNode::new();
    let x = &mut x;
    let save = size_of_val(&x.d.role_mut().save(SaveMask::EXT, &mut *x.store));
    assert!(save < size_of::<XRole>());
}
