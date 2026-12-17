//! The uplink in the repeater and the room server: boot, the `uplink.*` commands, received
//! frames, the status, login tokens, network time and the settings file, over a recording
//! port and a RAM volume.

use std::boxed::Box;
use std::string::{String, ToString};
use std::vec::Vec;

use meshcore::identity::LocalIdentity;
use meshcore::rng::{CryptoRng, Rng};

use crate::cli::CliCaps;
use crate::datastore::ServerStore;
use crate::effects::SaveMask;
use crate::prefs::{BuildDefaults, NodePrefs, cstr_bytes};
use crate::role::{BootCfg, BootInPlace, Driver, MeshEvent, Persist, Role, RoleInfo, perform};
use crate::roles::repeater::RepeaterRole;
use crate::roles::room::RoomServerRole;
use crate::storage::ram::{RamStorage, block_on};
use crate::storage::{SliceSource, Storage};
use crate::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
use crate::uplink::addon::{Profile, UplinkAddon, UplinkHook};
use crate::uplink::test_port::Port;
use crate::uplink::token::write_token;
use crate::uplink::{
    CREDS_PATH, ObserverCreds, SlotState, SntpSample, TOKEN_MAX, TOKEN_TTL_S, TopicKind,
};

type Rd = QueueRadio<32>;
type Store = RamStorage<12, 6144>;
type Hook = UplinkAddon<Port>;

const T0_RTC: u32 = 1_800_000_000;
const BATTERY_MV: u16 = 3987;
/// The build time the roles boot with: `T0_RTC` is a plausible token time for it.
const BUILD_EPOCH: u32 = 1_790_000_000;

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

fn cfg() -> BootCfg {
    BootCfg {
        firmware_version: "1.19.0.1",
        build_date: "t",
        manufacturer: "Test Board",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        build_epoch: BUILD_EPOCH,
        adv_blob_slots: 20,
    }
}

fn hook() -> Hook {
    UplinkAddon::blank(Port::default(), Profile::Node)
}

/// What the tests need of either role.
trait WithUplink: Role + Persist<Store> + RoleInfo + BootInPlace<Store> {
    fn hook(&self) -> &Hook;
    fn hook_mut(&mut self) -> &mut Hook;
    fn radio(&mut self) -> &mut Rd;
    fn self_id(&self) -> &LocalIdentity;
}

impl WithUplink for RepeaterRole<Rd, Hook> {
    fn hook(&self) -> &Hook {
        self.uplink()
    }
    fn hook_mut(&mut self) -> &mut Hook {
        self.uplink_mut()
    }
    fn radio(&mut self) -> &mut Rd {
        self.mesh_mut().radio()
    }
    fn self_id(&self) -> &LocalIdentity {
        self.mesh().self_id()
    }
}

impl WithUplink for RoomServerRole<Rd, Hook> {
    fn hook(&self) -> &Hook {
        self.uplink()
    }
    fn hook_mut(&mut self) -> &mut Hook {
        self.uplink_mut()
    }
    fn radio(&mut self) -> &mut Rd {
        self.mesh_mut().radio()
    }
    fn self_id(&self) -> &LocalIdentity {
        self.mesh().self_id()
    }
}

fn repeater() -> RepeaterRole<Rd, Hook> {
    RepeaterRole::with_uplink(QueueRadio::new(), hook())
}

fn room() -> RoomServerRole<Rd, Hook> {
    RoomServerRole::with_uplink(QueueRadio::new(), hook())
}

/// A volume with the role's prefs (so the radio counts as configured) and, if `creds` is
/// given, ZephCore's credential file.
fn store_with(room: bool, creds: Option<&ObserverCreds>) -> Store {
    let b = BuildDefaults::default();
    let mut s = Store::new();
    let p = if room {
        NodePrefs::room(&b)
    } else {
        NodePrefs::repeater(&b)
    };
    block_on(ServerStore::new(&mut s, b).save_prefs(&p)).expect("seed prefs");
    if let Some(c) = creds {
        let img = c.to_bytes();
        block_on(s.write_atomic(CREDS_PATH, &mut SliceSource::new(&img[..]))).expect("creds");
    }
    s
}

