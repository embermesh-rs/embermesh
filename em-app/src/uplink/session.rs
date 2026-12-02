//! The MQTT session loop of one broker slot and the connection abstraction the firmware
//! implements.
//!
//! Every slot runs its own [`uplink_run`], with its own backoff and its own reader of the
//! shared publish queue, so one broker can fail without touching the others.
//!
//! One session: take the slot's settings (a disabled slot waits for a change and holds no
//! queue reader; the session's copy holds no WiFi password); with no broker host configured,
//! look again in 10 s; wait for the network (a change of the slot cuts the wait short); for a
//! token login, ask the role for a token first (no answer means no trusted clock yet: the slot
//! shows [`SlotState::NoClock`] and asks again in 30 s); connect (a TLS connect holds the
//! handshake semaphore, so one handshake runs at a time); upgrade to WebSocket for the
//! WebSocket transports; send CONNECT (clean session, keepalive 60 s, a retained
//! `{"status":"offline"}` will on the status topic, the login the slot's mode asks for) and
//! wipe the transmit buffer, the token and the session's copy of the password; wait at most
//! 5 s for CONNACK; publish a retained `{"status":"online"}`; send what is already queued for
//! the slot; only then report the slot up (the role then publishes its status and advert to
//! that slot). While up, the queue is checked every 100 ms (with any pong the WebSocket reader
//! owes), and PINGREQ goes out 45 s after the last send or 45 s after the last byte received,
//! whichever comes first: a broker that stops answering but keeps the socket open is found even
//! while the node keeps publishing. The session ends on an error, a
//! change of the slot's generation or the network going down; then it publishes a retained
//! offline status and DISCONNECT as best it can. The slot's generation is checked again after
//! each wait before the connect (the token, the handshake semaphore), so a slot changed or
//! turned off meanwhile does not dial the old broker.
//!
//! Reading and writing run side by side on the two halves of a [`SplitStream`]: one read is
//! always pending and is never dropped while the session lives, so the stream does not have
//! to survive a cancelled read (a TLS read cannot).
//!
//! Retries: a failed connect, CONNACK or session waits out the [`Backoff`] (5 s doubling to
//! 300 s). The backoff restarts only once a session has proven itself (a PINGRESP to its own
//! PINGREQ, or 60 s up), so a broker that accepts and then drops the connection at once still
//! backs off; a PINGRESP nobody asked for proves nothing. A
//! change of the slot's generation restarts it too, and reconnects at once (it also cuts
//! short a backoff or no-host wait).
//!
//! Every step has an upper bound so a stalled network cannot hang the task: connect 30 s,
//! the WebSocket upgrade 10 s, each write 10 s, a PINGRESP 30 s, the goodbye 2 s.

use core::cell::Cell;
use core::convert::Infallible;
use core::fmt;
use core::ops::Range;

use embassy_futures::select::{Either, select};
use embassy_sync::pubsub::WaitResult;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::{Error as _, ErrorKind, ErrorType, Read, Write};
use embermesh::uplink::{
    Auth, BrokerCfg, MAX_BROKERS, ObserverCreds, SlotState, TOKEN_MAX, TlsMode, TopicKind,
    UplinkCommon,
};
use meshcore::rng::Rng;
use zeroize::Zeroize;

use super::mqtt::{self, Connect, DISCONNECT, Decoder, PINGREQ, Packet, Will};
use super::ws::{WsStream, ws_handshake};
use super::{Backoff, PUB_QUEUE_LEN, PubMsg, Sub, UplinkShared};

/// MQTT keepalive announced in CONNECT, in seconds.
pub const KEEPALIVE_SECS: u16 = 60;
/// The retained status published after CONNACK, as ZephCore sends it (see [`presence`]).
pub const ONLINE: &[u8] = br#"{"status":"online"}"#;
/// The retained status of the will and of a clean session end, as ZephCore sends it.
pub const OFFLINE: &[u8] = br#"{"status":"offline"}"#;
/// Room for a presence message: `{"status":"offline","origin_id":"<64 hex>"}`.
pub const PRESENCE_MAX: usize = 112;

