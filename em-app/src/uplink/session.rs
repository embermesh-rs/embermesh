//! The MQTT session loop and the connection abstraction the firmware implements.
//!
//! One session: wait for the network; with no broker host configured, look again in 10 s;
//! connect; send CONNECT (clean session, keepalive 60 s, a retained `{"status":"offline"}`
//! will on the status topic, user name and password if set) and wipe the transmit buffer;
//! wait at most 5 s for CONNACK; publish a retained `{"status":"online"}`; send what is
//! already queued; only then report the session up (so the role finds room in the queue
//! for its connect-time status and advert). While up, the queue is checked every 100 ms and
//! PINGREQ goes out 45 s after the last send. The session ends on an error, a configuration
//! change or the network going down; then it publishes a retained offline status and
//! DISCONNECT as best it can.
//!
//! Reading and writing run side by side on the two halves of a [`SplitStream`]: one read is
//! always pending and is never dropped while the session lives, so the stream does not have
//! to survive a cancelled read (a TLS read cannot).
//!
//! Retries: a failed connect, CONNACK or session waits out the [`Backoff`] (5 s doubling to
//! 300 s). The backoff restarts only once a session has proven itself (a PINGRESP, or 60 s
//! up), so a broker that accepts and then drops the connection at once still backs off. A
//! configuration change restarts it too, and reconnects at once (it also cuts short a
//! backoff or no-host wait).
//!
//! Every step has an upper bound so a stalled network cannot hang the task: connect 30 s,
//! each write 10 s, a PINGRESP 30 s, the goodbye 2 s.

use core::cell::Cell;
use core::convert::Infallible;
use core::fmt;
use core::ops::Range;

use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embedded_io_async::{Read, Write};
use embermesh::uplink::{CA_MAX, ObserverCreds, TlsMode, TopicKind, UplinkConfig};
use heapless::{String as HString, Vec as HVec};
use zeroize::Zeroize;

use super::mqtt::{self, Connect, DISCONNECT, Decoder, PINGREQ, Packet, Will};
use super::{Backoff, PUB_QUEUE_LEN, PubMsg, UplinkShared};

/// MQTT keepalive announced in CONNECT, in seconds.
pub const KEEPALIVE_SECS: u16 = 60;
/// The retained status published after CONNACK.
pub const ONLINE: &[u8] = br#"{"status":"online"}"#;
/// The retained status of the will and of a clean session end.
pub const OFFLINE: &[u8] = br#"{"status":"offline"}"#;

/// Wait before looking again when no broker host is set.
const NO_HOST_RETRY: Duration = Duration::from_secs(10);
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
/// Upper bound on writing one packet.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on the offline status and DISCONNECT at the end of a session.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);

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

/// The session's buffers, kept in static memory.
pub struct MqttBufs {
    /// Outgoing packets; wiped after CONNECT.
    pub tx: [u8; 1280],
    /// Incoming packets.
    pub rx: [u8; 256],
    /// The message being sent.
    pub drain: PubMsg,
    /// The configuration of the current session.
    pub cfg: UplinkConfig,
    /// The session's copy of the CA, taken before each [`TlsMode::VerifyCa`] connect (the
    /// shared copy cannot stay locked across the handshake).
    pub ca: HVec<u8, CA_MAX>,
}

impl MqttBufs {
    /// Empty buffers, for a `static`.
    pub const fn new() -> Self {
        Self {
            tx: [0; 1280],
            rx: [0; 256],
            drain: PubMsg::EMPTY,
            cfg: UplinkConfig {
                creds: ObserverCreds::BLANK,
                packets_topic: HString::new(),
                status_topic: HString::new(),
                client_id: HString::new(),
            },
            ca: HVec::new(),
        }
    }
}

impl Default for MqttBufs {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MqttBufs {
    /// Shows the configuration (which redacts its secrets) and buffer sizes, never the
    /// buffer contents.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttBufs")
            .field("tx", &self.tx.len())
            .field("rx", &self.rx.len())
            .field("cfg", &self.cfg)
            .field("ca", &self.ca.len())
            .finish_non_exhaustive()
    }
}

/// Why a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The connector could not connect.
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
    /// The configuration changed.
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
    /// A write is under way (cleared when it completes): if the session ends now, a packet
    /// may be half sent and no goodbye can follow it.
    writing: Cell<bool>,
}