/// The settings of a node whose uplink is on (or off), with a main broker and an IATA code.
fn creds(enabled: bool) -> ObserverCreds {
    let mut c = ObserverCreds::defaults();
    c.reserved = u8::from(enabled);
    c.mqtt_host = [0; 128];
    c.mqtt_host[..12].copy_from_slice(b"mqtt.example");
    c.mqtt_port = 1883;
    c.mqtt_iata = [0; 8];
    c.mqtt_iata[..3].copy_from_slice(b"AMS");
    c
}

/// A booted role on a RAM volume, driven as the firmware drives it.
struct Node<Ro: Role + Persist<Store> + RoleInfo> {
    d: Box<Driver<Ro>>,
    rig: Rig,
    store: Store,
    t: u32,
    saved: SaveMask,
}

impl<Ro: Role + Persist<Store> + RoleInfo> Node<Ro> {
    /// One step at `t`, performing the saves it asks for.
    fn step(&mut self, t: u32) {
        self.t = t;
        self.rig.clock.set(t);
        let step = {
            let mut sys = self.rig.sys();
            self.d.step(MeshEvent::TIMER, &mut sys)
        };
        self.saved |= step.save;
        if !step.save.is_empty() {
            let rep = block_on(perform(self.d.role_mut(), &step, &mut self.store));
            assert!(rep.save.is_ok());
        }
    }

    /// A console line and its reply text.
    fn say(&mut self, line: &str) -> String {
        // The test console keeps 1 KiB of output.
        self.rig.console.output.clear();
        let before = 0;
        self.rig.console.push_input(line.as_bytes());
        self.rig.console.push_input(b"\r");
        self.step(self.t + 1);
        let out = self.rig.console.output_str();
        let tail = String::from(&out[before..]);
        tail.split_once('\n').map_or(tail.clone(), |(_, r)| {
            r.trim().trim_start_matches("-> ").to_string()
        })
    }
}

impl<Ro: WithUplink> Node<Ro> {
    fn boot(role: Ro, mut store: Store) -> Self {
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(7);
        rig.board.battery_mv = Some(BATTERY_MV);
        let mut d = Box::new(Driver::new(role));
        {
            let mut sys = rig.sys();
            block_on(d.role_mut().boot_in_place(
                &mut store,
                &cfg(),
                &mut sys,
                &mut TestCrypto(XorShiftRng(9)),
            ))
            .expect("boot");
        }
        Self {
            d,
            rig,
            store,
            t: 0,
            saved: SaveMask::NONE,
        }
    }

    /// Reboots on the same volume.
    fn reboot(self, role: Ro) -> Self {
        Self::boot(role, self.store)
    }

    fn port(&self) -> &Port {
        self.d.role().hook().port()
    }

    fn port_mut(&mut self) -> &mut Port {
        self.d.role_mut().hook_mut().port_mut()
    }

    /// The JSON published to `topic` so far, as text.
    fn published(&self, topic: TopicKind) -> Vec<String> {
        self.port()
            .published
            .iter()
            .filter(|p| p.1 == topic)
            .map(|p| String::from_utf8(p.2.clone()).expect("utf-8"))
            .collect()
    }

    /// Receives `frame` and steps.
    fn hear(&mut self, frame: &[u8]) {
        assert!(self.d.role_mut().radio().push_rx(frame, 24, -71));
        self.step(self.t + 1);
    }

    /// A broker comes up: the next step greets it.
    fn broker_up(&mut self) {
        let p = self.port_mut();
        p.slots[0] = SlotState::Up;
        p.news.connected = 1;
        self.step(self.t + 1);
    }

    fn stored_creds(&mut self) -> ObserverCreds {
        let mut img = [0u8; 512];
        let n = block_on(self.store.read(CREDS_PATH, 0, &mut img)).expect("creds file");
        ObserverCreds::from_bytes(&img[..n]).expect("whole file")
    }
}

/// A flood text message of 10 payload bytes: parsed, never for this node.
const FRAME: [u8; 12] = [0x09, 0x00, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| std::format!("{x:02X}")).collect()
}

