//! The network side of the observer role: shared state between the role and the network
//! tasks, the MQTT session loop and its helpers. Chip independent; the firmware supplies
//! the [`session::Connector`].
//!
//! [`UplinkShared`] is static memory only: the configuration, the CA and the news sit behind
//! a critical-section mutex, the publish queue is a fixed [`Channel`], and the link flags are
//! atomics. The role reaches it through [`StaticUplink`]; the network tasks call it directly.

pub mod backoff;
pub mod mqtt;
pub mod session;
pub mod sntp;
pub mod ws;

use core::cell::RefCell;
use core::fmt;
use core::future::poll_fn;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::task::Poll;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::channel::Channel;
use embassy_sync::pubsub::{PubSubChannel, Subscriber};
use embassy_sync::waitqueue::MultiWakerRegistration;
use embermesh::role::MeshEvent;
use embermesh::uplink::legacy::{UplinkNews, UplinkPort};
use embermesh::uplink::{
    Auth, BrokerCfg, CA_MAX, LinkState, MAX_BROKERS, ObserverCreds, PUB_PAYLOAD_MAX, Reconnect,
    SlotState, SntpSample, TARGETS_ALL, TOKEN_MAX, TopicKind, UplinkCommon, UplinkConfig,
    broker0_from_creds,
};
use heapless::{String as HString, Vec as HVec};

use crate::Cs;
use crate::signals::MESH;

pub use backoff::Backoff;
pub use session::{Connector, MqttBufs, NetError, Service, SplitStream, Wire, uplink_run};

/// Messages the publish queue holds.
pub const PUB_QUEUE_LEN: usize = 8;

/// The mesh event raised when the uplink has news (a broker session came up, or a time
/// reading arrived). The observer role defines the same role-private bit as its
/// `UPLINK_EVENT`.
pub const UPLINK_EVENT: MeshEvent = MeshEvent::role(0);

/// Tasks that can wait in [`UplinkShared::changed`] at once without waking each other.
const CHANGE_WAITERS: usize = 4;

/// One queued MQTT message.
#[derive(Clone, Debug)]
pub struct PubMsg {
    /// The slots it goes to, one bit per slot ([`TARGETS_ALL`] for every slot).
    pub targets: u8,
    /// The topic it goes to.
    pub topic: TopicKind,
    /// Bytes of `payload` in use.
    pub len: u16,
    /// The payload bytes.
    pub payload: [u8; PUB_PAYLOAD_MAX],
}

impl PubMsg {
    /// An empty message to the packets topic.
    pub const EMPTY: Self = Self {
        targets: TARGETS_ALL,
        topic: TopicKind::Packets,
        len: 0,
        payload: [0; PUB_PAYLOAD_MAX],
    };

    /// The payload bytes in use (never more than [`PUB_PAYLOAD_MAX`]).
    pub fn bytes(&self) -> &[u8] {
        let n = usize::from(self.len).min(PUB_PAYLOAD_MAX);
        &self.payload[..n]
    }
}

/// The parts guarded by the mutex.
struct Inner {
    cfg: UplinkConfig,
    cfg_gen: u32,
    wifi_gen: u32,
    ca: HVec<u8, CA_MAX>,
    news_connected: bool,
    news_mask: u8,
    slots: [SlotState; MAX_BROKERS],
    news_sntp: Option<SntpSample>,
    waiters: MultiWakerRegistration<CHANGE_WAITERS>,
}

/// State shared between the role (through [`StaticUplink`]) and the network tasks.
pub struct UplinkShared {
    inner: Mutex<Cs, RefCell<Inner>>,
    queue: Channel<Cs, PubMsg, PUB_QUEUE_LEN>,
    /// The fan-out queue: one subscriber per slot, each with its own read position.
    bus: PubSubChannel<Cs, PubMsg, PUB_QUEUE_LEN, MAX_BROKERS, 1>,
    dropped: [AtomicU32; MAX_BROKERS],
    wifi_ready: AtomicBool,
    mqtt_up: AtomicBool,
}