/// Runs the uplink of broker `slot` forever: waits for the network, connects, publishes the
/// queue, keeps the session alive, and retries with [`super::Backoff`] after a failure. Only
/// slot 0 runs a session for now; the other slots park.
pub async fn uplink_run<C: Connector>(
    slot: usize,
    c: &mut C,
    shared: &'static UplinkShared,
    bufs: &'static mut MqttBufs,
) -> ! {
    if slot != 0 {
        core::future::pending::<()>().await;
    }
    run(c, shared, bufs).await
}

/// [`uplink_run`] without the `'static` bounds, so tests can look at the buffers afterwards.
async fn run<C: Connector>(c: &mut C, shared: &UplinkShared, bufs: &mut MqttBufs) -> ! {
    let mut backoff = Backoff::new();
    loop {
        c.wait_ready().await;
        let generation = shared.snapshot_legacy(&mut bufs.cfg);
        if generation == 0 || ObserverCreds::field_str(&bufs.cfg.creds.mqtt_host).is_empty() {
            pause(shared, NO_HOST_RETRY).await;
            continue;
        }
        if !c.is_ready() {
            // The network dropped again already; a short wait keeps a connector whose
            // `wait_ready` returns early from spinning.
            Timer::after(POLL_TICK).await;
            continue;
        }
        let end = session(c, shared, bufs, generation, &mut backoff).await;
        shared.set_mqtt_up(false);
        match end {
            End::ConfigChanged => ::log::info!("uplink: configuration changed, reconnecting"),
            End::Refused(code) => ::log::warn!("uplink: broker refused the connection ({code})"),
            e => ::log::warn!("uplink: session ended: {e:?}"),
        }
        // A new configuration deserves a fresh start, whatever ended the session.
        if shared.cfg_gen() != generation {
            backoff.reset();
            continue;
        }
        let secs = backoff.next();
        if pause(shared, Duration::from_secs(u64::from(secs))).await {
            backoff.reset();
        }
    }
}

/// Waits `d`, or less if the configuration changes; `true` if it changed.
async fn pause(shared: &UplinkShared, d: Duration) -> bool {
    matches!(
        select(Timer::after(d), shared.changed()).await,
        Either::Second(())
    )
}

/// One connection from connect to goodbye.
async fn session<C: Connector>(
    c: &mut C,
    shared: &UplinkShared,
    bufs: &mut MqttBufs,
    generation: u32,
    backoff: &mut Backoff,
) -> End {
    let MqttBufs {
        tx,
        rx,
        drain,
        cfg,
        ca,
    } = bufs;
    let host = ObserverCreds::field_str(&cfg.creds.mqtt_host);
    let port = cfg.creds.mqtt_port;
    let tls = cfg.creds.tls_mode();
    ca.clear();
    if tls == TlsMode::VerifyCa {
        shared.ca(&mut |pem| {
            // Both hold at most CA_MAX bytes.
            let _ = ca.extend_from_slice(pem);
        });
    }
    ::log::info!("uplink: connecting to {host}:{port} ({tls:?})");
    let wire = Wire::from(tls);
    let mut stream = match with_timeout(CONNECT_TIMEOUT, c.connect(host, port, wire, ca)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return End::Net(e),
        Err(_) => return End::Net(NetError::Timeout),
    };
    let (mut rd, mut wr) = stream.split();

    let sent = send_connect(&mut wr, tx, cfg).await;
    // The CONNECT carried the password: wipe it whether or not the write worked.
    tx.zeroize();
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
    let end = match select(
        reader(&mut rd, rx, rest, dec, &st),
        writer(&mut wr, shared, tx, drain, cfg, generation, backoff, &st),
    )
    .await
    {
        Either::First(e) | Either::Second(e) => e,
    };
    shared.set_mqtt_up(false);
    // Best effort: the broker drops the will on DISCONNECT, so say offline first. Not after
    // a write was cut off: the broker would read the goodbye as the rest of that packet.
    if !st.writing.get() {
        let idle = Cell::new(false);
        let _ = with_timeout(GOODBYE_TIMEOUT, async {
            publish(&mut wr, tx, cfg.status_topic.as_str(), OFFLINE, true, &idle).await?;
            write_tracked(&mut wr, &DISCONNECT, &idle).await
        })
        .await;
    }
    end
}