/// Writes the presence message (`online`, or `offline` for the will and the goodbye) into `out`
/// and returns its length: `{"status":"online","origin_id":"<PUBKEY>"}`, with the public key of
/// the key-login user name (`v1_<PUBKEY>`). A broker that checks every message's `origin_id`
/// against the logged-in key (the MeshCore broker) refuses a status without it, and drops the
/// client. Without a key user (64 hex digits after `v1_`) it is ZephCore's bare
/// [`ONLINE`]/[`OFFLINE`].
pub fn presence(out: &mut [u8; PRESENCE_MAX], online: bool, common: &UplinkCommon) -> usize {
    let key = common
        .key_user
        .strip_prefix("v1_")
        .filter(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()));
    let state: &[u8] = if online { b"online" } else { b"offline" };
    let parts: [&[u8]; 5] = match key {
        Some(k) => [
            br#"{"status":""#,
            state,
            br#"","origin_id":""#,
            k.as_bytes(),
            br#""}"#,
        ],
        None => [br#"{"status":""#, state, br#""}"#, b"", b""],
    };
    let mut n = 0;
    for p in parts {
        // At most 33 + 64 + 2 bytes: always fits.
        out[n..n + p.len()].copy_from_slice(p);
        n += p.len();
    }
    n
}
/// The WebSocket request path when the slot sets none.
pub const DEFAULT_WS_PATH: &str = "/mqtt";

/// Wait before looking again when no broker host is set.
const NO_HOST_RETRY: Duration = Duration::from_secs(10);
/// Wait before asking again for a token the role refused.
const NO_CLOCK_RETRY: Duration = Duration::from_secs(30);
/// Longest wait for CONNACK.
const CONNACK_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the connected session checks the queue, the configuration and the network.
const POLL_TICK: Duration = Duration::from_millis(100);
/// PINGREQ goes out this long after the last packet sent.
const PING_AFTER: Duration = Duration::from_secs(45);
/// A PINGREQ unanswered this long ends the session.
const PINGRESP_TIMEOUT: Duration = Duration::from_secs(30);
/// A session up this long (or answering a ping) restarts the backoff.
const PROVEN_AFTER: Duration = Duration::from_secs(60);
/// Upper bound on [`Connector::connect`] (DNS, TCP and TLS together).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on the WebSocket upgrade.
const WS_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on writing one packet.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on the offline status and DISCONNECT at the end of a session.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);

/// Size of [`MqttBufs::tx`].
const TX_LEN: usize = 1280;
/// The WebSocket handshake's scratch, borrowed from the front of [`MqttBufs::tx`].
const WS_SCRATCH: usize = 1024;
const _: () = assert!(TX_LEN >= WS_SCRATCH);

/// Why a connection attempt failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetError {
    /// WiFi or the IP stack is not ready.
    NotReady,
    /// The host name did not resolve.
    Dns,
    /// The TCP connection failed.
    Connect,
    /// The TLS handshake failed.
    Tls,
    /// The stored CA could not be used.
    CaInvalid,
    /// A read or write failed.
    Io,
    /// An operation took too long.
    Timeout,
}

/// An open connection that splits into a read half and a write half usable at the same
/// time.
///
/// The session keeps one read pending on the read half for the whole session and writes on
/// the write half meanwhile. A read is dropped unfinished only when the session ends (or
/// CONNACK times out), after which the stream itself is dropped, so the halves need not be
/// cancel-safe for reads. A write may be dropped unfinished only when the session ends; the
/// goodbye is then skipped.
pub trait SplitStream {
    /// The read half.
    type Reader<'a>: Read
    where
        Self: 'a;
    /// The write half.
    type Writer<'a>: Write + Service
    where
        Self: 'a;

    /// Borrows both halves.
    fn split(&mut self) -> (Self::Reader<'_>, Self::Writer<'_>);
}

/// Work a write half owes the connection beyond the bytes it is given. A plain stream owes
/// none; the WebSocket writer owes a pong for a ping the read half saw, and sends it on the
/// next flush.
pub trait Service {
    /// Whether the writer has something to send on its own (a stashed pong).
    fn pending(&self) -> bool {
        false
    }
}

/// How a connection is secured, as the connector sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// Plain TCP.
    Tcp,
    /// TLS; `verify` checks the server certificate against the CA.
    Tls {
        /// Check the certificate against the CA bundle.
        verify: bool,
    },
}

impl From<TlsMode> for Wire {
    fn from(m: TlsMode) -> Self {
        match m {
            TlsMode::Plain => Self::Tcp,
            TlsMode::NoVerify => Self::Tls { verify: false },
            TlsMode::VerifyCa => Self::Tls { verify: true },
        }
    }
}