/// A slot's reader of the fan-out queue.
pub type Sub<'a> = Subscriber<'a, Cs, PubMsg, PUB_QUEUE_LEN, MAX_BROKERS, 1>;

/// The one instance of [`UplinkShared`].
pub static UPLINK: UplinkShared = UplinkShared::new();

/// Copies `src` into `dst` field by field, in place, so no stray copy of the secrets is
/// left on the stack.
fn copy_config(dst: &mut UplinkConfig, src: &UplinkConfig) {
    copy_creds(&mut dst.creds, &src.creds);
    copy_str(&mut dst.packets_topic, &src.packets_topic);
    copy_str(&mut dst.status_topic, &src.status_topic);
    copy_str(&mut dst.client_id, &src.client_id);
}

fn copy_creds(d: &mut ObserverCreds, s: &ObserverCreds) {
    d.wifi_ssid = s.wifi_ssid;
    d.wifi_psk = s.wifi_psk;
    d.mqtt_host = s.mqtt_host;
    d.mqtt_port = s.mqtt_port;
    d.mqtt_tls = s.mqtt_tls;
    d.mqtt_user = s.mqtt_user;
    d.mqtt_password = s.mqtt_password;
    d.mqtt_iata = s.mqtt_iata;
    d.reserved = s.reserved;
    d.lat_e6 = s.lat_e6;
    d.lon_e6 = s.lon_e6;
}

fn copy_str<const N: usize>(d: &mut HString<N>, s: &HString<N>) {
    d.clear();
    // Same capacity, so it always fits.
    let _ = d.push_str(s);
}

/// The next generation number: never 0, which means "never configured".
const fn bump(g: u32) -> u32 {
    match g.wrapping_add(1) {
        0 => 1,
        n => n,
    }
}

