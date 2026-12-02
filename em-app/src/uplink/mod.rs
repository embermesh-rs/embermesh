//! The network side of the broker uplink: shared state between the role and the network
//! tasks, the MQTT session loop and its helpers. Chip independent; the firmware supplies
//! the [`session::Connector`].
//!
//! [`UplinkShared`] is static memory only, sized for [`MAX_BROKERS`] slots: the shared
//! settings, one [`BrokerCfg`] per slot, the CA, the slot states and the news sit behind a
//! critical-section mutex; the publish queue is a fixed [`PubSubChannel`] that stores each
//! message once and gives every slot its own read position; the WiFi flag and the per-slot
//! loss counters are atomics. The role reaches it through [`StaticUplink`]; the network tasks
//! call it directly.
//!
//! Each slot has a generation number that moves when the slot must reconnect, so one broker
//! can be changed without touching the others. Token logins go through a mailbox: the
//! session asks with [`UplinkShared::token`], the role sees the request in its news and
//! answers with `post_token`.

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
use embassy_sync::mutex::{Mutex as AsyncMutex, MutexGuard};
use embassy_sync::pubsub::{PubSubChannel, Subscriber};
use embassy_sync::waitqueue::{MultiWakerRegistration, WakerRegistration};
use embassy_time::{Duration, with_timeout};
use embermesh::role::MeshEvent;
use embermesh::uplink::legacy;
use embermesh::uplink::{
    Auth, BrokerCfg, CA_MAX, LinkState, MAX_BROKERS, PUB_PAYLOAD_MAX, Reconnect, SlotState,
    SntpSample, TARGETS_ALL, TOKEN_MAX, TopicKind, UplinkCommon, UplinkConfig, UplinkNews,
    UplinkPort, broker0_from_creds,
};
use heapless::{String as HString, Vec as HVec};
use zeroize::Zeroize;

use crate::Cs;
use crate::signals::MESH;

pub use backoff::Backoff;
pub use session::{Connector, MqttBufs, NetError, Service, SplitStream, Wire, uplink_run};

/// Messages the publish queue holds. Each is stored once, whatever the number of slots.
pub const PUB_QUEUE_LEN: usize = 8;

/// The mesh event raised when the uplink has news (a broker session came up, a slot wants a
/// token, or a time reading arrived). The observer role defines the same role-private bit as
/// its `UPLINK_EVENT`.
pub const UPLINK_EVENT: MeshEvent = MeshEvent::role(0);

/// Longest wait for the role to answer a token request.
pub const TOKEN_WAIT: Duration = Duration::from_secs(5);

/// Tasks that can wait for a configuration change at once without waking each other: one
/// session per slot, the WiFi task and one spare.
const CHANGE_WAITERS: usize = MAX_BROKERS + 2;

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

    /// Whether the message goes to `slot`.
    pub fn is_for(&self, slot: usize) -> bool {
        slot < MAX_BROKERS && self.targets & (1 << slot) != 0
    }
}

/// Where the one token request in flight stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenState {
    /// No request.
    Idle,
    /// Asked, no answer yet.
    Pending,
    /// The role gave a token of `len` bytes.
    Given,
    /// The role refused.
    Refused,
}

/// The token mailbox: one request at a time (sessions take turns through
/// [`UplinkShared::token`]), so one buffer serves every slot.
struct TokenBox {
    slot: usize,
    state: TokenState,
    len: usize,
    buf: [u8; TOKEN_MAX],
    waker: WakerRegistration,
}

impl TokenBox {
    /// Forgets the request and wipes the token.
    fn reset(&mut self) {
        self.buf.zeroize();
        self.len = 0;
        self.state = TokenState::Idle;
    }
}

/// The parts guarded by the mutex.
struct Inner {
    common: UplinkCommon,
    brokers: [BrokerCfg; MAX_BROKERS],
    /// Per-slot generation: 0 never configured, moves when the slot must reconnect.
    slot_gen: [u32; MAX_BROKERS],
    /// Moves whenever any slot generation or the WiFi generation moves, and on the first
    /// configuration.
    cfg_gen: u32,
    wifi_gen: u32,
    ca: HVec<u8, CA_MAX>,
    /// The CA changed since the last configuration that asked for a reconnect.
    ca_changed: bool,
    slots: [SlotState; MAX_BROKERS],
    news_connected: u8,
    news_token: u8,
    news_sntp: Option<SntpSample>,
    token: TokenBox,
    waiters: MultiWakerRegistration<CHANGE_WAITERS>,
}