impl Wire {
    /// The wire under a broker's transport: TLS for TLS and secure WebSocket (verified as the
    /// broker says), plain TCP otherwise.
    pub fn for_broker(cfg: &BrokerCfg) -> Self {
        if cfg.transport.is_tls() {
            Self::Tls {
                verify: cfg.verify_ca,
            }
        } else {
            Self::Tcp
        }
    }
}

/// The network the session runs over; the firmware implements it.
///
/// While a stream is open it borrows the connector, so the session watches
/// [`UplinkShared::set_wifi_ready`] to notice the network going down: the implementation
/// must set it before [`wait_ready`](Self::wait_ready) returns and clear it on a drop.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted.
pub trait Connector {
    /// The byte stream of one connection. [`connect`](Self::connect) returns it with any
    /// TLS handshake finished.
    type Stream<'a>: SplitStream
    where
        Self: 'a;

    /// Waits until WiFi is associated and has an address, and has tried SNTP once; waits
    /// again after a drop.
    async fn wait_ready(&mut self);

    /// Whether the network is up now.
    fn is_ready(&self) -> bool;

    /// Opens a connection to `host:port`, over TLS as `wire` says (`ca` is the PEM bundle for
    /// `Tls { verify: true }`), handshake included.
    ///
    /// # Errors
    ///
    /// A [`NetError`] for the step that failed.
    async fn connect(
        &mut self,
        host: &str,
        port: u16,
        wire: Wire,
        ca: &[u8],
    ) -> Result<Self::Stream<'_>, NetError>;
}

/// The buffers of one slot's session, kept in static memory (one set per enabled slot).
pub struct MqttBufs {
    /// Outgoing packets, and the WebSocket handshake's scratch; wiped after CONNECT.
    pub tx: [u8; TX_LEN],
    /// Incoming packets.
    pub rx: [u8; 256],
    /// The message being sent.
    pub drain: PubMsg,
    /// The shared settings of the current session.
    pub common: UplinkCommon,
    /// The slot's settings of the current session.
    pub cfg: BrokerCfg,
    /// The login token of the current connect; wiped after CONNECT.
    pub token: [u8; TOKEN_MAX],
}

impl MqttBufs {
    /// Empty buffers, for a `static`.
    pub const fn new() -> Self {
        Self {
            tx: [0; TX_LEN],
            rx: [0; 256],
            drain: PubMsg::EMPTY,
            common: UplinkCommon::BLANK,
            cfg: BrokerCfg::BLANK,
            token: [0; TOKEN_MAX],
        }
    }
}

impl Default for MqttBufs {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MqttBufs {
    /// Shows the settings (which redact their secrets) and buffer sizes, never the buffer
    /// contents or the token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttBufs")
            .field("tx", &self.tx.len())
            .field("rx", &self.rx.len())
            .field("common", &self.common)
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

/// Why a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The connector could not connect, or the WebSocket upgrade failed.
    Net(NetError),
    /// A read or write failed, or a write made no progress.
    Io,
    /// The broker closed the connection.
    Closed,
    /// A write, CONNACK or PINGRESP took too long.
    Timeout,
    /// The broker sent bytes that break the protocol.
    Protocol,
    /// CONNACK refused the connection with this code.
    Refused(u8),
    /// CONNECT could not be encoded (a bad client id, topic or credential).
    Encode,
    /// The slot's configuration changed.
    ConfigChanged,
    /// The network went down.
    NotReady,
}

/// State the read and write sides of a live session share.
#[derive(Default)]
struct LiveState {
    /// When the outstanding PINGREQ went out.
    ping_sent: Cell<Option<Instant>>,
    /// A PINGRESP arrived in this session.
    pong: Cell<bool>,
    /// When the broker last sent anything (CONNACK at first).
    last_rx: Cell<Option<Instant>>,
    /// A write is under way (cleared when it completes): if the session ends now, a packet
    /// may be half sent and no goodbye can follow it.
    writing: Cell<bool>,
}

/// What one slot's session works with besides its buffers.
struct Slot<'a, 's> {
    slot: usize,
    shared: &'s UplinkShared,
    generation: u32,
    sub: &'a mut Sub<'s>,
    backoff: &'a mut Backoff,
}

/// The two halves of a split stream as one `Read + Write`, for the WebSocket upgrade.
struct Joined<R, W> {
    r: R,
    w: W,
}

impl<R, W> ErrorType for Joined<R, W> {
    type Error = ErrorKind;
}

impl<R: Read, W> Read for Joined<R, W> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
        self.r.read(buf).await.map_err(|e| e.kind())
    }
}