impl UplinkShared {
    /// An empty, never configured state.
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(RefCell::new(Inner {
                cfg: UplinkConfig {
                    creds: ObserverCreds::BLANK,
                    packets_topic: HString::new(),
                    status_topic: HString::new(),
                    client_id: HString::new(),
                },
                cfg_gen: 0,
                wifi_gen: 0,
                ca: HVec::new(),
                news_connected: false,
                news_mask: 0,
                slots: [SlotState::Disabled; MAX_BROKERS],
                news_sntp: None,
                waiters: MultiWakerRegistration::new(),
            })),
            queue: Channel::new(),
            bus: PubSubChannel::new(),
            dropped: [const { AtomicU32::new(0) }; MAX_BROKERS],
            wifi_ready: AtomicBool::new(false),
            mqtt_up: AtomicBool::new(false),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        self.inner.lock(|c| f(&mut c.borrow_mut()))
    }

    /// Copies the shared settings and the settings of `slot` and returns the slot's
    /// generation (0 means never configured). Only slot 0 exists for now: it is the
    /// observer's broker (credentials as stored, no extras); other slots read as never
    /// configured and untouched.
    pub fn snapshot(&self, slot: usize, common: &mut UplinkCommon, cfg: &mut BrokerCfg) -> u32 {
        if slot != 0 {
            return 0;
        }
        self.with(|s| {
            common.wifi_ssid = s.cfg.creds.wifi_ssid;
            common.wifi_psk = s.cfg.creds.wifi_psk;
            copy_str(&mut common.packets_topic, &s.cfg.packets_topic);
            copy_str(&mut common.status_topic, &s.cfg.status_topic);
            copy_str(&mut common.client_id, &s.cfg.client_id);
            common.key_user.clear();
            let mut ext = BrokerCfg::BLANK;
            ext.enabled = true;
            ext.auth = Auth::Password;
            let b = broker0_from_creds(&s.cfg.creds, &ext);
            cfg.clone_from(&b);
            s.cfg_gen
        })
    }

    /// Copies the current single-broker configuration into `out` and returns its
    /// generation (0 means never configured).
    pub fn snapshot_legacy(&self, out: &mut UplinkConfig) -> u32 {
        self.with(|s| {
            copy_config(out, &s.cfg);
            s.cfg_gen
        })
    }

    /// The configuration generation (0 means never configured). It changes on every
    /// configuration that asks for a reconnect.
    pub fn cfg_gen(&self) -> u32 {
        self.with(|s| s.cfg_gen)
    }

    /// The WiFi generation; it changes when WiFi must reconnect.
    pub fn wifi_gen(&self) -> u32 {
        self.with(|s| s.wifi_gen)
    }

    /// Completes when the configuration generation changes after the call. Up to four
    /// tasks may wait at once.
    pub async fn changed(&self) {
        let start = self.cfg_gen();
        poll_fn(|cx| {
            self.with(|s| {
                if s.cfg_gen != start {
                    Poll::Ready(())
                } else {
                    s.waiters.register(cx.waker());
                    Poll::Pending
                }
            })
        })
        .await;
    }

    /// Calls `f` with the stored CA (empty if none).
    pub fn ca(&self, f: &mut dyn FnMut(&[u8])) {
        self.with(|s| f(&s.ca));
    }

    /// The reader of the fan-out queue for `slot`. It sees the messages published to
    /// [`bus_publish`](Self::bus_publish) after this call.
    ///
    /// # Panics
    ///
    /// If `slot` is out of range or more than [`MAX_BROKERS`] readers are alive: a slot takes
    /// its reader once.
    pub fn subscriber(&self, slot: usize) -> Sub<'_> {
        assert!(slot < MAX_BROKERS, "slot out of range");
        self.bus.subscriber().expect("one fan-out reader per slot")
    }

    /// Queues a message for the slots in `targets` on the fan-out queue; never blocks. A
    /// reader that is full loses its oldest message (see [`dropped`](Self::dropped)).
    /// `false` only if the payload is over [`PUB_PAYLOAD_MAX`].
    pub fn bus_publish(&self, targets: u8, topic: TopicKind, payload: &[u8]) -> bool {
        let Ok(len) = u16::try_from(payload.len()) else {
            return false;
        };
        if payload.len() > PUB_PAYLOAD_MAX {
            return false;
        }
        let mut m = PubMsg {
            targets,
            topic,
            len,
            payload: [0; PUB_PAYLOAD_MAX],
        };
        m.payload[..payload.len()].copy_from_slice(payload);
        self.bus.immediate_publisher().publish_immediate(m);
        true
    }

    /// Asks the role for a token for `slot` and waits for the answer, at most 5 s. `None` if
    /// the role refused (no trusted clock, no IATA code) or did not answer. Not wired to the
    /// role yet: always `None`.
    pub async fn token(&self, slot: usize, out: &mut [u8; TOKEN_MAX]) -> Option<usize> {
        let _ = (slot, out);
        None
    }

    /// Records the state of `slot`. [`SlotState::Up`] also records connected news for the slot
    /// and wakes the role with [`UPLINK_EVENT`]. A slot out of range is ignored.
    pub fn set_slot(&self, slot: usize, state: SlotState) {
        if slot >= MAX_BROKERS {
            return;
        }
        self.with(|s| {
            s.slots[slot] = state;
            if state == SlotState::Up {
                s.news_mask |= 1 << slot;
            }
        });
        if state == SlotState::Up {
            MESH.raise(UPLINK_EVENT);
        }
    }

    /// The recorded state of `slot` ([`SlotState::Disabled`] out of range).
    pub fn slot_state(&self, slot: usize) -> SlotState {
        self.with(|s| s.slots.get(slot).copied().unwrap_or_default())
    }

    /// How many messages `slot` lost because it fell behind.
    pub fn dropped(&self, slot: usize) -> u32 {
        self.dropped
            .get(slot)
            .map_or(0, |d| d.load(Ordering::Relaxed))
    }

    /// Waits for the next queued message.
    pub async fn next_publish(&self) -> PubMsg {
        self.queue.receive().await
    }

    /// The next queued message, if there is one.
    pub fn try_next_publish(&self) -> Option<PubMsg> {
        self.queue.try_receive().ok()
    }

    /// Records whether WiFi is up.
    pub fn set_wifi_ready(&self, up: bool) {
        self.wifi_ready.store(up, Ordering::Release);
    }

    /// Records whether the MQTT session is up; going up also records connected news and
    /// wakes the role with [`UPLINK_EVENT`].
    pub fn set_mqtt_up(&self, up: bool) {
        self.mqtt_up.store(up, Ordering::Release);
        if up {
            self.with(|s| s.news_connected = true);
            MESH.raise(UPLINK_EVENT);
        }
    }

    /// Records a time reading and wakes the role with [`UPLINK_EVENT`]. A newer reading
    /// replaces one the role has not taken yet.
    pub fn post_sntp(&self, sample: SntpSample) {
        self.with(|s| s.news_sntp = Some(sample));
        MESH.raise(UPLINK_EVENT);
    }

    fn configure(&self, cfg: &UplinkConfig, reconnect: Reconnect) {
        self.with(|s| {
            copy_config(&mut s.cfg, cfg);
            let bump_cfg = s.cfg_gen == 0 || reconnect != Reconnect::None;
            if reconnect == Reconnect::Wifi {
                s.wifi_gen = bump(s.wifi_gen);
            }
            if bump_cfg {
                s.cfg_gen = bump(s.cfg_gen);
                s.waiters.wake();
            }
        });
    }

    fn set_ca(&self, pem: &[u8]) {
        self.with(|s| {
            s.ca.clear();
            if s.ca.extend_from_slice(pem).is_err() {
                ::log::warn!("uplink: CA of {} bytes over the limit, ignored", pem.len());
            }
        });
    }

    fn publish(&self, topic: TopicKind, payload: &[u8]) -> bool {
        let Ok(len) = u16::try_from(payload.len()) else {
            return false;
        };
        if payload.len() > PUB_PAYLOAD_MAX {
            return false;
        }
        let mut m = PubMsg {
            targets: TARGETS_ALL,
            topic,
            len,
            payload: [0; PUB_PAYLOAD_MAX],
        };
        m.payload[..payload.len()].copy_from_slice(payload);
        self.queue.try_send(m).is_ok()
    }

    fn link(&self) -> LinkState {
        LinkState {
            wifi_ready: self.wifi_ready.load(Ordering::Acquire),
            mqtt_connected: self.mqtt_up.load(Ordering::Acquire),
        }
    }

    fn take_news(&self) -> UplinkNews {
        self.with(|s| UplinkNews {
            connected: core::mem::take(&mut s.news_connected),
            sntp: s.news_sntp.take(),
        })
    }
}