/// State shared between the role (through [`StaticUplink`]) and the network tasks.
pub struct UplinkShared {
    inner: Mutex<Cs, RefCell<Inner>>,
    /// The fan-out queue: one reader per enabled slot, each with its own read position.
    bus: PubSubChannel<Cs, PubMsg, PUB_QUEUE_LEN, MAX_BROKERS, 1>,
    /// The handshake semaphore: held across a TLS connect, so one handshake runs at a time.
    /// It also holds the copy of the CA that handshake reads (the shared copy cannot stay
    /// locked across it), so one copy serves every slot.
    handshake: AsyncMutex<Cs, HVec<u8, CA_MAX>>,
    /// Token requests take turns here.
    token_turn: AsyncMutex<Cs, ()>,
    dropped: [AtomicU32; MAX_BROKERS],
    wifi_ready: AtomicBool,
}

/// A slot's reader of the fan-out queue.
pub type Sub<'a> = Subscriber<'a, Cs, PubMsg, PUB_QUEUE_LEN, MAX_BROKERS, 1>;

/// The held handshake semaphore, with the CA scratch it guards.
pub type HandshakeGuard<'a> = MutexGuard<'a, Cs, HVec<u8, CA_MAX>>;

/// The one instance of [`UplinkShared`].
pub static UPLINK: UplinkShared = UplinkShared::new();

fn copy_str<const N: usize>(d: &mut HString<N>, s: &HString<N>) {
    d.clear();
    // Same capacity, so it always fits.
    let _ = d.push_str(s);
}

/// Copies `s` into `d` field by field, in place, so no stray copy of the secrets is left on
/// the stack.
fn copy_common(d: &mut UplinkCommon, s: &UplinkCommon) {
    d.wifi_ssid = s.wifi_ssid;
    d.wifi_psk = s.wifi_psk;
    copy_str(&mut d.packets_topic, &s.packets_topic);
    copy_str(&mut d.status_topic, &s.status_topic);
    copy_str(&mut d.client_id, &s.client_id);
    copy_str(&mut d.key_user, &s.key_user);
}

fn same_common(a: &UplinkCommon, b: &UplinkCommon) -> bool {
    a.wifi_ssid == b.wifi_ssid
        && a.wifi_psk == b.wifi_psk
        && a.packets_topic == b.packets_topic
        && a.status_topic == b.status_topic
        && a.client_id == b.client_id
        && a.key_user == b.key_user
}

/// As [`copy_common`], for one broker.
fn copy_broker(d: &mut BrokerCfg, s: &BrokerCfg) {
    d.enabled = s.enabled;
    d.transport = s.transport;
    d.verify_ca = s.verify_ca;
    d.auth = s.auth;
    d.port = s.port;
    d.host = s.host;
    d.user = s.user;
    d.password = s.password;
    d.audience = s.audience;
    d.ws_path = s.ws_path;
}

fn same_broker(a: &BrokerCfg, b: &BrokerCfg) -> bool {
    a.enabled == b.enabled
        && a.transport == b.transport
        && a.verify_ca == b.verify_ca
        && a.auth == b.auth
        && a.port == b.port
        && a.host == b.host
        && a.user == b.user
        && a.password == b.password
        && a.audience == b.audience
        && a.ws_path == b.ws_path
}

/// The next generation number: never 0, which means "never configured".
const fn bump(g: u32) -> u32 {
    match g.wrapping_add(1) {
        0 => 1,
        n => n,
    }
}

/// Clears a token request when its wait ends, however it ends (answer, timeout, or the
/// session dropping the wait).
struct TokenRequest<'a> {
    shared: &'a UplinkShared,
    slot: usize,
}

impl Drop for TokenRequest<'_> {
    fn drop(&mut self) {
        let bit = 1u8 << self.slot;
        self.shared.with(|s| {
            s.token.reset();
            s.news_token &= !bit;
        });
    }
}