impl<R, W: Write> Write for Joined<R, W> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
        self.w.write(buf).await.map_err(|e| e.kind())
    }

    async fn flush(&mut self) -> Result<(), ErrorKind> {
        self.w.flush().await.map_err(|e| e.kind())
    }
}

/// The session's random source as the WebSocket client's (frame masks).
struct WsRng<'a, G: ?Sized>(&'a mut G);

impl<G: Rng + ?Sized> rand_core::RngCore for WsRng<'_, G> {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0; 4];
        self.0.fill_bytes(&mut b);
        u32::from_le_bytes(b)
    }

    fn next_u64(&mut self) -> u64 {
        let mut b = [0; 8];
        self.0.fill_bytes(&mut b);
        u64::from_le_bytes(b)
    }

    fn fill_bytes(&mut self, dst: &mut [u8]) {
        self.0.fill_bytes(dst);
    }
}

/// Runs the uplink of broker `slot` forever: waits for the slot to be enabled and the
/// network to be up, connects, publishes the slot's share of the queue, keeps the session
/// alive, and retries with [`Backoff`] after a failure. `rng` draws the WebSocket keys and
/// frame masks (they need to be unpredictable, not secret). A slot out of range parks.
pub async fn uplink_run<C: Connector, G: Rng>(
    slot: usize,
    c: &mut C,
    mut rng: G,
    shared: &'static UplinkShared,
    bufs: &'static mut MqttBufs,
) -> ! {
    if slot >= MAX_BROKERS {
        ::log::error!("uplink: no slot {slot}");
        core::future::pending::<()>().await;
    }
    run(slot, c, &mut rng, shared, bufs).await
}

/// [`uplink_run`] without the `'static` bounds, so tests can look at the buffers afterwards.
async fn run<C: Connector, G: Rng>(
    slot: usize,
    c: &mut C,
    rng: &mut G,
    shared: &UplinkShared,
    bufs: &mut MqttBufs,
) -> ! {
    let mut backoff = Backoff::new();
    let mut reader: Option<Sub<'_>> = None;
    loop {
        let generation = shared.snapshot(slot, &mut bufs.common, &mut bufs.cfg);
        if generation == 0 || !bufs.cfg.enabled {
            // Disabled: hold nothing back in the queue.
            reader = None;
            shared.set_slot(slot, SlotState::Disabled);
            backoff.reset();
            shared.slot_changed(slot, generation).await;
            continue;
        }
        let sub = reader.get_or_insert_with(|| shared.subscriber(slot));
        if shared.slot_state(slot) == SlotState::Disabled {
            shared.set_slot(slot, SlotState::Waiting);
        }
        if bufs.cfg.host_str().is_empty() {
            shared.set_slot(slot, SlotState::Waiting);
            pause(shared, slot, generation, NO_HOST_RETRY).await;
            continue;
        }
        if !c.is_ready() {
            shared.set_slot(slot, SlotState::Waiting);
        }
        // A slot changed or turned off while the network is down takes effect at once.
        if let Either::Second(()) =
            select(c.wait_ready(), shared.slot_changed(slot, generation)).await
        {
            continue;
        }
        if !c.is_ready() {
            // The network dropped again already; a short wait keeps a connector whose
            // `wait_ready` returns early from spinning.
            Timer::after(POLL_TICK).await;
            continue;
        }
        // The token comes first: without a trusted clock there is no point in a handshake.
        let mut token_len = 0;
        if bufs.cfg.auth == Auth::Token {
            match shared.token(slot, &mut bufs.token).await {
                Some(n) => token_len = n,
                None => {
                    ::log::info!("uplink {slot}: no token yet (no trusted clock or IATA)");
                    shared.set_slot(slot, SlotState::NoClock);
                    pause(shared, slot, generation, NO_CLOCK_RETRY).await;
                    continue;
                }
            }
            // The token names the host of this generation: not for a slot changed meanwhile.
            if shared.slot_gen(slot) != generation {
                bufs.token.zeroize();
                continue;
            }
        }
        shared.set_slot(slot, SlotState::Connecting);
        let mut s = Slot {
            slot,
            shared,
            generation,
            sub,
            backoff: &mut backoff,
        };
        let end = session(&mut s, c, rng, bufs, token_len).await;
        // The session wipes them after CONNECT; this covers a connect that failed first.
        bufs.token.zeroize();
        match end {
            End::ConfigChanged => ::log::info!("uplink {slot}: configuration changed"),
            End::Refused(code) => {
                ::log::warn!("uplink {slot}: broker refused the connection ({code})");
            }
            e => ::log::warn!("uplink {slot}: session ended: {e:?}"),
        }
        // A new configuration deserves a fresh start, whatever ended the session.
        if shared.slot_gen(slot) != generation {
            backoff.reset();
            continue;
        }
        let secs = backoff.next();
        shared.set_slot(
            slot,
            match end {
                End::Refused(code) => SlotState::Refused(code),
                _ => SlotState::Backoff(u16::try_from(secs).unwrap_or(u16::MAX)),
            },
        );
        if pause(
            shared,
            slot,
            generation,
            Duration::from_secs(u64::from(secs)),
        )
        .await
        {
            backoff.reset();
        }
    }
}