impl Default for UplinkShared {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for UplinkShared {
    /// Shows the generations, link flags and queue fill; never the configuration.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (cfg_gen, wifi_gen) = self.with(|s| (s.cfg_gen, s.wifi_gen));
        f.debug_struct("UplinkShared")
            .field("cfg_gen", &cfg_gen)
            .field("wifi_gen", &wifi_gen)
            .field("link", &self.link())
            .field("queued", &self.queue.len())
            .finish()
    }
}

/// The [`UplinkPort`] over [`UPLINK`].
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticUplink;

impl UplinkPort for StaticUplink {
    /// Stores the configuration. [`Reconnect::Mqtt`] moves the configuration generation (the
    /// session reconnects); [`Reconnect::Wifi`] also moves the WiFi generation;
    /// [`Reconnect::None`] leaves both, except that the very first configuration always
    /// counts as a change.
    fn configure(&mut self, cfg: &UplinkConfig, reconnect: Reconnect) {
        UPLINK.configure(cfg, reconnect);
    }

    /// Stores the CA for the next connect. A CA over [`CA_MAX`] bytes clears it.
    fn set_ca(&mut self, pem: &[u8]) {
        UPLINK.set_ca(pem);
    }

    /// Queues the message; `false` if the queue is full or the payload is over
    /// [`PUB_PAYLOAD_MAX`]. Messages wait in the queue while the broker is down and go out
    /// after the next connect.
    fn publish(&mut self, topic: TopicKind, payload: &[u8]) -> bool {
        UPLINK.publish(topic, payload)
    }