// ---- Boot and the enable bit --------------------------------------------------------------------

fn boot_starts_the_uplink_only_when_enabled<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let n = Node::boot(make(), store_with(is_room, Some(&creds(false))));
    assert!(!n.d.role().hook().enabled());
    assert!(n.port().configs.is_empty());

    let n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
    assert!(n.d.role().hook().enabled());
    let (common, brokers, _) = &n.port().configs[0];
    assert!(common.packets_topic.starts_with("meshcore/AMS/"));
    // The main broker is always on when the uplink is.
    assert!(brokers[0].enabled);
    assert_eq!(brokers[0].host_str(), "mqtt.example");

    // No file at all: ZephCore's defaults, off.
    let n = Node::boot(make(), store_with(is_room, None));
    assert!(!n.d.role().hook().enabled());
    assert!(n.port().configs.is_empty());
}

#[test]
fn repeater_boot_starts_the_uplink_only_when_enabled() {
    boot_starts_the_uplink_only_when_enabled(repeater, false);
}

#[test]
fn room_boot_starts_the_uplink_only_when_enabled() {
    boot_starts_the_uplink_only_when_enabled(room, true);
}

// ---- The `uplink.*` commands --------------------------------------------------------------------

fn uplink_commands_apply_at_the_next_boot<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let mut n = Node::boot(make(), store_with(is_room, None));
    assert_eq!(n.say("get uplink.enable"), "> off");
    assert_eq!(n.say("get uplink.mqtt.host"), "> (not set)");
    assert_eq!(
        n.say("get uplink.status"),
        "> enabled=no wifi=up mqtt=down reboot_required=no"
    );
    n.saved = SaveMask::NONE;
    for line in [
        "set uplink.wifi.ssid Bench Net",
        "set uplink.wifi.psk not-a-real-psk",
        "set uplink.mqtt.host broker.example",
        "set uplink.mqtt.port 8883",
        "set uplink.mqtt.tls 1",
        "set uplink.mqtt.user node",
        "set uplink.mqtt.password not-a-real-password",
        "set uplink.mqtt.iata AMS",
        "set uplink.enable on",
    ] {
        assert_eq!(n.say(line), "OK - reboot to apply", "{line}");
    }
    assert!(n.saved.contains(SaveMask::UPLINK));
    assert_eq!(n.say("set uplink.mqtt.port 0"), "Error: port range 1-65535");
    assert_eq!(n.say("set uplink.enable"), "Error: value required");
    assert_eq!(n.say("set uplink.enable maybe"), "Error: must be on or off");
    assert_eq!(
        n.say("get uplink.wifi.psk"),
        "unknown config: uplink.wifi.psk"
    );
    assert_eq!(
        n.say("get uplink.status"),
        "> enabled=yes wifi=up mqtt=down reboot_required=yes"
    );
    // Nothing is started before the reboot.
    assert!(n.port().configs.is_empty());

    // The file is ZephCore's, with the enable bit.
    let c = n.stored_creds();
    assert_eq!(c.reserved & 1, 1);
    assert_eq!(cstr_bytes(&c.wifi_ssid), b"Bench Net");
    assert_eq!(cstr_bytes(&c.mqtt_host), b"broker.example");
    assert_eq!(c.mqtt_port, 8883);
    assert_eq!(c.mqtt_tls, 1);

    let n = n.reboot(make());
    let (common, brokers, _) = &n.port().configs[0];
    assert!(common.status_topic.starts_with("meshcore/AMS/"));
    assert_eq!(brokers[0].host_str(), "broker.example");
    assert_eq!(brokers[0].port, 8883);
}

#[test]
fn repeater_uplink_commands_apply_at_the_next_boot() {
    uplink_commands_apply_at_the_next_boot(repeater, false);
}

#[test]
fn room_uplink_commands_apply_at_the_next_boot() {
    uplink_commands_apply_at_the_next_boot(room, true);
}