/// Waits `d`, or less if the slot's generation moves; `true` if it moved.
async fn pause(shared: &UplinkShared, slot: usize, generation: u32, d: Duration) -> bool {
    matches!(
        select(Timer::after(d), shared.slot_changed(slot, generation)).await,
        Either::Second(())
    )
}

/// Connects within [`CONNECT_TIMEOUT`].
async fn connect<'c, C: Connector>(
    c: &'c mut C,
    host: &str,
    port: u16,
    wire: Wire,
    ca: &[u8],
) -> Result<C::Stream<'c>, End> {
    match with_timeout(CONNECT_TIMEOUT, c.connect(host, port, wire, ca)).await {
        Ok(Ok(s)) => Ok(s),
        Ok(Err(e)) => Err(End::Net(e)),
        Err(_) => Err(End::Net(NetError::Timeout)),
    }
}

/// One connection from connect to goodbye.
async fn session<C: Connector, G: Rng>(
    s: &mut Slot<'_, '_>,
    c: &mut C,
    rng: &mut G,
    bufs: &mut MqttBufs,
    token_len: usize,
) -> End {
    let cfg = &bufs.cfg;
    let (host, port, transport) = (cfg.host_str(), cfg.port, cfg.transport);
    let wire = Wire::for_broker(cfg);
    ::log::info!(
        "uplink {}: connecting to {host}:{port} ({transport:?})",
        s.slot
    );
    let stream = match wire {
        Wire::Tcp => connect(c, host, port, wire, &[]).await,
        Wire::Tls { verify } => {
            // One TLS handshake at a time: each holds a lot of heap and CPU.
            let ca = s.shared.handshake(verify).await;
            // Another slot's handshake may have taken a while: this slot may have changed.
            if s.shared.slot_gen(s.slot) != s.generation {
                return End::ConfigChanged;
            }
            connect(c, host, port, wire, &ca).await
        }
    };
    let mut stream = match stream {
        Ok(st) => st,
        Err(e) => return e,
    };
    if !transport.is_ws() {
        return mqtt(s, &mut stream, bufs, token_len).await;
    }

    let path = match cfg.ws_path_str() {
        "" => DEFAULT_WS_PATH,
        p => p,
    };
    let mut key = [0u8; 16];
    rng.fill_bytes(&mut key);
    let Some(scratch) = bufs.tx.first_chunk_mut::<WS_SCRATCH>() else {
        return End::Io;
    };
    let left = {
        let (r, w) = stream.split();
        let mut io = Joined { r, w };
        match with_timeout(
            WS_TIMEOUT,
            ws_handshake(&mut io, host, port, path, key, scratch),
        )
        .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return End::Net(e),
            Err(_) => return End::Net(NetError::Timeout),
        }
    };
    let mut ws = WsStream::new(stream, WsRng(rng));
    if let Err(e) = ws.prime(scratch.get(..left).unwrap_or(&[])) {
        return End::Net(e);
    }
    mqtt(s, &mut ws, bufs, token_len).await
}