    fn link(&self) -> LinkState {
        UPLINK.link()
    }

    fn take_news(&mut self) -> UplinkNews {
        UPLINK.take_news()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signals::CLOCK_LOCK;
    use core::pin::pin;
    use core::task::{Context, Waker};

    pub(crate) fn config(host: &str, user: &str, password: &str) -> UplinkConfig {
        let mut creds = ObserverCreds::defaults();
        creds.mqtt_host[..host.len()].copy_from_slice(host.as_bytes());
        creds.mqtt_user[..user.len()].copy_from_slice(user.as_bytes());
        creds.mqtt_password[..password.len()].copy_from_slice(password.as_bytes());
        creds.wifi_ssid[..3].copy_from_slice(b"lab");
        let mut cfg = UplinkConfig {
            creds,
            packets_topic: HString::new(),
            status_topic: HString::new(),
            client_id: HString::new(),
        };
        let _ = cfg.packets_topic.push_str("meshcore/XXX/AB/packets");
        let _ = cfg.status_topic.push_str("meshcore/XXX/AB/status");
        let _ = cfg.client_id.push_str("Observer-AB");
        cfg
    }

    #[test]
    fn configure_generations() {
        let u = UplinkShared::new();
        let mut out = config("", "", "");
        assert_eq!(u.snapshot_legacy(&mut out), 0);
        assert_eq!(u.wifi_gen(), 0);
        // The first configuration counts even without a reconnect.
        u.configure(&config("h1", "", ""), Reconnect::None);
        assert_eq!(u.snapshot_legacy(&mut out), 1);
        assert_eq!(ObserverCreds::field_str(&out.creds.mqtt_host), "h1");
        // None: stored, no new generation.
        u.configure(&config("h2", "", ""), Reconnect::None);
        assert_eq!(u.snapshot_legacy(&mut out), 1);
        assert_eq!(ObserverCreds::field_str(&out.creds.mqtt_host), "h2");
        u.configure(&config("h3", "", ""), Reconnect::Mqtt);
        assert_eq!((u.cfg_gen(), u.wifi_gen()), (2, 0));
        u.configure(&config("h3", "", ""), Reconnect::Wifi);
        assert_eq!((u.cfg_gen(), u.wifi_gen()), (3, 1));
        assert_eq!(out.status_topic.as_str(), "meshcore/XXX/AB/status");
    }

    #[test]
    fn generation_skips_zero_on_wrap() {
        assert_eq!(bump(u32::MAX), 1);
        assert_eq!(bump(0), 1);
        assert_eq!(bump(7), 8);
    }

    #[test]
    fn changed_wakes_every_waiter_on_reconnect_only() {
        let u = UplinkShared::new();
        u.configure(&config("h", "", ""), Reconnect::None);
        let mut a = pin!(u.changed());
        let mut b = pin!(u.changed());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(a.as_mut().poll(&mut cx).is_pending());
        assert!(b.as_mut().poll(&mut cx).is_pending());
        u.configure(&config("h", "", ""), Reconnect::None);
        assert!(a.as_mut().poll(&mut cx).is_pending());
        u.configure(&config("h", "", ""), Reconnect::Mqtt);
        assert!(a.as_mut().poll(&mut cx).is_ready());
        assert!(b.as_mut().poll(&mut cx).is_ready());
    }

    #[test]
    fn queue_holds_eight_and_drops_the_rest() {
        let u = UplinkShared::new();
        for i in 0..PUB_QUEUE_LEN {
            assert!(u.publish(TopicKind::Packets, &[i as u8; 3]));
        }
        assert!(!u.publish(TopicKind::Status, b"x"));
        for i in 0..PUB_QUEUE_LEN {
            let m = u.try_next_publish().expect("queued");
            assert_eq!(m.bytes(), &[i as u8; 3]);
            assert_eq!(m.topic, TopicKind::Packets);
        }
        assert!(u.try_next_publish().is_none());
        // Size limits: exactly the maximum fits, one more is dropped; empty is allowed.
        assert!(u.publish(TopicKind::Status, &[1; PUB_PAYLOAD_MAX]));
        assert!(!u.publish(TopicKind::Status, &[1; PUB_PAYLOAD_MAX + 1]));
        assert!(u.publish(TopicKind::Status, &[]));
        assert_eq!(
            u.try_next_publish().expect("queued").bytes().len(),
            PUB_PAYLOAD_MAX
        );
        let m = u.try_next_publish().expect("queued");
        assert_eq!((m.topic, m.bytes()), (TopicKind::Status, &[][..]));
        // A corrupt length never reads past the buffer.
        let bad = PubMsg {
            len: u16::MAX,
            ..PubMsg::EMPTY
        };
        assert_eq!(bad.bytes().len(), PUB_PAYLOAD_MAX);
    }

    #[test]
    fn next_publish_waits_for_a_message() {
        let u = UplinkShared::new();
        let mut cx = Context::from_waker(Waker::noop());
        let mut f = pin!(u.next_publish());
        assert!(f.as_mut().poll(&mut cx).is_pending());
        assert!(u.publish(TopicKind::Packets, b"p"));
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(m) => assert_eq!(m.bytes(), b"p"),
            Poll::Pending => panic!("message not delivered"),
        }
    }