impl UplinkShared {
    /// An empty, never configured state.
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(RefCell::new(Inner {
                common: UplinkCommon::BLANK,
                brokers: [BrokerCfg::BLANK; MAX_BROKERS],
                slot_gen: [0; MAX_BROKERS],
                cfg_gen: 0,
                wifi_gen: 0,
                ca: HVec::new(),
                ca_changed: false,
                slots: [SlotState::Disabled; MAX_BROKERS],
                news_connected: 0,
                news_token: 0,
                news_sntp: None,
                token: TokenBox {
                    slot: 0,
                    state: TokenState::Idle,
                    len: 0,
                    buf: [0; TOKEN_MAX],
                    waker: WakerRegistration::new(),
                },
                waiters: MultiWakerRegistration::new(),
            })),
            bus: PubSubChannel::new(),
            handshake: AsyncMutex::new(HVec::new()),
            token_turn: AsyncMutex::new(()),
            dropped: [const { AtomicU32::new(0) }; MAX_BROKERS],
            wifi_ready: AtomicBool::new(false),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        self.inner.lock(|c| f(&mut c.borrow_mut()))
    }

    // ---- Configuration -----------------------------------------------------------------

    /// Stores the shared settings and the settings of the first `brokers.len()` slots (at
    /// most [`MAX_BROKERS`]); later slots keep theirs.
    ///
    /// Which slots reconnect (their generation moves):
    /// - [`Reconnect::None`]: none, except a slot configured for the first time.
    /// - [`Reconnect::Mqtt`]: each given slot whose settings changed, and every configured
    ///   slot when the shared settings or the CA changed.
    /// - [`Reconnect::Wifi`]: every configured slot; the WiFi generation moves too.
    ///
    /// A slot turned on or off reconnects (or stops) whatever `reconnect` says.
    pub fn configure(&self, common: &UplinkCommon, brokers: &[BrokerCfg], reconnect: Reconnect) {
        self.apply(common, brokers, reconnect, false);
    }

    /// The single-broker configuration of the observer: slot 0 is its broker (password
    /// login, plain or TLS as its TLS byte says); the other slots are left alone.
    /// [`Reconnect::Mqtt`] reconnects slot 0 even when nothing changed.
    pub fn configure_single(&self, cfg: &UplinkConfig, reconnect: Reconnect) {
        let mut common = UplinkCommon::BLANK;
        common.wifi_ssid = cfg.creds.wifi_ssid;
        common.wifi_psk = cfg.creds.wifi_psk;
        copy_str(&mut common.packets_topic, &cfg.packets_topic);
        copy_str(&mut common.status_topic, &cfg.status_topic);
        copy_str(&mut common.client_id, &cfg.client_id);
        let mut ext = BrokerCfg::BLANK;
        ext.enabled = true;
        ext.auth = Auth::Password;
        let b0 = broker0_from_creds(&cfg.creds, &ext);
        // `common`, `ext` and `b0` wipe themselves when they go.
        self.apply(&common, core::slice::from_ref(&b0), reconnect, true);
    }

    fn apply(
        &self,
        common: &UplinkCommon,
        brokers: &[BrokerCfg],
        reconnect: Reconnect,
        force: bool,
    ) {
        self.with(|s| {
            let mut shared_changed = !same_common(&s.common, common);
            if reconnect != Reconnect::None {
                shared_changed |= core::mem::take(&mut s.ca_changed);
            }
            copy_common(&mut s.common, common);
            let mut moved = false;
            for (i, (stored, slot_gen)) in s.brokers.iter_mut().zip(&mut s.slot_gen).enumerate() {
                let given = brokers.get(i);
                // Turning a slot on or off always takes effect at once.
                let toggled = given.is_some_and(|b| b.enabled != stored.enabled);
                let changed = given.is_some_and(|b| {
                    let c = !same_broker(stored, b);
                    copy_broker(stored, b);
                    c
                });
                let configured = *slot_gen != 0;
                let go = match reconnect {
                    _ if !configured => given.is_some(),
                    _ if toggled => true,
                    Reconnect::None => false,
                    Reconnect::Mqtt => changed || shared_changed || (force && given.is_some()),
                    Reconnect::Wifi => true,
                };
                if go {
                    *slot_gen = bump(*slot_gen);
                    moved = true;
                }
            }
            if reconnect == Reconnect::Wifi {
                s.wifi_gen = bump(s.wifi_gen);
                moved = true;
            }
            if moved || s.cfg_gen == 0 {
                s.cfg_gen = bump(s.cfg_gen);
                s.waiters.wake();
            }
        });
    }

    /// Stores the CA bundle for the next connects. A CA over [`CA_MAX`] bytes clears it. A
    /// change reconnects the slots at the next configuration that asks for a reconnect.
    pub fn set_ca(&self, pem: &[u8]) {
        self.with(|s| {
            let before = s.ca.len();
            let same = s.ca.as_slice() == pem;
            s.ca.clear();
            if s.ca.extend_from_slice(pem).is_err() {
                ::log::warn!("uplink: CA of {} bytes over the limit, ignored", pem.len());
            }
            s.ca_changed |= !same && (before != 0 || !s.ca.is_empty());
        });
    }

    /// Copies the shared settings and the settings of `slot` and returns the slot's
    /// generation (0 means never configured). A slot out of range returns 0 and leaves both
    /// untouched.
    pub fn snapshot(&self, slot: usize, common: &mut UplinkCommon, cfg: &mut BrokerCfg) -> u32 {
        if slot >= MAX_BROKERS {
            return 0;
        }
        self.with(|s| {
            copy_common(common, &s.common);
            copy_broker(cfg, &s.brokers[slot]);
            s.slot_gen[slot]
        })
    }

    /// Copies the shared settings (WiFi, topics) and returns the configuration generation
    /// (0 means never configured).
    pub fn snapshot_common(&self, common: &mut UplinkCommon) -> u32 {
        self.with(|s| {
            copy_common(common, &s.common);
            s.cfg_gen
        })
    }

    /// The generation of `slot` (0 never configured, or out of range).
    pub fn slot_gen(&self, slot: usize) -> u32 {
        self.with(|s| s.slot_gen.get(slot).copied().unwrap_or(0))
    }

    /// The configuration generation (0 means never configured). It moves whenever a slot or
    /// WiFi must reconnect.
    pub fn cfg_gen(&self) -> u32 {
        self.with(|s| s.cfg_gen)
    }

    /// The WiFi generation; it moves when WiFi must reconnect.
    pub fn wifi_gen(&self) -> u32 {
        self.with(|s| s.wifi_gen)
    }

    /// Completes when the configuration generation moves after the call. Up to
    /// `MAX_BROKERS + 2` tasks wait without waking each other.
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

    /// Completes when the generation of `slot` is no longer `generation` (at once if it
    /// already differs). Never completes for a slot out of range.
    pub async fn slot_changed(&self, slot: usize, generation: u32) {
        poll_fn(|cx| {
            self.with(|s| match s.slot_gen.get(slot) {
                Some(&g) if g != generation => Poll::Ready(()),
                _ => {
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

    /// Takes the handshake semaphore, waiting while another slot's TLS handshake runs, with
    /// the CA copied into the scratch it guards when `with_ca` (cleared otherwise). Hold it
    /// across the connect.
    pub async fn handshake(&self, with_ca: bool) -> HandshakeGuard<'_> {
        let mut g = self.handshake.lock().await;
        g.clear();
        if with_ca {
            self.ca(&mut |pem| {
                // Both hold at most CA_MAX bytes.
                let _ = g.extend_from_slice(pem);
            });
        }
        g
    }

    // ---- Publishing --------------------------------------------------------------------

    /// The reader of the fan-out queue for `slot`. It sees the messages published after this
    /// call. A session takes it while its slot is enabled and drops it when the slot is
    /// disabled, so a disabled slot holds nothing back.
    ///
    /// # Panics
    ///
    /// If `slot` is out of range or more than [`MAX_BROKERS`] readers are alive: a slot holds
    /// one reader, and only its session takes it.
    pub fn subscriber(&self, slot: usize) -> Sub<'_> {
        assert!(slot < MAX_BROKERS, "slot out of range");
        self.bus.subscriber().expect("one fan-out reader per slot")
    }

    /// Queues a message for the slots in `targets`; never blocks. The message is stored once
    /// for every slot. A slot that has fallen [`PUB_QUEUE_LEN`] messages behind loses its
    /// oldest (counted in [`dropped`](Self::dropped)). With no slot reading, the message is
    /// discarded. `false` only if the payload is over [`PUB_PAYLOAD_MAX`].
    pub fn publish(&self, targets: u8, topic: TopicKind, payload: &[u8]) -> bool {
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

    /// Messages in the fan-out queue that some slot has not read yet.
    pub fn queued(&self) -> usize {
        self.bus.len()
    }

    /// Adds `n` to the messages `slot` lost by falling behind.
    pub fn count_dropped(&self, slot: usize, n: u64) {
        if let Some(d) = self.dropped.get(slot) {
            let n = u32::try_from(n).unwrap_or(u32::MAX);
            // Only the slot's own session counts, so a load and a store do not race.
            d.store(
                d.load(Ordering::Relaxed).saturating_add(n),
                Ordering::Relaxed,
            );
        }
    }

    /// How many messages `slot` lost because it fell behind (0 out of range). Counted from
    /// the queue's lag reports, which include messages that were not for the slot.
    pub fn dropped(&self, slot: usize) -> u32 {
        self.dropped
            .get(slot)
            .map_or(0, |d| d.load(Ordering::Relaxed))
    }

    // ---- Tokens ------------------------------------------------------------------------

    /// Asks the role for a login token for `slot` (sets the slot's `token_wanted` news bit
    /// and raises [`UPLINK_EVENT`]) and waits at most [`TOKEN_WAIT`] for the answer, which
    /// is copied into `out`. `None` if the role refused (no trusted clock, no IATA code),
    /// did not answer in time, or `slot` is out of range. Requests from several slots take
    /// turns. The shared copy of the token is wiped before this returns.
    pub async fn token(&self, slot: usize, out: &mut [u8; TOKEN_MAX]) -> Option<usize> {
        if slot >= MAX_BROKERS {
            return None;
        }
        let _turn = self.token_turn.lock().await;
        self.with(|s| {
            s.token.reset();
            s.token.slot = slot;
            s.token.state = TokenState::Pending;
            s.news_token |= 1 << slot;
        });
        MESH.raise(UPLINK_EVENT);
        let _req = TokenRequest { shared: self, slot };
        let answer = poll_fn(|cx| {
            self.with(|s| match s.token.state {
                TokenState::Given => {
                    let n = s.token.len;
                    out[..n].copy_from_slice(&s.token.buf[..n]);
                    Poll::Ready(Some(n))
                }
                TokenState::Refused | TokenState::Idle => Poll::Ready(None),
                TokenState::Pending => {
                    s.token.waker.register(cx.waker());
                    Poll::Pending
                }
            })
        });
        with_timeout(TOKEN_WAIT, answer).await.unwrap_or(None)
    }

    /// Answers the token request of `slot`; `None` (or an empty or oversize token) refuses
    /// it. Ignored when `slot` has no request waiting.
    pub fn post_token(&self, slot: usize, token: Option<&[u8]>) {
        self.with(|s| {
            let t = &mut s.token;
            if slot >= MAX_BROKERS || t.slot != slot || t.state != TokenState::Pending {
                return;
            }
            match token {
                Some(b) if !b.is_empty() && b.len() <= TOKEN_MAX => {
                    t.buf[..b.len()].copy_from_slice(b);
                    t.len = b.len();
                    t.state = TokenState::Given;
                }
                _ => t.state = TokenState::Refused,
            }
            t.waker.wake();
            s.news_token &= !(1 << slot);
        });
    }

    // ---- State and news ----------------------------------------------------------------

    /// Records the state of `slot`. [`SlotState::Up`] also records connected news for the
    /// slot and wakes the role with [`UPLINK_EVENT`]. A slot out of range is ignored.
    pub fn set_slot(&self, slot: usize, state: SlotState) {
        if slot >= MAX_BROKERS {
            return;
        }
        self.with(|s| {
            s.slots[slot] = state;
            if state == SlotState::Up {
                s.news_connected |= 1 << slot;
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

    /// Records whether WiFi is up.
    pub fn set_wifi_ready(&self, up: bool) {
        self.wifi_ready.store(up, Ordering::Release);
    }

    /// Whether WiFi is up.
    pub fn wifi_ready(&self) -> bool {
        self.wifi_ready.load(Ordering::Acquire)
    }

    /// Records a time reading and wakes the role with [`UPLINK_EVENT`]. A newer reading
    /// replaces one the role has not taken yet.
    pub fn post_sntp(&self, sample: SntpSample) {
        self.with(|s| s.news_sntp = Some(sample));
        MESH.raise(UPLINK_EVENT);
    }

    /// WiFi, and whether any slot is up.
    pub fn link(&self) -> LinkState {
        LinkState {
            wifi_ready: self.wifi_ready(),
            mqtt_connected: self.with(|s| s.slots.contains(&SlotState::Up)),
        }
    }

    /// Takes the news since the last call.
    pub fn take_news(&self) -> UplinkNews {
        self.with(|s| UplinkNews {
            connected: core::mem::take(&mut s.news_connected),
            token_wanted: core::mem::take(&mut s.news_token),
            sntp: s.news_sntp.take(),
        })
    }

    /// Takes the news in the single-broker form: `connected` if any slot came up. Token
    /// requests are left for [`take_news`](Self::take_news).
    pub fn take_news_single(&self) -> legacy::UplinkNews {
        self.with(|s| legacy::UplinkNews {
            connected: core::mem::take(&mut s.news_connected) != 0,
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
    /// Shows the generations, slot states, link flags and queue fill; never the
    /// configuration.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (cfg_gen, wifi_gen, slots) = self.with(|s| (s.cfg_gen, s.wifi_gen, s.slots));
        f.debug_struct("UplinkShared")
            .field("cfg_gen", &cfg_gen)
            .field("wifi_gen", &wifi_gen)
            .field("slots", &slots)
            .field("link", &self.link())
            .field("queued", &self.queued())
            .finish()
    }
}

/// The uplink ports over [`UPLINK`]: the multi-broker [`UplinkPort`], and the single-broker
/// [`legacy::UplinkPort`] the observer still uses (its broker is slot 0).
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticUplink;

impl UplinkPort for StaticUplink {
    /// See [`UplinkShared::configure`].
    fn configure(&mut self, common: &UplinkCommon, brokers: &[BrokerCfg], reconnect: Reconnect) {
        UPLINK.configure(common, brokers, reconnect);
    }

    /// See [`UplinkShared::set_ca`].
    fn set_ca(&mut self, pem: &[u8]) {
        UPLINK.set_ca(pem);
    }

    /// See [`UplinkShared::publish`].
    fn publish(&mut self, targets: u8, topic: TopicKind, payload: &[u8]) -> bool {
        UPLINK.publish(targets, topic, payload)
    }

    fn post_token(&mut self, slot: usize, token: Option<&[u8]>) {
        UPLINK.post_token(slot, token);
    }

    fn link(&self) -> LinkState {
        UPLINK.link()
    }

    fn slot_state(&self, slot: usize) -> SlotState {
        UPLINK.slot_state(slot)
    }

    fn take_news(&mut self) -> UplinkNews {
        UPLINK.take_news()
    }
}

impl legacy::UplinkPort for StaticUplink {
    /// Stores the configuration as slot 0 (see [`UplinkShared::configure_single`]).
    /// [`Reconnect::Mqtt`] reconnects the session; [`Reconnect::Wifi`] also WiFi;
    /// [`Reconnect::None`] neither, except that the very first configuration always counts.
    fn configure(&mut self, cfg: &UplinkConfig, reconnect: Reconnect) {
        UPLINK.configure_single(cfg, reconnect);
    }

    /// Stores the CA for the next connect. A CA over [`CA_MAX`] bytes clears it.
    fn set_ca(&mut self, pem: &[u8]) {
        UPLINK.set_ca(pem);
    }

    /// Queues the message for every slot; `false` only if the payload is over
    /// [`PUB_PAYLOAD_MAX`]. Messages wait in the queue while the broker is down and go out
    /// after the next connect; past [`PUB_QUEUE_LEN`] the oldest are lost.
    fn publish(&mut self, topic: TopicKind, payload: &[u8]) -> bool {
        UPLINK.publish(TARGETS_ALL, topic, payload)
    }

    fn link(&self) -> LinkState {
        UPLINK.link()
    }

    fn take_news(&mut self) -> legacy::UplinkNews {
        UPLINK.take_news_single()
    }
}

#[cfg(test)]
mod tests;