/// The MQTT part of a session, over a connected (and upgraded) stream.
async fn mqtt<S: SplitStream>(
    s: &mut Slot<'_, '_>,
    stream: &mut S,
    bufs: &mut MqttBufs,
    token_len: usize,
) -> End {
    let MqttBufs {
        tx,
        rx,
        drain,
        common,
        cfg,
        token,
    } = bufs;
    let (mut rd, mut wr) = stream.split();

    let sent = send_connect(
        &mut wr,
        tx,
        common,
        cfg,
        token.get(..token_len).unwrap_or(&[]),
    )
    .await;
    // The CONNECT carried the password or token: wipe them whether or not the write worked
    // (the next connect takes a fresh copy of the settings).
    tx.zeroize();
    token.zeroize();
    cfg.password.zeroize();
    if let Err(e) = sent {
        return e;
    }
    let mut dec = Decoder::new();
    // Cancelling this read on a timeout is fine: the session ends and the stream goes.
    let rest = match with_timeout(CONNACK_TIMEOUT, wait_connack(&mut rd, rx, &mut dec)).await {
        Ok(Ok(rest)) => rest,
        Ok(Err(e)) => return e,
        Err(_) => return End::Timeout,
    };

    let st = LiveState::default();
    st.last_rx.set(Some(Instant::now()));
    let end = match select(
        reader(&mut rd, rx, rest, dec, &st),
        writer(&mut wr, s, tx, drain, common, &st),
    )
    .await
    {
        Either::First(e) | Either::Second(e) => e,
    };
    // The role stops sending to this slot.
    s.shared.set_slot(s.slot, SlotState::Waiting);
    // Best effort: the broker drops the will on DISCONNECT, so say offline first. Not after
    // a write was cut off: the broker would read the goodbye as the rest of that packet.
    if !st.writing.get() {
        let idle = Cell::new(false);
        let mut off = [0u8; PRESENCE_MAX];
        let n = presence(&mut off, false, common);
        let _ = with_timeout(GOODBYE_TIMEOUT, async {
            publish(
                &mut wr,
                tx,
                common.status_topic.as_str(),
                &off[..n],
                true,
                &idle,
            )
            .await?;
            write_tracked(&mut wr, &DISCONNECT, &idle).await
        })
        .await;
    }
    end
}

/// Encodes and sends CONNECT with the login the slot's mode asks for.
async fn send_connect<S: Write>(
    s: &mut S,
    tx: &mut [u8],
    common: &UplinkCommon,
    cfg: &BrokerCfg,
    token: &[u8],
) -> Result<(), End> {
    let (user, password) = match cfg.auth {
        Auth::None => (None, None),
        Auth::Password => {
            let user = ObserverCreds::field_str(&cfg.user);
            let pw = &cfg.password;
            let pw = &pw[..pw.iter().position(|&b| b == 0).unwrap_or(pw.len())];
            // MQTT 3.1.1 allows a password only with a user name.
            let has_user = !user.is_empty();
            (
                has_user.then_some(user),
                (has_user && !pw.is_empty()).then_some(pw),
            )
        }
        Auth::Token => {
            if common.key_user.is_empty() || token.is_empty() {
                ::log::warn!("uplink: token login without a key user or token");
                return Err(End::Encode);
            }
            (Some(common.key_user.as_str()), Some(token))
        }
    };
    let mut will = [0u8; PRESENCE_MAX];
    let will_len = presence(&mut will, false, common);
    let connect = Connect {
        client_id: common.client_id.as_str(),
        keepalive_secs: KEEPALIVE_SECS,
        clean_session: true,
        will: Some(Will {
            topic: common.status_topic.as_str(),
            payload: &will[..will_len],
            retain: true,
        }),
        user,
        password,
    };
    let n = mqtt::encode_connect(tx, &connect).map_err(|e| {
        ::log::warn!("uplink: cannot encode CONNECT: {e:?}");
        End::Encode
    })?;
    write_bounded(s, &tx[..n]).await
}

/// Reads until CONNACK; returns the range of `rx` read past it.
async fn wait_connack<S: Read>(
    s: &mut S,
    rx: &mut [u8],
    dec: &mut Decoder,
) -> Result<Range<usize>, End> {
    loop {
        let n = read_some(s, rx).await?;
        let mut at = 0;
        while at < n {
            let (used, r) = dec.feed(&rx[at..n]);
            at += used;
            match r {
                Ok(None) => {}
                Ok(Some(Packet::ConnAck { code, .. })) => {
                    return if code == mqtt::CONNACK_ACCEPTED {
                        Ok(at..n)
                    } else {
                        Err(End::Refused(code))
                    };
                }
                // The first packet from the broker must be CONNACK.
                Ok(Some(_)) | Err(_) => return Err(End::Protocol),
            }
        }
    }
}