    #[test]
    fn ca_store_and_limit() {
        let u = UplinkShared::new();
        let mut seen = std::vec::Vec::new();
        u.ca(&mut |c| seen = c.to_vec());
        assert!(seen.is_empty());
        u.set_ca(b"PEM");
        u.ca(&mut |c| seen = c.to_vec());
        assert_eq!(seen, b"PEM");
        u.set_ca(&[b'x'; CA_MAX]);
        u.ca(&mut |c| seen = c.to_vec());
        assert_eq!(seen.len(), CA_MAX);
        u.set_ca(&[b'x'; CA_MAX + 1]);
        u.ca(&mut |c| seen = c.to_vec());
        assert!(seen.is_empty());
        u.set_ca(b"");
        u.ca(&mut |c| seen = c.to_vec());
        assert!(seen.is_empty());
    }

    #[test]
    fn link_news_and_wakeups() {
        // MESH is global; the tests that look at it hold the clock lock.
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let u = UplinkShared::new();
        assert_eq!(u.link(), LinkState::default());
        assert_eq!(u.take_news(), UplinkNews::default());
        u.set_wifi_ready(true);
        assert!(u.link().wifi_ready && !u.link().mqtt_connected);
        MESH.take();
        u.set_mqtt_up(true);
        assert!(MESH.take().contains(UPLINK_EVENT));
        assert!(u.link().mqtt_connected);
        u.set_mqtt_up(false);
        assert!(!MESH.take().contains(UPLINK_EVENT));
        assert!(!u.link().mqtt_connected);
        let s1 = SntpSample {
            unix_secs: 1,
            at_ms: 2,
        };
        let s2 = SntpSample {
            unix_secs: 3,
            at_ms: 4,
        };
        u.post_sntp(s1);
        u.post_sntp(s2);
        assert!(MESH.take().contains(UPLINK_EVENT));
        assert_eq!(
            u.take_news(),
            UplinkNews {
                connected: true,
                sntp: Some(s2)
            }
        );
        assert_eq!(u.take_news(), UplinkNews::default());
        u.set_wifi_ready(false);
        assert!(!u.link().wifi_ready);
    }