#[test]
fn extra_broker_commands_pass_through_and_wait_for_the_boot() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(true))));
    let configs = n.port().configs.len();
    assert_eq!(
        n.say("set mqtt1.host second.example"),
        "mqtt1.host=second.example (reboot to apply)"
    );
    assert_eq!(
        n.say("set mqtt1.enable on"),
        "mqtt1.enable=on (reboot to apply)"
    );
    assert_eq!(n.say("get mqtt1.host"), "second.example");
    assert_eq!(n.say("set mqtt9.host x"), "ERR broker limit 2");
    assert_eq!(n.port().configs.len(), configs, "not applied live");
    let n = n.reboot(repeater());
    let (_, brokers, _) = &n.port().configs[0];
    assert!(brokers[1].enabled);
    assert_eq!(brokers[1].host_str(), "second.example");
}

#[test]
fn help_brokers_lists_the_uplink_commands() {
    let mut n = Node::boot(repeater(), store_with(false, None));
    let before = n.rig.console.output.len();
    n.rig.console.push_input(b"help brokers\r");
    n.step(1);
    let out = String::from(&n.rig.console.output_str()[before..]);
    assert!(out.contains("set uplink.enable"), "{out}");
}

#[test]
fn without_an_uplink_the_commands_are_the_roles_as_before() {
    // The same lines on a role without the hook reach the shared CLI unchanged.
    let mut plain = Node::<RepeaterRole<Rd>>::boot_plain(store_with(false, None));
    let mut with = Node::boot(repeater(), store_with(false, None));
    for line in [
        "ver",
        "get name",
        "get repeat",
        "help brokers",
        "get uplink.enable",
    ] {
        let a = plain.say(line);
        let b = with.say(line);
        if line.contains("uplink") || line.contains("brokers") {
            assert_ne!(a, b, "{line}");
        } else {
            assert_eq!(a, b, "{line}");
        }
    }
}

// ---- Received frames ----------------------------------------------------------------------------

fn frames_are_published_while_a_broker_is_up<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
    // No broker up: nothing is queued (ZephCore publishes only while connected).
    n.hear(&FRAME);
    assert!(n.published(TopicKind::Packets).is_empty());

    n.broker_up();
    n.hear(&FRAME);
    let pk = n.published(TopicKind::Packets);
    let p = pk.last().expect("published");
    assert!(
        p.contains(&std::format!("\"raw\":\"{}\"", hex(&FRAME))),
        "{p}"
    );
    assert!(p.contains("\"route\":\"F\""), "{p}");
    assert!(p.contains("\"packet_type\":\"2\""), "{p}");
    assert!(p.contains("\"RSSI\":\"-71\""), "{p}");
    // Stamped with the wall clock of the poll that heard it.
    assert!(
        p.contains("\"timestamp\":\"2027-01-15T08:00:00.000000\""),
        "{p}"
    );

    // Turned off: no more, at once (ZephCore checks the bit on every frame).
    assert_eq!(n.say("set uplink.enable off"), "OK - reboot to apply");
    let before = n.published(TopicKind::Packets).len();
    n.hear(&FRAME);
    assert_eq!(n.published(TopicKind::Packets).len(), before);
}

#[test]
fn repeater_publishes_frames_while_a_broker_is_up() {
    frames_are_published_while_a_broker_is_up(repeater, false);
}

#[test]
fn room_publishes_frames_while_a_broker_is_up() {
    frames_are_published_while_a_broker_is_up(room, true);
}

// ---- Status -------------------------------------------------------------------------------------

#[test]
fn the_repeater_status_follows_disable_fwd() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(true))));
    n.broker_up();
    let st = n.published(TopicKind::Status);
    let s = st.last().expect("status on connect");
    assert!(s.contains("\"repeat\":\"on\""), "{s}");
    assert!(
        s.contains(&std::format!("\"battery_mv\":{BATTERY_MV}")),
        "{s}"
    );
    assert!(s.contains("\"model\":\"Test Board\""), "{s}");
    assert!(s.contains("\"firmware_version\":\"1.19.0.1\""), "{s}");

    assert_eq!(n.d.role().prefs().disable_fwd, 0);
    n.say("set repeat off");
    assert_eq!(n.d.role().prefs().disable_fwd, 1);
    n.broker_up();
    let st = n.published(TopicKind::Status);
    assert!(st.last().unwrap().contains("\"repeat\":\"off\""));
}