/// The read side of a live session: one read always pending; returns why it stopped.
async fn reader<R: Read>(
    rd: &mut R,
    rx: &mut [u8],
    rest: Range<usize>,
    mut dec: Decoder,
    st: &LiveState,
) -> End {
    // Bytes that came in with CONNACK.
    if let Err(e) = absorb(&mut dec, rx.get(rest).unwrap_or(&[]), st) {
        return e;
    }
    loop {
        let n = match read_some(rd, rx).await {
            Ok(n) => n,
            Err(e) => return e,
        };
        st.last_rx.set(Some(Instant::now()));
        if let Err(e) = absorb(&mut dec, &rx[..n], st) {
            return e;
        }
    }
}

/// The write side of a live session; returns why it stopped.
async fn writer<W: Write + Service>(
    wr: &mut W,
    s: &mut Slot<'_, '_>,
    tx: &mut [u8],
    drain: &mut PubMsg,
    common: &UplinkCommon,
    st: &LiveState,
) -> End {
    let r: Result<Infallible, End> = async {
        let status = common.status_topic.as_str();
        let mut on = [0u8; PRESENCE_MAX];
        let n = presence(&mut on, true, common);
        publish(wr, tx, status, &on[..n], true, &st.writing).await?;
        let up_at = Instant::now();
        let mut last_send = up_at;
        // Send the backlog before the role hears of the session: it then publishes its
        // status and advert for this slot, and they should follow the backlog, not be lost
        // behind it.
        if drain_queue(wr, s, tx, drain, common, &st.writing).await? {
            last_send = Instant::now();
        }
        s.shared.set_slot(s.slot, SlotState::Up);
        ::log::info!("uplink {}: connected", s.slot);
        let mut proven = false;
        loop {
            Timer::after(POLL_TICK).await;
            let now = Instant::now();
            if !proven && (st.pong.get() || now.saturating_duration_since(up_at) >= PROVEN_AFTER) {
                s.backoff.reset();
                proven = true;
            }
            if s.shared.slot_gen(s.slot) != s.generation {
                return Err(End::ConfigChanged);
            }
            if !s.shared.wifi_ready() {
                return Err(End::NotReady);
            }
            if drain_queue(wr, s, tx, drain, common, &st.writing).await? {
                last_send = Instant::now();
            } else if wr.pending() {
                // A pong the reader owes the broker for its ping: a flush sends it, even when
                // there is nothing else to send. Bounded as any write.
                flush_tracked(wr, &st.writing).await?;
            }
            let now = Instant::now();
            if let Some(t) = st.ping_sent.get()
                && now.saturating_duration_since(t) >= PINGRESP_TIMEOUT
            {
                return Err(End::Timeout);
            }
            let quiet = st
                .last_rx
                .get()
                .is_some_and(|t| now.saturating_duration_since(t) >= PING_AFTER);
            let idle = now.saturating_duration_since(last_send) >= PING_AFTER;
            // A quiet broker is pinged once; an idle link every PING_AFTER as before.
            if idle || (quiet && st.ping_sent.get().is_none()) {
                // Mark the ping outstanding before writing it. Over TCP the flush ends only
                // when the broker's ACK arrives, and the PINGRESP usually rides in that same
                // segment: the reader can clear the mark before the write returns, and a mark
                // set after it would then never be cleared.
                if st.ping_sent.get().is_none() {
                    st.ping_sent.set(Some(now));
                }
                write_tracked(wr, &PINGREQ, &st.writing).await?;
                last_send = now;
            }
        }
    }
    .await;
    let Err(e) = r;
    e
}