    #[test]
    fn static_uplink_goes_to_the_static() {
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut p = StaticUplink;
        p.set_ca(b"ca");
        let mut seen = std::vec::Vec::new();
        UPLINK.ca(&mut |c| seen = c.to_vec());
        assert_eq!(seen, b"ca");
        let g = UPLINK.cfg_gen();
        p.configure(&config("h", "", ""), Reconnect::Mqtt);
        assert_ne!(UPLINK.cfg_gen(), g);
        while UPLINK.try_next_publish().is_some() {}
        assert!(p.publish(TopicKind::Status, b"s"));
        assert_eq!(UPLINK.try_next_publish().expect("queued").bytes(), b"s");
        let _ = p.take_news();
        let _ = p.link();
        let dbg = std::format!("{UPLINK:?}");
        assert!(dbg.contains("cfg_gen") && !dbg.contains("lab"));
    }

    #[test]
    fn snapshot_of_slot_zero_derives_from_the_single_config() {
        let u = UplinkShared::new();
        let mut common = UplinkCommon::BLANK;
        let mut b = BrokerCfg::BLANK;
        assert_eq!(u.snapshot(0, &mut common, &mut b), 0);
        u.configure(&config("h1", "usr", "pw"), Reconnect::None);
        assert_eq!(u.snapshot(0, &mut common, &mut b), 1);
        assert_eq!(b.host_str(), "h1");
        assert!(b.enabled);
        assert_eq!(b.transport, embermesh::uplink::Transport::Tls);
        assert_eq!(ObserverCreds::field_str(&common.wifi_ssid), "lab");
        assert_eq!(common.client_id.as_str(), "Observer-AB");
        assert_eq!(common.status_topic.as_str(), "meshcore/XXX/AB/status");
        // Other slots do not exist yet.
        assert_eq!(u.snapshot(1, &mut common, &mut b), 0);
        assert_eq!(u.snapshot(MAX_BROKERS, &mut common, &mut b), 0);
    }

    #[test]
    fn slots_record_state_and_up_raises_news() {
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let u = UplinkShared::new();
        assert_eq!(u.slot_state(2), SlotState::Disabled);
        MESH.take();
        u.set_slot(2, SlotState::Backoff(30));
        assert_eq!(u.slot_state(2), SlotState::Backoff(30));
        assert!(!MESH.take().contains(UPLINK_EVENT));
        u.set_slot(2, SlotState::Up);
        assert!(MESH.take().contains(UPLINK_EVENT));
        assert_eq!(u.slot_state(2), SlotState::Up);
        // Out of range is ignored.
        u.set_slot(MAX_BROKERS, SlotState::Up);
        assert_eq!(u.slot_state(MAX_BROKERS), SlotState::Disabled);
        assert_eq!(u.dropped(0), 0);
        assert_eq!(u.dropped(MAX_BROKERS), 0);
    }

    #[test]
    fn bus_gives_every_slot_every_message() {
        let u = UplinkShared::new();
        let mut a = u.subscriber(0);
        let mut b = u.subscriber(1);
        assert!(u.bus_publish(0b01, TopicKind::Status, b"s"));
        assert!(!u.bus_publish(TARGETS_ALL, TopicKind::Status, &[0; PUB_PAYLOAD_MAX + 1]));
        let ma = a.try_next_message_pure().expect("slot 0 message");
        let mb = b.try_next_message_pure().expect("slot 1 message");
        assert_eq!((ma.bytes(), ma.targets), (&b"s"[..], 0b01));
        assert_eq!(mb.bytes(), b"s");
        assert!(a.try_next_message_pure().is_none());
    }

    #[test]
    fn wire_follows_the_tls_mode() {
        use embermesh::uplink::TlsMode;
        assert_eq!(Wire::from(TlsMode::Plain), Wire::Tcp);
        assert_eq!(Wire::from(TlsMode::NoVerify), Wire::Tls { verify: false });
        assert_eq!(Wire::from(TlsMode::VerifyCa), Wire::Tls { verify: true });
    }

    #[test]
    fn token_is_refused_until_the_role_answers() {
        let u = UplinkShared::new();
        let mut out = [0u8; TOKEN_MAX];
        let mut cx = Context::from_waker(Waker::noop());
        let mut f = pin!(u.token(0, &mut out));
        assert!(matches!(f.as_mut().poll(&mut cx), Poll::Ready(None)));
    }
}