#[test]
fn the_room_status_never_repeats() {
    let mut n = Node::boot(room(), store_with(true, Some(&creds(true))));
    n.broker_up();
    let st = n.published(TopicKind::Status);
    let s = st.last().expect("status on connect");
    assert!(s.contains("\"repeat\":\"off\""), "{s}");
    assert!(
        s.contains(&std::format!("\"battery_mv\":{BATTERY_MV}")),
        "{s}"
    );
}

#[test]
fn the_status_timer_wakes_the_role() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(true))));
    n.broker_up();
    let at = n.d.role().hook().next_service_at().expect("deadline");
    let wake = n.d.role().next_deadline(n.t).expect("wake");
    assert!((at.wrapping_sub(n.t) as i32) >= (wake.wrapping_sub(n.t) as i32));
    let before = n.published(TopicKind::Status).len();
    n.step(at);
    assert_eq!(n.published(TopicKind::Status).len(), before + 1);
}

// ---- Tokens and time ----------------------------------------------------------------------------

fn want_token(id: &LocalIdentity, aud: &str, iat: u32) -> Vec<u8> {
    let mut buf = [0u8; TOKEN_MAX];
    let n = write_token(&mut buf, id, aud, iat, iat + TOKEN_TTL_S).expect("fits");
    buf[..n].to_vec()
}

#[test]
fn a_token_request_is_answered_only_from_a_trusted_clock() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(true))));
    n.port_mut().news.token_wanted = 1;
    n.step(1);
    assert_eq!(
        n.port().tokens,
        [(0, None)],
        "the wall clock alone is not trusted"
    );

    // The platform vouches for its retained clock.
    n.d.role_mut().trust_clock(T0_RTC, 1);
    n.port_mut().news.token_wanted = 1;
    n.step(2);
    let id = n.d.role().self_id();
    let want = want_token(id, "mqtt.example", T0_RTC);
    assert_eq!(n.port().tokens[1], (0, Some(want)));
}

fn network_time_sets_the_clock<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
    let t = T0_RTC + 86_400;
    n.port_mut().news.sntp = Some(SntpSample {
        unix_secs: t,
        at_ms: 1,
    });
    n.step(2_001);
    assert_eq!(n.rig.rtc.0, t + 2);
    // It is a trusted reading: a token can be signed with it.
    n.port_mut().news.token_wanted = 1;
    n.step(2_002);
    let id = n.d.role().self_id();
    assert_eq!(
        n.port().tokens.last().unwrap(),
        &(0, Some(want_token(id, "mqtt.example", t + 2)))
    );
}

#[test]
fn repeater_network_time_sets_the_clock() {
    network_time_sets_the_clock(repeater, false);
}

#[test]
fn room_network_time_sets_the_clock() {
    network_time_sets_the_clock(room, true);
}

#[test]
fn a_far_network_time_step_is_not_signed_with() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(true))));
    n.d.role_mut().trust_clock(T0_RTC, 1);
    // The test clock does not run by itself: keep it with the uptime, as the real one is.
    n.rig.rtc.0 = T0_RTC + 2;
    // A reading three days ahead of the trusted clock, with no mesh consensus behind it.
    let t = T0_RTC + 3 * 86_400;
    n.port_mut().news.sntp = Some(SntpSample {
        unix_secs: t,
        at_ms: 2_001,
    });
    n.step(2_001);
    // The wall clock follows it, as ZephCore's does...
    assert_eq!(n.rig.rtc.0, t);
    // ...but a token is still dated from the trusted clock.
    n.port_mut().news.token_wanted = 1;
    n.step(2_002);
    let id = n.d.role().self_id();
    assert_eq!(
        n.port().tokens.last().unwrap(),
        &(0, Some(want_token(id, "mqtt.example", T0_RTC + 2)))
    );
    // A reading within a day of it is.
    let t2 = T0_RTC + 3_600;
    n.port_mut().news.sntp = Some(SntpSample {
        unix_secs: t2,
        at_ms: 3_001,
    });
    n.step(3_001);
    n.port_mut().news.token_wanted = 1;
    n.step(3_002);
    let id = n.d.role().self_id();
    assert_eq!(
        n.port().tokens.last().unwrap(),
        &(0, Some(want_token(id, "mqtt.example", t2)))
    );
}