/// Encodes and sends CONNECT.
async fn send_connect<S: Write>(s: &mut S, tx: &mut [u8], cfg: &UplinkConfig) -> Result<(), End> {
    let user = ObserverCreds::field_str(&cfg.creds.mqtt_user);
    let pw = &cfg.creds.mqtt_password;
    let pw = &pw[..pw.iter().position(|&b| b == 0).unwrap_or(pw.len())];
    let has_user = !user.is_empty();
    let connect = Connect {
        client_id: cfg.client_id.as_str(),
        keepalive_secs: KEEPALIVE_SECS,
        clean_session: true,
        will: Some(Will {
            topic: cfg.status_topic.as_str(),
            payload: OFFLINE,
            retain: true,
        }),
        user: has_user.then_some(user),
        // MQTT 3.1.1 allows a password only with a user name.
        password: (has_user && !pw.is_empty()).then_some(pw),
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
        if let Err(e) = absorb(&mut dec, &rx[..n], st) {
            return e;
        }
    }
}

/// The write side of a live session; returns why it stopped.
#[allow(clippy::too_many_arguments)] // The split borrows of `MqttBufs` plus the session state.
async fn writer<W: Write>(
    wr: &mut W,
    shared: &UplinkShared,
    tx: &mut [u8],
    drain: &mut PubMsg,
    cfg: &UplinkConfig,
    generation: u32,
    backoff: &mut Backoff,
    st: &LiveState,
) -> End {
    let r: Result<Infallible, End> = async {
        publish(wr, tx, cfg.status_topic.as_str(), ONLINE, true, &st.writing).await?;
        let up_at = Instant::now();
        let mut last_send = up_at;
        // Make room before the role hears of the session: it publishes its status and
        // advert then, and a queue full of stale packets would drop them.
        if drain_queue(wr, shared, tx, drain, cfg, &st.writing).await? {
            last_send = Instant::now();
        }
        shared.set_mqtt_up(true);
        ::log::info!("uplink: connected");
        let mut proven = false;
        loop {
            Timer::after(POLL_TICK).await;
            let now = Instant::now();
            if !proven && (st.pong.get() || now.saturating_duration_since(up_at) >= PROVEN_AFTER) {
                backoff.reset();
                proven = true;
            }
            if shared.cfg_gen() != generation {
                return Err(End::ConfigChanged);
            }
            if !shared.link().wifi_ready {
                return Err(End::NotReady);
            }
            if drain_queue(wr, shared, tx, drain, cfg, &st.writing).await? {
                last_send = Instant::now();
            }
            let now = Instant::now();
            if let Some(t) = st.ping_sent.get()
                && now.saturating_duration_since(t) >= PINGRESP_TIMEOUT
            {
                return Err(End::Timeout);
            }
            if now.saturating_duration_since(last_send) >= PING_AFTER {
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

/// Sends what is queued now, at most [`PUB_QUEUE_LEN`] messages; `true` if any went out.
async fn drain_queue<W: Write>(
    wr: &mut W,
    shared: &UplinkShared,
    tx: &mut [u8],
    drain: &mut PubMsg,
    cfg: &UplinkConfig,
    busy: &Cell<bool>,
) -> Result<bool, End> {
    let mut sent = false;
    for _ in 0..PUB_QUEUE_LEN {
        let Some(m) = shared.try_next_publish() else {
            break;
        };
        *drain = m;
        let topic = match drain.topic {
            TopicKind::Packets => cfg.packets_topic.as_str(),
            TopicKind::Status => cfg.status_topic.as_str(),
        };
        sent |= publish(wr, tx, topic, drain.bytes(), false, busy).await?;
    }
    Ok(sent)
}

/// Handles broker packets after CONNACK: PINGRESP clears the outstanding ping, other
/// well-formed packets are ignored, a second CONNACK or bad bytes end the session.
fn absorb(dec: &mut Decoder, mut bytes: &[u8], st: &LiveState) -> Result<(), End> {
    while !bytes.is_empty() {
        let (used, r) = dec.feed(bytes);
        bytes = &bytes[used..];
        match r {
            Ok(None) | Ok(Some(Packet::Skipped { .. })) => {}
            Ok(Some(Packet::PingResp)) => {
                st.ping_sent.set(None);
                st.pong.set(true);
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