/// Sends what is queued for the slot now, at most [`PUB_QUEUE_LEN`] messages, skipping
/// those for other slots and counting what the slot lost; `true` if any went out.
async fn drain_queue<W: Write>(
    wr: &mut W,
    s: &mut Slot<'_, '_>,
    tx: &mut [u8],
    drain: &mut PubMsg,
    common: &UplinkCommon,
    busy: &Cell<bool>,
) -> Result<bool, End> {
    let mut sent = false;
    let mut seen = 0;
    while seen < PUB_QUEUE_LEN {
        let Some(r) = s.sub.try_next_message() else {
            break;
        };
        *drain = match r {
            WaitResult::Lagged(n) => {
                s.shared.count_overruns(s.slot, n);
                continue;
            }
            WaitResult::Message(m) => m,
        };
        seen += 1;
        if !drain.is_for(s.slot) {
            continue;
        }
        let topic = match drain.topic {
            TopicKind::Packets => common.packets_topic.as_str(),
            TopicKind::Status => common.status_topic.as_str(),
        };
        sent |= publish(wr, tx, topic, drain.bytes(), false, busy).await?;
    }
    Ok(sent)
}

/// Handles broker packets after CONNACK: a PINGRESP to an outstanding PINGREQ clears it and
/// proves the session (one nobody asked for is ignored), other well-formed packets are
/// ignored, a second CONNACK or bad bytes end the session.
fn absorb(dec: &mut Decoder, mut bytes: &[u8], st: &LiveState) -> Result<(), End> {
    while !bytes.is_empty() {
        let (used, r) = dec.feed(bytes);
        bytes = &bytes[used..];
        match r {
            Ok(None) | Ok(Some(Packet::Skipped { .. })) => {}
            Ok(Some(Packet::PingResp)) => {
                if st.ping_sent.take().is_some() {
                    st.pong.set(true);
                }
            }
            Ok(Some(Packet::ConnAck { .. })) | Err(_) => return Err(End::Protocol),
        }
    }
    Ok(())
}

/// One read; end of stream and errors end the session.
async fn read_some<S: Read>(s: &mut S, rx: &mut [u8]) -> Result<usize, End> {
    match s.read(rx).await {
        Ok(0) => Err(End::Closed),
        Ok(n) if n <= rx.len() => Ok(n),
        Ok(_) | Err(_) => Err(End::Io),
    }
}

/// Encodes and sends a QoS 0 PUBLISH. `Ok(false)` if it could not be encoded (the message
/// is dropped, the session goes on).
async fn publish<S: Write>(
    s: &mut S,
    tx: &mut [u8],
    topic: &str,
    payload: &[u8],
    retain: bool,
    busy: &Cell<bool>,
) -> Result<bool, End> {
    match mqtt::encode_publish(tx, topic, payload, retain) {
        Ok(n) => write_tracked(s, &tx[..n], busy).await.map(|()| true),
        Err(e) => {
            ::log::warn!("uplink: message dropped: {e:?}");
            Ok(false)
        }
    }
}

/// A flush within [`WRITE_TIMEOUT`], with `busy` set until it is done (a WebSocket writer
/// sends a pending pong in it). A failed flush leaves `busy` set.
async fn flush_tracked<S: Write>(s: &mut S, busy: &Cell<bool>) -> Result<(), End> {
    busy.set(true);
    with_timeout(WRITE_TIMEOUT, s.flush())
        .await
        .map_err(|_| End::Timeout)?
        .map_err(|_| End::Io)?;
    busy.set(false);
    Ok(())
}

/// [`write_bounded`], with `busy` set until the packet is fully written. A failed write
/// leaves it set: the stream is no good for a goodbye either.
async fn write_tracked<S: Write>(s: &mut S, bytes: &[u8], busy: &Cell<bool>) -> Result<(), End> {
    busy.set(true);
    write_bounded(s, bytes).await?;
    busy.set(false);
    Ok(())
}

/// Writes all of `bytes` and flushes, within [`WRITE_TIMEOUT`]. A write that reports no
/// progress, or more than it was given, is an error rather than a panic.
async fn write_bounded<S: Write>(s: &mut S, bytes: &[u8]) -> Result<(), End> {
    with_timeout(WRITE_TIMEOUT, async {
        let mut rest = bytes;
        while !rest.is_empty() {
            match s.write(rest).await {
                Ok(n) if n > 0 => rest = rest.get(n..).ok_or(End::Io)?,
                Ok(_) | Err(_) => return Err(End::Io),
            }
        }
        s.flush().await.map_err(|_| End::Io)
    })
    .await
    .map_err(|_| End::Timeout)?
}

#[cfg(test)]
mod tests;