#[test]
fn a_ca_is_pasted_on_the_local_console() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(true))));
    assert_eq!(n.say("get mqtt.ca"), "(not set)");
    assert_eq!(
        n.say("set mqtt.ca begin"),
        "mqtt.ca: paste the PEM certificate, then an empty line (ESC aborts)"
    );
    // The PEM lines are not commands, even one that looks like one.
    for line in [
        "-----BEGIN CERTIFICATE-----",
        "ver",
        "-----END CERTIFICATE-----",
    ] {
        n.say(line);
    }
    n.saved = SaveMask::NONE;
    let r = n.say("");
    assert!(
        r.starts_with("mqtt.ca=") && r.ends_with("bytes (saved, reboot to apply)"),
        "{r}"
    );
    assert!(n.saved.contains(SaveMask::UPLINK));
    assert_eq!(n.say("get mqtt.ca"), "58 bytes");
    // Applied at the next boot.
    let n = n.reboot(repeater());
    assert_eq!(n.port().ca.as_ref().map(Vec::len), Some(58));
}

#[test]
fn a_disabled_uplink_does_no_work() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(false))));
    n.port_mut().news.token_wanted = 1;
    n.port_mut().slots[0] = SlotState::Up;
    n.hear(&FRAME);
    n.step(n.t + 1);
    assert!(n.port().tokens.is_empty());
    assert!(n.port().published.is_empty());
    assert_eq!(n.d.role().hook().next_service_at(), None);
}

impl Node<RepeaterRole<Rd>> {
    /// A repeater without the hook, as the nRF images build it.
    fn boot_plain(mut store: Store) -> Self {
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(7);
        let mut d = Box::new(Driver::new(RepeaterRole::blank(QueueRadio::new())));
        {
            let mut sys = rig.sys();
            block_on(d.role_mut().boot_in_place(
                &mut store,
                &cfg(),
                &mut sys,
                &mut TestCrypto(XorShiftRng(9)),
            ))
            .expect("boot");
        }
        Self {
            d,
            rig,
            store,
            t: 0,
            saved: SaveMask::NONE,
        }
    }
}

// ---- The console: masked secrets and the CA paste's line ends -----------------------------------

impl<Ro: Role + Persist<Store> + RoleInfo> Node<Ro> {
    /// Types raw bytes on the console, steps once and returns everything the console printed.
    fn type_raw(&mut self, bytes: &[u8]) -> String {
        self.rig.console.output.clear();
        assert_eq!(self.rig.console.push_input(bytes), bytes.len());
        self.step(self.t + 1);
        self.rig.console.output_str().to_string()
    }
}

const CA_PEM: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIU\n-----END CERTIFICATE-----\n";

fn secrets_echo_as_stars<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
    for (line, reply) in [
        (
            "set uplink.wifi.psk hunter2",
            "  -> OK - reboot to apply\r\n",
        ),
        (
            "set uplink.mqtt.password hunter2",
            "  -> OK - reboot to apply\r\n",
        ),
        // Not a key of these roles (ZephCore's reply quotes the line), but still masked as
        // typed.
        ("set mqtt.password hunter2", ""),
        (
            "set mqtt1.password hunter2",
            "  -> mqtt1.password=*** (saved, reboot to apply)\r\n",
        ),
    ] {
        let out = n.type_raw(std::format!("{line}\r").as_bytes());
        let key = line.trim_end_matches("hunter2");
        let (echo, rest) = out.split_once("\r\n").expect("echo line");
        assert_eq!(echo, std::format!("{key}*******"), "{out:?}");
        if !reply.is_empty() {
            assert_eq!(rest, reply, "{line}: {out:?}");
        }
    }
    assert_eq!(cstr_bytes(&n.d.role().hook().creds().wifi_psk), b"hunter2");
    assert_eq!(
        cstr_bytes(&n.d.role().hook().creds().mqtt_password),
        b"hunter2"
    );
}

