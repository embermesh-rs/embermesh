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
    fn boot(role: Ro, store: Store) -> Self {
        Self::boot_built(role, store, BUILD_EPOCH)
    }

    /// Boots firmware built at `build_epoch`.
    fn boot_built(role: Ro, mut store: Store, build_epoch: u32) -> Self {
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(7);
        rig.board.battery_mv = Some(BATTERY_MV);
        let mut d = Box::new(Driver::new(role));
        {
            let mut sys = rig.sys();
            let cfg = BootCfg {
                build_epoch,
                ..cfg()
            };
            block_on(d.role_mut().boot_in_place(
                &mut store,
                &cfg,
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

    // Eco of the low-battery mode stops repeating too, whatever the setting says.
    n.say("set repeat on");
    n.say("set eco on");
    assert_eq!(n.d.role().prefs().disable_fwd, 0);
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
            "set uplink.wifi.psk hunter22",
            "  -> OK - reboot to apply\r\n",
        ),
        (
            "set uplink.mqtt.password hunter22",
            "  -> OK - reboot to apply\r\n",
        ),
        // Not a key of these roles (ZephCore's reply quotes the line), but still masked as
        // typed.
        ("set mqtt.password hunter22", ""),
        (
            "set mqtt1.password hunter22",
            "  -> mqtt1.password=*** (saved, reboot to apply)\r\n",
        ),
    ] {
        let out = n.type_raw(std::format!("{line}\r").as_bytes());
        let key = line.trim_end_matches("hunter22");
        let (echo, rest) = out.split_once("\r\n").expect("echo line");
        assert_eq!(echo, std::format!("{key}********"), "{out:?}");
        if !reply.is_empty() {
            assert_eq!(rest, reply, "{line}: {out:?}");
        }
    }
    assert_eq!(cstr_bytes(&n.d.role().hook().creds().wifi_psk), b"hunter22");
    assert_eq!(
        cstr_bytes(&n.d.role().hook().creds().mqtt_password),
        b"hunter22"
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

// ---- Network time and the admin replay floor ----------------------------------------------------

const YEAR: u32 = 365 * 86_400;

/// A direct login frame with the default admin password from `c` to `rep`, dated `ts`.
fn login_frame(c: &LocalIdentity, rep: &[u8; 32], ts: u32, is_room: bool) -> Vec<u8> {
    use meshcore::consts::{PAYLOAD_TYPE_ANON_REQ, PH_TYPE_SHIFT, ROUTE_TYPE_DIRECT};
    let mut data = ts.to_le_bytes().to_vec();
    if is_room {
        data.extend_from_slice(&[0; 4]); // sync_since
    }
    data.extend_from_slice(b"password\0");
    let secret = c.shared_secret(rep).expect("key");
    let mut ct = [0u8; 200];
    let n = meshcore::crypto::encrypt_then_mac(secret.as_bytes(), &mut ct, &data);
    let mut payload = std::vec![rep[0]];
    payload.extend_from_slice(&c.identity().pub_key);
    payload.extend_from_slice(&ct[..n]);
    let mut p = meshcore::packet::Packet::new();
    p.header = ROUTE_TYPE_DIRECT | (PAYLOAD_TYPE_ANON_REQ << PH_TYPE_SHIFT);
    p.payload[..payload.len()].copy_from_slice(&payload);
    p.payload_len = payload.len() as u8;
    let mut buf = [0u8; 255];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

/// Whether an admin login from `c` dated `ts` is answered.
fn admin_gets_in<Ro: WithUplink>(
    n: &mut Node<Ro>,
    c: &LocalIdentity,
    ts: u32,
    is_room: bool,
) -> bool {
    let rep = n.d.role().self_id().identity().pub_key;
    n.d.role_mut().radio().tx_log.clear();
    n.hear(&login_frame(c, &rep, ts, is_room));
    for _ in 0..600 {
        n.step(n.t + 1);
    }
    n.d.role_mut()
        .radio()
        .tx_log
        .iter()
        .any(|f| (f[0] >> 2) & 0x0F == meshcore::consts::PAYLOAD_TYPE_RESPONSE)
}

/// The time server answers `secs`.
fn sntp<Ro: WithUplink>(n: &mut Node<Ro>, secs: u32) {
    let at_ms = n.t + 1;
    n.port_mut().news.sntp = Some(SntpSample {
        unix_secs: secs,
        at_ms,
    });
    n.step(at_ms);
}

fn a_far_network_time_does_not_lock_the_admins_out<Ro: WithUplink>(
    make: fn() -> Ro,
    is_room: bool,
) {
    let known = LocalIdentity::from_seed(&[1; 32]);
    let fresh = LocalIdentity::from_seed(&[2; 32]);
    // Past the token window, and inside it (where only the day rule stops it).
    for far in [15 * YEAR, YEAR, 2 * 86_400] {
        let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
        set_by_hand(&mut n, T0_RTC);
        assert!(admin_gets_in(&mut n, &known, T0_RTC + 1, is_room));
        sntp(&mut n, T0_RTC + far);
        assert_eq!(n.rig.rtc.0, T0_RTC + far, "the clock itself follows it");
        assert!(admin_gets_in(&mut n, &known, T0_RTC + 60, is_room), "{far}");
        assert!(admin_gets_in(&mut n, &fresh, T0_RTC + 60, is_room), "{far}");
        // The floor is still there: a login from two hours before is refused.
        let old = LocalIdentity::from_seed(&[3; 32]);
        assert!(!admin_gets_in(&mut n, &old, T0_RTC - 7_200, is_room));
        // A good answer within a day of the floor still raises it.
        sntp(&mut n, T0_RTC + 80_000);
        assert!(!admin_gets_in(&mut n, &old, T0_RTC + 70_000, is_room));
        assert!(admin_gets_in(&mut n, &old, T0_RTC + 80_000, is_room));
    }
}

#[test]
fn a_far_network_time_does_not_lock_the_repeater_admins_out() {
    a_far_network_time_does_not_lock_the_admins_out(repeater, false);
}

#[test]
fn a_far_network_time_does_not_lock_the_room_admins_out() {
    a_far_network_time_does_not_lock_the_admins_out(room, true);
}

/// Sets the clock on the local console, which confirms the floor at `secs`.
fn set_by_hand<Ro: WithUplink>(n: &mut Node<Ro>, secs: u32) {
    let out = n.say(&std::format!("time {secs}"));
    assert!(out.starts_with("OK - clock"), "{out:?}");
}

/// Whether the replay floor stands at `now`: a login recorded two hours before it is refused, and
/// one dated `now` is answered. Each call signs in with a new key (`seed`), so no mark of its own
/// decides.
fn floor_is_at<Ro: WithUplink>(n: &mut Node<Ro>, seed: u8, now: u32, is_room: bool) -> bool {
    let key = LocalIdentity::from_seed(&[seed; 32]);
    // The wall clock caps the floor, and `ManualRtc` steps back where the real clock slews: it
    // would hide an anchor left too high. Far ahead, it leaves the anchor alone to decide.
    let shown = core::mem::replace(&mut n.rig.rtc.0, now + 2 * YEAR);
    let at = !admin_gets_in(n, &key, now - 7_200, is_room) && admin_gets_in(n, &key, now, is_room);
    n.rig.rtc.0 = shown;
    at
}

fn the_answer_after_an_unconfirmed_first_one_replaces_it<Ro: WithUplink>(
    make: fn() -> Ro,
    is_room: bool,
) {
    let a = LocalIdentity::from_seed(&[1; 32]);
    // Without a trusted clock the floor has nothing to measure the first answer by. It takes one
    // a year ahead, one further ahead than the node would sign with, and one in the past.
    for (first, locked) in [
        (T0_RTC + YEAR, true),
        (T0_RTC + 15 * YEAR, true),
        (T0_RTC - YEAR / 2, false),
    ] {
        let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
        sntp(&mut n, first);
        assert!(n.port().time_wanted, "nothing confirms it");
        assert_eq!(!admin_gets_in(&mut n, &a, T0_RTC, is_room), locked);
        // The next answer is right: the floor goes there, down or up.
        sntp(&mut n, T0_RTC + 30);
        assert!(floor_is_at(&mut n, 2, T0_RTC + 30, is_room), "{first}");
        assert!(n.port().time_wanted, "one more has to confirm it");
        sntp(&mut n, T0_RTC + 90);
        assert!(!n.port().time_wanted);
        // Confirmed, it holds against one wrong answer.
        sntp(&mut n, first);
        sntp(&mut n, T0_RTC + 120);
        assert!(!n.port().time_wanted);
        assert!(floor_is_at(&mut n, 3, T0_RTC + 120, is_room), "{first}");
    }
}

#[test]
fn the_answer_after_an_unconfirmed_first_one_replaces_it_on_the_repeater() {
    the_answer_after_an_unconfirmed_first_one_replaces_it(repeater, false);
}

#[test]
fn the_answer_after_an_unconfirmed_first_one_replaces_it_on_the_room() {
    the_answer_after_an_unconfirmed_first_one_replaces_it(room, true);
}

fn the_first_answer_replaces_a_clock_restored_at_boot<Ro: WithUplink>(
    make: fn() -> Ro,
    is_room: bool,
) {
    // Off for two days or a year, or the clock was wrong before: a year ahead.
    for restored in [T0_RTC - 2 * 86_400, T0_RTC - YEAR, T0_RTC + YEAR] {
        // At rest, and in the middle of a backward slew (the time shown is an hour ahead).
        for lead in [0, 3_600] {
            let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
            n.rig.rtc.0 = restored + lead;
            match lead {
                0 => n.d.role_mut().trust_clock(restored, 1),
                _ => {
                    let role = n.d.role_mut();
                    role.trust_clock_slewing(restored + lead, restored, 1);
                }
            }
            // Until an answer comes, the floor is the restored time.
            assert!(floor_is_at(&mut n, 1, restored, is_room), "{restored}");
            sntp(&mut n, T0_RTC);
            assert!(floor_is_at(&mut n, 2, T0_RTC, is_room), "{restored}");
            assert!(n.port().time_wanted, "one more has to confirm it");
            sntp(&mut n, T0_RTC + 30);
            assert!(!n.port().time_wanted);
            assert!(floor_is_at(&mut n, 3, T0_RTC + 30, is_room), "{restored}");
        }
    }
}

#[test]
fn the_first_answer_replaces_a_clock_restored_at_boot_on_the_repeater() {
    the_first_answer_replaces_a_clock_restored_at_boot(repeater, false);
}

#[test]
fn the_first_answer_replaces_a_clock_restored_at_boot_on_the_room() {
    the_first_answer_replaces_a_clock_restored_at_boot(room, true);
}

fn one_wrong_answer_does_not_move_a_confirmed_floor<Ro: WithUplink>(
    make: fn() -> Ro,
    is_room: bool,
) {
    for wrong in [T0_RTC - YEAR / 2, T0_RTC - 2 * 86_400, T0_RTC + YEAR] {
        let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
        set_by_hand(&mut n, T0_RTC);
        sntp(&mut n, wrong);
        assert!(n.port().time_wanted, "asked again soon");
        // The right answer that follows ends the asking, and the floor is where it was.
        sntp(&mut n, T0_RTC + 30);
        assert!(!n.port().time_wanted);
        assert!(floor_is_at(&mut n, 1, T0_RTC + 30, is_room), "{wrong}");
    }
}

#[test]
fn one_wrong_answer_does_not_move_a_confirmed_floor_on_the_repeater() {
    one_wrong_answer_does_not_move_a_confirmed_floor(repeater, false);
}

#[test]
fn one_wrong_answer_does_not_move_a_confirmed_floor_on_the_room() {
    one_wrong_answer_does_not_move_a_confirmed_floor(room, true);
}

fn two_answers_that_agree_settle_it<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    let boot = |floor: u32| {
        let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
        set_by_hand(&mut n, floor);
        n
    };
    // The floor is a year too high: the second right answer lowers it.
    let mut n = boot(T0_RTC + YEAR);
    sntp(&mut n, T0_RTC);
    assert!(n.port().time_wanted);
    sntp(&mut n, T0_RTC + 30);
    assert!(!n.port().time_wanted);
    assert!(floor_is_at(&mut n, 1, T0_RTC + 30, is_room));
    // Two that agree on a time far ahead end the asking, but raise nothing.
    let mut n = boot(T0_RTC);
    sntp(&mut n, T0_RTC + YEAR);
    assert!(n.port().time_wanted);
    sntp(&mut n, T0_RTC + YEAR + 30);
    assert!(!n.port().time_wanted);
    assert!(floor_is_at(&mut n, 1, T0_RTC + 60, is_room));
    // A time set on the console clears what the answers left open: the next far one is the
    // first again.
    let mut n = boot(T0_RTC + YEAR);
    sntp(&mut n, T0_RTC);
    set_by_hand(&mut n, T0_RTC + YEAR + 60);
    sntp(&mut n, T0_RTC + 30);
    assert!(n.port().time_wanted);
    assert!(floor_is_at(&mut n, 1, T0_RTC + YEAR + 60, is_room));
}

#[test]
fn two_answers_that_agree_settle_it_on_the_repeater() {
    two_answers_that_agree_settle_it(repeater, false);
}

#[test]
fn two_answers_that_agree_settle_it_on_the_room() {
    two_answers_that_agree_settle_it(room, true);
}

fn answers_that_never_agree_are_asked_for_eight_times<Ro: WithUplink>(
    make: fn() -> Ro,
    is_room: bool,
) {
    for trusted in [false, true] {
        let mut n = Node::boot(make(), store_with(is_room, Some(&creds(true))));
        if trusted {
            set_by_hand(&mut n, T0_RTC);
        }
        // Two rounds: the next address lease brings an answer again, and a new round.
        for i in 1..=16 {
            sntp(&mut n, T0_RTC + i * YEAR);
            assert_eq!(n.port().time_wanted, i % 8 != 0, "{trusted} {i}");
        }
        sntp(&mut n, T0_RTC + 30);
        sntp(&mut n, T0_RTC + 60);
        assert!(!n.port().time_wanted);
        assert!(floor_is_at(&mut n, 1, T0_RTC + 60, is_room), "{trusted}");
    }
}

#[test]
fn answers_that_never_agree_are_asked_for_eight_times_on_the_repeater() {
    answers_that_never_agree_are_asked_for_eight_times(repeater, false);
}

#[test]
fn answers_that_never_agree_are_asked_for_eight_times_on_the_room() {
    answers_that_never_agree_are_asked_for_eight_times(room, true);
}

/// A direct advert from `id` dated `ts`.
fn advert_frame(id: &LocalIdentity, ts: u32) -> Vec<u8> {
    use meshcore::consts::{PAYLOAD_TYPE_ADVERT, PH_TYPE_SHIFT, ROUTE_TYPE_DIRECT};
    let mut body = id.identity().pub_key.to_vec();
    body.extend_from_slice(&ts.to_le_bytes());
    let mut signed = body.clone();
    let app = [0x81u8, b'P'];
    signed.extend_from_slice(&app);
    let mut f = std::vec![
        ROUTE_TYPE_DIRECT | (PAYLOAD_TYPE_ADVERT << PH_TYPE_SHIFT),
        0
    ];
    f.extend_from_slice(&body);
    f.extend_from_slice(&id.sign(&signed));
    f.extend_from_slice(&app);
    f
}

fn network_time_makes_a_floor_on_old_firmware<Ro: WithUplink>(make: fn() -> Ro, is_room: bool) {
    // Built three years ago: nothing is signed any more, but the floor still protects.
    let boot = || {
        let store = store_with(is_room, Some(&creds(true)));
        Node::boot_built(make(), store, T0_RTC - 3 * YEAR)
    };
    // The first answer on a node without a trusted clock.
    let mut n = boot();
    sntp(&mut n, T0_RTC);
    assert!(floor_is_at(&mut n, 1, T0_RTC, is_room));
    n.port_mut().news.token_wanted = 1;
    n.step(n.t + 1);
    assert_eq!(n.port().tokens.last(), Some(&(0, None)), "not signed with");
    // A floor that is too low: by less than a day, one answer raises it.
    let mut n = boot();
    set_by_hand(&mut n, T0_RTC - 80_000);
    sntp(&mut n, T0_RTC);
    assert!(floor_is_at(&mut n, 1, T0_RTC, is_room));
    // By more, one answer that the mesh agrees with: six neighbours, heard for over an hour.
    let mut n = boot();
    set_by_hand(&mut n, T0_RTC - YEAR);
    for up in [10, 4_000] {
        n.step(up * 1_000);
        for seed in 40..46 {
            n.hear(&advert_frame(
                &LocalIdentity::from_seed(&[seed; 32]),
                T0_RTC + up,
            ));
        }
    }
    sntp(&mut n, T0_RTC + 4_000);
    assert!(!n.port().time_wanted);
    assert!(floor_is_at(&mut n, 1, T0_RTC + 4_000, is_room));
}

#[test]
fn network_time_makes_a_floor_on_an_old_repeater() {
    network_time_makes_a_floor_on_old_firmware(repeater, false);
}

#[test]
fn network_time_makes_a_floor_on_an_old_room() {
    network_time_makes_a_floor_on_old_firmware(room, true);
}