#[test]
fn repeater_secrets_echo_as_stars() {
    secrets_echo_as_stars(repeater, false);
}

#[test]
fn room_server_secrets_echo_as_stars() {
    secrets_echo_as_stars(room, true);
}

/// The hardware case: CRLF lines, then a lone CR for the closing empty line, then a command.
fn ca_paste_with_crlf_and_a_lone_cr<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
    let typed = std::format!(
        "set mqtt.ca begin\r\n{}\rset uplink.mqtt.password pw2\r\n",
        CA_PEM.replace('\n', "\r\n")
    );
    let out = n.type_raw(typed.as_bytes());
    let n_bytes = CA_PEM.len();
    assert!(
        out.contains(&std::format!(
            "mqtt.ca={n_bytes} bytes (saved, reboot to apply)"
        )),
        "{out:?}"
    );
    // The command after the paste ran as a command, not as part of the CA.
    assert_eq!(n.d.role().hook().ca(), CA_PEM.as_bytes());
    assert_eq!(cstr_bytes(&n.d.role().hook().creds().mqtt_password), b"pw2");
    assert!(!n.d.role().hook().ca_pasting());
    // Each line ending: CR, LF, LFCR and mixed.
    for (i, eol) in ["\r", "\n", "\n\r", "\r\n"].iter().enumerate() {
        let body = CA_PEM.replace('\n', eol);
        let close = if *eol == "\r\n" { "\n" } else { *eol };
        let typed = std::format!("set mqtt.ca begin{eol}{body}{close}get mqtt.ca{eol}");
        let out = n.type_raw(typed.as_bytes());
        assert!(
            out.contains(&std::format!("-> {n_bytes} bytes\r\n")),
            "{i}: {out:?}"
        );
    }
}

#[test]
fn repeater_ca_paste_ends_on_crlf_then_cr() {
    ca_paste_with_crlf_and_a_lone_cr(repeater, false);
}

#[test]
fn room_server_ca_paste_ends_on_crlf_then_cr() {
    ca_paste_with_crlf_and_a_lone_cr(room, true);
}

fn ca_paste_aborts<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
    for abort in [&b"\x1b"[..], b"\x03", b"\rabort\r"] {
        n.saved = SaveMask::NONE;
        let mut typed = b"set mqtt.ca begin\r-----BEGIN CERTIFICATE-----\rMIIB".to_vec();
        typed.extend_from_slice(abort);
        typed.extend_from_slice(b"get mqtt.ca\r");
        let out = n.type_raw(&typed);
        assert!(
            out.contains("-> mqtt.ca paste aborted, CA cleared\r\n"),
            "{abort:?}: {out:?}"
        );
        assert!(out.ends_with("-> (not set)\r\n"), "{abort:?}: {out:?}");
        assert!(!n.d.role().hook().ca_pasting());
        assert!(n.saved.contains(SaveMask::UPLINK));
    }
    // Outside a paste ESC is an ordinary byte.
    let out = n.type_raw(b"\x1b\r");
    assert!(!out.contains("aborted"), "{out:?}");
}

#[test]
fn repeater_ca_paste_aborts() {
    ca_paste_aborts(repeater, false);
}

#[test]
fn room_server_ca_paste_aborts() {
    ca_paste_aborts(room, true);
}

#[test]
fn a_ca_paste_with_junk_is_refused_and_saves_nothing() {
    let mut n = Node::boot(repeater(), store_with(false, Some(&creds(true))));
    let typed = std::format!(
        "set mqtt.ca begin\r{}set uplink.mqtt.password pw3\r\r",
        CA_PEM.replace('\n', "\r")
    );
    let out = n.type_raw(typed.as_bytes());
    assert!(
        out.contains("ERR mqtt.ca: text outside the certificate, CA cleared"),
        "{out:?}"
    );
    assert!(n.d.role().hook().ca().is_empty());
    assert_eq!(n.say("get mqtt.ca"), "(not set)");
}
