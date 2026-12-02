//! Session loop tests over a scripted broker, on the mock time driver.
//!
//! The broker side parses what the client writes (so the CONNECT and PUBLISH bytes are
//! checked independently of the encoder) and answers as the test tells it. The harness
//! polls the session with a no-op waker and moves the mock clock 10 ms per step, so every
//! timer in the session is exercised in simulated time.

use super::*;
use crate::signals::CLOCK_LOCK;
use crate::uplink::mqtt::SKIP_MAX;
use crate::uplink::tests::{Single, configure_single};
use embermesh::uplink::{Reconnect, TARGETS_ALL};
use std::boxed::Box;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::string::{String, ToString};
use std::sync::MutexGuard;
use std::task::{Context, Poll, Waker};
use std::vec::Vec;

use embassy_time::MockDriver;
use embedded_io_async::{ErrorKind, ErrorType};

const STEP_MS: u64 = 10;

/// What the client sent in CONNECT, as the broker parsed it.
#[derive(Clone, Debug, PartialEq)]
struct ConnectPkt {
    level: u8,
    flags: u8,
    keepalive: u16,
    client_id: String,
    will_topic: Option<String>,
    will_payload: Option<Vec<u8>>,
    user: Option<String>,
    password: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
enum Ev {
    Dial {
        host: String,
        port: u16,
        wire: Wire,
        ca: Vec<u8>,
    },
    DialFailed,
    Connect(ConnectPkt),
    Publish {
        topic: String,
        payload: Vec<u8>,
        retain: bool,
    },
    PingReq,
    Disconnect,
    Dropped,
    Upgrade {
        path: String,
    },
    /// A WebSocket pong frame from the client, with its payload.
    Pong(Vec<u8>),
}

/// The scripted network and broker.
struct Net {
    t0: u64,
    ready: bool,
    dial_errors: VecDeque<NetError>,
    /// CONNACK codes for the next CONNECTs; empty means accept, `None` means stay silent.
    connacks: VecDeque<Option<u8>>,
    answer_pings: bool,
    /// Bytes sent right after an accepting CONNACK.
    after_connack: Vec<u8>,
    to_client: VecDeque<u8>,
    from_client: Vec<u8>,
    eof: bool,
    stream: u32,
    events: Vec<(u64, Ev)>,
    /// How long a dial takes before it succeeds or fails.
    dial_delay_ms: u64,
    /// Every write waits one poll before it goes through.
    slow_writes: bool,
    /// Every flush waits one poll before it ends, as a TCP flush waits for the ACK (which
    /// often carries the broker's answer, so the reader sees it first).
    slow_flushes: bool,
    /// Reads dropped before they finished.
    cancelled_reads: u32,
    /// The broker speaks MQTT over WebSocket.
    ws_on: bool,
    /// The broker answers the upgrade with 400.
    ws_refuse: bool,
    /// Where the WebSocket exchange of the current connection stands.
    ws: Ws,
    /// The upgrade request read so far.
    ws_req: Vec<u8>,
    /// Client frame bytes not parsed yet.
    ws_in: Vec<u8>,
}

/// The WebSocket state of the scripted broker.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ws {
    /// Plain MQTT.
    Off,
    /// Waiting for the upgrade request.
    Upgrade,
    /// MQTT in binary frames.
    Framed,
}

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn b64(src: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in src.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl Net {
    fn new() -> Self {
        Self {
            t0: Instant::now().as_millis(),
            ready: true,
            dial_errors: VecDeque::new(),
            connacks: VecDeque::new(),
            answer_pings: true,
            after_connack: Vec::new(),
            to_client: VecDeque::new(),
            from_client: Vec::new(),
            eof: false,
            stream: 0,
            events: Vec::new(),
            dial_delay_ms: 0,
            slow_writes: false,
            slow_flushes: false,
            cancelled_reads: 0,
            ws_on: false,
            ws_refuse: false,
            ws: Ws::Off,
            ws_req: Vec::new(),
            ws_in: Vec::new(),
        }
    }

    /// Sends broker bytes to the client, in a binary frame once upgraded.
    fn reply(&mut self, bytes: &[u8]) {
        if self.ws == Ws::Framed {
            assert!(bytes.len() < 126, "test frames are short");
            self.to_client.extend([0x82, bytes.len() as u8]);
        }
        self.to_client.extend(bytes.iter().copied());
    }

    /// Takes bytes the client wrote: the upgrade request, frames, or plain MQTT.
    fn client_bytes(&mut self, b: &[u8]) {
        match self.ws {
            Ws::Off => {
                self.from_client.extend_from_slice(b);
                self.parse_client();
            }
            Ws::Upgrade => {
                self.ws_req.extend_from_slice(b);
                let Some(p) = self.ws_req.windows(4).position(|w| w == b"\r\n\r\n") else {
                    return;
                };
                let req = String::from_utf8(self.ws_req[..p].to_vec()).expect("ascii request");
                let rest = self.ws_req[p + 4..].to_vec();
                let path = req
                    .strip_prefix("GET ")
                    .and_then(|r| r.split(' ').next())
                    .expect("request line")
                    .to_string();
                let key = req
                    .lines()
                    .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
                    .expect("key");
                assert!(req.contains("Sec-WebSocket-Protocol: mqtt"));
                if self.ws_refuse {
                    self.log(Ev::Upgrade { path });
                    self.to_client
                        .extend(b"HTTP/1.1 400 Bad Request\r\n\r\n".iter().copied());
                    return;
                }
                use sha1::{Digest, Sha1};
                let mut h = Sha1::new();
                h.update(key.as_bytes());
                h.update(WS_GUID);
                let accept = b64(&h.finalize());
                let resp = std::format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
                );
                self.log(Ev::Upgrade { path });
                self.to_client.extend(resp.bytes());
                self.ws = Ws::Framed;
                self.client_bytes(&rest);
            }
            Ws::Framed => {
                self.ws_in.extend_from_slice(b);
                loop {
                    let f = &self.ws_in;
                    if f.len() < 2 {
                        return;
                    }
                    assert!(f[1] & 0x80 != 0, "client frames are masked");
                    let (len, at) = match f[1] & 0x7F {
                        126 if f.len() >= 4 => (usize::from(u16::from_be_bytes([f[2], f[3]])), 4),
                        126 => return,
                        127 => panic!("64-bit length from the client"),
                        n => (usize::from(n), 2),
                    };
                    if f.len() < at + 4 + len {
                        return;
                    }
                    let op = f[0] & 0x0F;
                    let mask = [f[at], f[at + 1], f[at + 2], f[at + 3]];
                    let payload: Vec<u8> = f[at + 4..at + 4 + len]
                        .iter()
                        .zip(mask.iter().cycle())
                        .map(|(b, m)| b ^ m)
                        .collect();
                    self.ws_in.drain(..at + 4 + len);
                    if op == 0x0A {
                        self.log(Ev::Pong(payload));
                        continue;
                    }
                    assert_eq!(op, 2, "binary frames only");
                    self.from_client.extend_from_slice(&payload);
                    self.parse_client();
                }
            }
        }
    }

    fn now(&self) -> u64 {
        Instant::now().as_millis() - self.t0
    }

    fn log(&mut self, e: Ev) {
        let t = self.now();
        self.events.push((t, e));
    }

    /// Parses every complete client packet in `from_client`.
    fn parse_client(&mut self) {
        loop {
            let b = &self.from_client;
            if b.len() < 2 {
                return;
            }
            let (mut len, mut shift, mut i) = (0usize, 0, 1);
            loop {
                let Some(&x) = b.get(i) else { return };
                len |= usize::from(x & 0x7F) << shift;
                shift += 7;
                i += 1;
                if x & 0x80 == 0 {
                    break;
                }
                assert!(i < 5, "client sent a five-byte length");
            }
            if b.len() < i + len {
                return;
            }
            let first = b[0];
            let body: Vec<u8> = b[i..i + len].to_vec();
            self.from_client.drain(..i + len);
            self.client_packet(first, &body);
        }
    }

    fn client_packet(&mut self, first: u8, body: &[u8]) {
        match first >> 4 {
            1 => {
                assert_eq!(first, 0x10);
                let c = parse_connect(body);
                self.log(Ev::Connect(c));
                match self.connacks.pop_front() {
                    None | Some(Some(0)) => {
                        self.reply(&[0x20, 2, 0, 0]);
                        let extra = core::mem::take(&mut self.after_connack);
                        self.reply(&extra);
                    }
                    Some(Some(code)) => self.reply(&[0x20, 2, 0, code]),
                    Some(None) => {}
                }
            }
            3 => {
                assert_eq!(first & 0x06, 0, "QoS 0 only");
                let tl = usize::from(u16::from_be_bytes([body[0], body[1]]));
                let topic = String::from_utf8(body[2..2 + tl].to_vec()).expect("utf8 topic");
                self.log(Ev::Publish {
                    topic,
                    payload: body[2 + tl..].to_vec(),
                    retain: first & 1 != 0,
                });
            }
            12 => {
                assert!(body.is_empty() && first == 0xC0);
                self.log(Ev::PingReq);
                if self.answer_pings {
                    self.reply(&[0xD0, 0]);
                }
            }
            14 => {
                assert!(body.is_empty() && first == 0xE0);
                self.log(Ev::Disconnect);
            }
            t => panic!("unexpected client packet type {t}"),
        }
    }
}

fn parse_connect(b: &[u8]) -> ConnectPkt {
    fn field(b: &[u8], at: &mut usize) -> Vec<u8> {
        let n = usize::from(u16::from_be_bytes([b[*at], b[*at + 1]]));
        let v = b[*at + 2..*at + 2 + n].to_vec();
        *at += 2 + n;
        v
    }
    let s = |v: Vec<u8>| String::from_utf8(v).expect("utf8");
    let mut at = 0;
    assert_eq!(field(b, &mut at), b"MQTT");
    let level = b[6];
    let flags = b[7];
    let keepalive = u16::from_be_bytes([b[8], b[9]]);
    at = 10;
    let client_id = s(field(b, &mut at));
    let (will_topic, will_payload) = if flags & 0x04 != 0 {
        let t = s(field(b, &mut at));
        (Some(t), Some(field(b, &mut at)))
    } else {
        (None, None)
    };
    let user = (flags & 0x80 != 0).then(|| s(field(b, &mut at)));
    let password = (flags & 0x40 != 0).then(|| field(b, &mut at));
    assert_eq!(at, b.len(), "trailing CONNECT bytes");
    ConnectPkt {
        level,
        flags,
        keepalive,
        client_id,
        will_topic,
        will_payload,
        user,
        password,
    }
}

struct TestConn {
    net: Rc<RefCell<Net>>,
    shared: &'static UplinkShared,
}

struct TestStream {
    net: Rc<RefCell<Net>>,
    id: u32,
}

impl SplitStream for TestStream {
    type Reader<'a> = TestReader;
    type Writer<'a> = TestWriter;

    fn split(&mut self) -> (TestReader, TestWriter) {
        (
            TestReader {
                net: self.net.clone(),
                id: self.id,
            },
            TestWriter {
                net: self.net.clone(),
                id: self.id,
                yielded: false,
                flush_yielded: false,
            },
        )
    }
}

impl Drop for TestStream {
    fn drop(&mut self) {
        let mut n = self.net.borrow_mut();
        if n.stream == self.id {
            n.log(Ev::Dropped);
        }
    }
}

struct TestReader {
    net: Rc<RefCell<Net>>,
    id: u32,
}

/// Counts a read dropped before it finished.
struct ReadGuard {
    net: Rc<RefCell<Net>>,
    done: bool,
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        if !self.done {
            self.net.borrow_mut().cancelled_reads += 1;
        }
    }
}

impl ErrorType for TestReader {
    type Error = ErrorKind;
}

impl Read for TestReader {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ErrorKind> {
        let mut guard = ReadGuard {
            net: self.net.clone(),
            done: false,
        };
        let r = poll_fn(|_| {
            let mut n = self.net.borrow_mut();
            if n.stream != self.id {
                return Poll::Ready(Err(ErrorKind::NotConnected));
            }
            if n.to_client.is_empty() {
                return if n.eof {
                    Poll::Ready(Ok(0))
                } else {
                    Poll::Pending
                };
            }
            let k = buf.len().min(n.to_client.len());
            for (d, s) in buf.iter_mut().zip(n.to_client.drain(..k)) {
                *d = s;
            }
            Poll::Ready(Ok(k))
        })
        .await;
        guard.done = true;
        r
    }
}

struct TestWriter {
    net: Rc<RefCell<Net>>,
    id: u32,
    yielded: bool,
    flush_yielded: bool,
}

impl Service for TestWriter {}

impl ErrorType for TestWriter {
    type Error = ErrorKind;
}

impl Write for TestWriter {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, ErrorKind> {
        // With slow writes, every write waits one poll first.
        poll_fn(|_| {
            if self.net.borrow().slow_writes && !self.yielded {
                self.yielded = true;
                Poll::Pending
            } else {
                self.yielded = false;
                Poll::Ready(())
            }
        })
        .await;
        let mut n = self.net.borrow_mut();
        if n.stream != self.id || n.eof {
            return Err(ErrorKind::BrokenPipe);
        }
        // A short write, as a TCP send buffer gives.
        let k = buf.len().min(100);
        n.client_bytes(&buf[..k]);
        Ok(k)
    }

    async fn flush(&mut self) -> Result<(), ErrorKind> {
        // With slow flushes, every flush waits one poll first.
        poll_fn(|_| {
            if self.net.borrow().slow_flushes && !self.flush_yielded {
                self.flush_yielded = true;
                Poll::Pending
            } else {
                self.flush_yielded = false;
                Poll::Ready(())
            }
        })
        .await;
        Ok(())
    }
}

impl Connector for TestConn {
    type Stream<'a> = TestStream;

    async fn wait_ready(&mut self) {
        poll_fn(|_| {
            if self.net.borrow().ready {
                self.shared.set_wifi_ready(true);
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    fn is_ready(&self) -> bool {
        self.net.borrow().ready
    }

    async fn connect(
        &mut self,
        host: &str,
        port: u16,
        wire: Wire,
        ca: &[u8],
    ) -> Result<TestStream, NetError> {
        let delay = {
            let mut n = self.net.borrow_mut();
            n.log(Ev::Dial {
                host: host.to_string(),
                port,
                wire,
                ca: ca.to_vec(),
            });
            n.dial_delay_ms
        };
        if delay > 0 {
            Timer::after(Duration::from_millis(delay)).await;
        }
        let mut n = self.net.borrow_mut();
        if let Some(e) = n.dial_errors.pop_front() {
            n.log(Ev::DialFailed);
            return Err(e);
        }
        n.stream += 1;
        n.ws = if n.ws_on { Ws::Upgrade } else { Ws::Off };
        n.ws_req.clear();
        n.ws_in.clear();
        n.to_client.clear();
        n.from_client.clear();
        n.eof = false;
        Ok(TestStream {
            net: self.net.clone(),
            id: n.stream,
        })
    }
}

struct Rig {
    net: Rc<RefCell<Net>>,
    shared: &'static UplinkShared,
    _g: MutexGuard<'static, ()>,
}

fn cfg(host: &str, user: &str, password: &str) -> Single {
    crate::uplink::tests::config(host, user, password)
}

impl Rig {
    fn new(config: Option<Single>) -> Self {
        let g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared: &'static UplinkShared = Box::leak(Box::new(UplinkShared::new()));
        if let Some(c) = config {
            configure_single(shared, &c, Reconnect::Wifi);
        }
        let net = Rc::new(RefCell::new(Net::new()));
        Self { net, shared, _g: g }
    }

    fn conn(&self) -> TestConn {
        TestConn {
            net: self.net.clone(),
            shared: self.shared,
        }
    }

    fn events(&self) -> Vec<(u64, Ev)> {
        self.net.borrow().events.clone()
    }

    fn times(&self, pred: impl Fn(&Ev) -> bool) -> Vec<u64> {
        self.events()
            .into_iter()
            .filter(|(_, e)| pred(e))
            .map(|(t, _)| t)
            .collect()
    }

    fn now(&self) -> u64 {
        self.net.borrow().now()
    }

    fn net(&self) -> std::cell::RefMut<'_, Net> {
        self.net.borrow_mut()
    }
}

/// Polls `f` while moving the mock clock `ms` forward in steps.
fn advance<F: Future>(mut f: Pin<&mut F>, ms: u64) {
    let mut cx = Context::from_waker(Waker::noop());
    let _ = f.as_mut().poll(&mut cx);
    for _ in 0..ms / STEP_MS {
        MockDriver::get().advance(Duration::from_millis(STEP_MS));
        let _ = f.as_mut().poll(&mut cx);
    }
}

fn is_dial(e: &Ev) -> bool {
    matches!(e, Ev::Dial { .. })
}

fn status(payload: &[u8], retain: bool) -> Ev {
    Ev::Publish {
        topic: "meshcore/XXX/AB/status".into(),
        payload: payload.to_vec(),
        retain,
    }
}

fn gaps(t: &[u64]) -> Vec<u64> {
    t.windows(2).map(|w| w[1] - w[0]).collect()
}

/// A counting random source.
struct TestRng(u8);

impl meshcore::rng::Rng for TestRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for d in dest {
            self.0 = self.0.wrapping_mul(29).wrapping_add(7);
            *d = self.0;
        }
    }
}

/// The session of slot 0.
async fn run0(c: &mut TestConn, shared: &UplinkShared, bufs: &mut MqttBufs) -> ! {
    run(0, c, &mut TestRng(1), shared, bufs).await
}

/// Within one step plus one read slice of `want`.
fn near(got: u64, want: u64) -> bool {
    got >= want && got <= want + 120
}

#[test]
fn connects_sends_connect_online_and_drains_the_queue() {
    let rig = Rig::new(Some(cfg("broker.lan", "obs", "s3cret-pw")));
    rig.net().ready = false;
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    {
        let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
        advance(f.as_mut(), 0);
        assert_eq!(rig.shared.slot_state(0), SlotState::Waiting);
        // Queued while down: flushed after the online status, in order.
        assert!(rig.shared.publish(TARGETS_ALL, TopicKind::Packets, b"p1"));
        assert!(rig.shared.publish(TARGETS_ALL, TopicKind::Status, b"s1"));
        assert!(rig.shared.publish(TARGETS_ALL, TopicKind::Packets, b"p2"));
        rig.net().ready = true;
        advance(f.as_mut(), 1000);
        assert!(rig.shared.link().mqtt_connected);
        assert!(rig.shared.take_news().connected != 0);
        // Published while up: goes out within a read slice.
        assert!(rig.shared.publish(TARGETS_ALL, TopicKind::Packets, b"p3"));
        advance(f.as_mut(), 200);
    }
    let ev: Vec<Ev> = rig.events().into_iter().map(|(_, e)| e).collect();
    assert_eq!(
        ev[0],
        Ev::Dial {
            host: "broker.lan".into(),
            port: 8883,
            wire: Wire::Tls { verify: false },
            ca: Vec::new()
        }
    );
    assert_eq!(
        ev[1],
        Ev::Connect(ConnectPkt {
            level: 4,
            // user, password, will retain, will, clean session; will QoS 0
            flags: 0xE6,
            keepalive: 60,
            client_id: "Observer-AB".into(),
            will_topic: Some("meshcore/XXX/AB/status".into()),
            will_payload: Some(br#"{"status":"offline"}"#.to_vec()),
            user: Some("obs".into()),
            password: Some(b"s3cret-pw".to_vec()),
        })
    );
    let pkt = |p: &[u8]| Ev::Publish {
        topic: "meshcore/XXX/AB/packets".into(),
        payload: p.to_vec(),
        retain: false,
    };
    // (The stream is dropped with the test's future at the end.)
    assert_eq!(
        ev[2..7],
        [
            status(br#"{"status":"online"}"#, true),
            pkt(b"p1"),
            status(b"s1", false),
            pkt(b"p2"),
            pkt(b"p3"),
        ]
    );
    // The password went out in CONNECT and is no longer in the buffer.
    assert!(!bufs.tx.windows(9).any(|w| w == b"s3cret-pw"));
    assert!(!std::format!("{bufs:?}").contains("s3cret"));
}

#[test]
fn password_without_user_is_not_sent() {
    let rig = Rig::new(Some(cfg("h", "", "pw")));
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 200);
    let Some((_, Ev::Connect(c))) = rig.events().get(1).cloned() else {
        panic!("no CONNECT: {:?}", rig.events());
    };
    assert_eq!(c.flags, 0x26);
    assert_eq!((c.user, c.password), (None, None));
}

#[test]
fn verify_ca_mode_passes_the_ca() {
    let mut c = cfg("h", "", "");
    // TLS byte 2: TLS with the certificate check.
    c.b0.verify_ca = true;
    c.b0.port = 1883;
    let rig = Rig::new(Some(c));
    rig.shared.set_ca(b"-----BEGIN CERTIFICATE-----");
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 100);
    assert_eq!(
        rig.events()[0].1,
        Ev::Dial {
            host: "h".into(),
            port: 1883,
            wire: Wire::Tls { verify: true },
            ca: b"-----BEGIN CERTIFICATE-----".to_vec()
        }
    );
}

#[test]
fn pings_45_s_after_the_last_send() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 100);
    let online = rig.times(|e| matches!(e, Ev::Publish { .. }))[0];
    advance(f.as_mut(), 140_000);
    let pings = rig.times(|e| *e == Ev::PingReq);
    assert_eq!(pings.len(), 3, "{pings:?}");
    assert!(near(pings[0], online + 45_000), "{pings:?}");
    for g in gaps(&pings) {
        assert!((45_000..=45_120).contains(&g), "{pings:?}");
    }
    // A publish does not hold the ping off: the broker last spoke with the last PINGRESP, and
    // 45 s of its silence ask again.
    let last = *pings.last().expect("pinged");
    let before = rig.now();
    assert!(rig.shared.publish(TARGETS_ALL, TopicKind::Packets, b"x"));
    advance(f.as_mut(), 50_000);
    let pings = rig.times(|e| *e == Ev::PingReq);
    let next = pings.iter().copied().find(|&t| t > before).expect("pinged");
    assert!(near(next, last + 45_000), "{pings:?} after {last}");
    // Still the one session.
    assert_eq!(rig.times(is_dial).len(), 1);
}

#[test]
fn a_silent_broker_is_pinged_while_the_node_publishes() {
    // The broker keeps the socket open but sends nothing more after CONNACK, not even a
    // PINGRESP; the node publishes every 10 s, so the link is never idle.
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().answer_pings = false;
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 100);
    let connack = rig.times(|e| matches!(e, Ev::Connect(_)))[0];
    for i in 0..9u8 {
        assert!(rig.shared.publish(TARGETS_ALL, TopicKind::Packets, &[i]));
        advance(f.as_mut(), 10_000);
    }
    let pings = rig.times(|e| *e == Ev::PingReq);
    assert_eq!(pings.len(), 1, "{:?}", rig.events());
    assert!(near(pings[0], connack + 45_000), "{pings:?}");
    // Unanswered: the session ends 30 s later and the node reconnects.
    let dropped = rig.times(|e| *e == Ev::Dropped);
    assert_eq!(dropped.len(), 1, "{:?}", rig.events());
    assert!(near(dropped[0], pings[0] + 30_000), "{dropped:?}");
    assert!(!rig.shared.link().mqtt_connected || rig.times(is_dial).len() == 2);
}

#[test]
fn unanswered_ping_ends_the_session() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().answer_pings = false;
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 80_000);
    let ping = rig.times(|e| *e == Ev::PingReq)[0];
    let dropped = rig.times(|e| *e == Ev::Dropped)[0];
    assert!(near(dropped, ping + 30_000), "{:?}", rig.events());
    let ev: Vec<Ev> = rig.events().into_iter().map(|(_, e)| e).collect();
    let i = ev.iter().position(|e| *e == Ev::Dropped).expect("dropped");
    assert_eq!(
        ev[i - 2..=i],
        [
            status(br#"{"status":"offline"}"#, true),
            Ev::Disconnect,
            Ev::Dropped
        ]
    );
    // Reconnects after the first backoff step.
    let dials = rig.times(is_dial);
    assert_eq!(dials.len(), 2);
    assert!(near(dials[1], dropped + 5_000), "{dials:?}");
}

#[test]
fn connack_timeout_backs_off() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().connacks = [None, None, None].into();
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 55_000);
    let dials = rig.times(is_dial);
    let drops = rig.times(|e| *e == Ev::Dropped);
    // Dropped 5 s after each CONNECT, then 5, 10, 20 s of backoff.
    for (d, x) in dials.iter().zip(&drops) {
        assert!(near(*x, d + 5_000), "{dials:?} {drops:?}");
    }
    assert_eq!(dials.len(), 4, "{dials:?}");
    let g = gaps(&dials);
    assert!(near(g[0], 10_000) && near(g[1], 15_000) && near(g[2], 25_000));
    // No goodbye without a session: nothing is published before the fourth CONNECT,
    // which is accepted.
    let publishes = rig.times(|e| matches!(e, Ev::Publish { .. }));
    assert!(publishes.iter().all(|&t| t >= dials[3]), "{publishes:?}");
    assert!(
        rig.events()
            .iter()
            .any(|(_, e)| *e == status(br#"{"status":"online"}"#, true))
    );
    assert!(rig.shared.link().mqtt_connected);
}

#[test]
fn wrong_password_backs_off_to_300_s() {
    let rig = Rig::new(Some(cfg("h", "obs", "wrong")));
    rig.net().connacks = std::iter::repeat_n(Some(5), 20).collect();
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 1_000_000);
    let dials = rig.times(is_dial);
    let g = gaps(&dials);
    let want = [5, 10, 20, 40, 80, 160, 300, 300];
    assert!(g.len() >= want.len(), "{g:?}");
    for (got, w) in g.iter().zip(want) {
        assert!(near(*got, w * 1000), "{g:?}");
    }
    assert!(!rig.shared.link().mqtt_connected);
    // Each refusal drops the stream; no goodbye.
    assert!(!rig.events().iter().any(|(_, e)| *e == Ev::Disconnect));

    // A new password ends the wait at once and starts the backoff over.
    let t = rig.now();
    rig.net().connacks.clear();
    configure_single(rig.shared, &cfg("h", "obs", "right"), Reconnect::Mqtt);
    advance(f.as_mut(), 200);
    let dials = rig.times(is_dial);
    assert!(*dials.last().expect("dialled") <= t + 20);
    assert!(rig.shared.link().mqtt_connected);
}

#[test]
fn backoff_restarts_only_after_a_proven_session() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().connacks = [Some(5), Some(5), Some(0)].into();
    rig.net().answer_pings = false;
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 16_000);
    assert!(rig.shared.link().mqtt_connected);
    // Accepted, then closed at once: not proven, so the backoff goes on to 20 s.
    rig.net().eof = true;
    let closed = rig.now();
    advance(f.as_mut(), 25_000);
    let dials = rig.times(is_dial);
    assert_eq!(dials.len(), 4, "{dials:?}");
    assert!(near(dials[3], closed + 20_000), "{dials:?} closed {closed}");
    assert!(rig.shared.link().mqtt_connected);
    // Up for 60 s (no PINGRESP needed): proven, so the next wait is 5 s.
    advance(f.as_mut(), 62_000);
    assert!(rig.shared.link().mqtt_connected);
    rig.net().eof = true;
    let closed = rig.now();
    advance(f.as_mut(), 6_000);
    let dials = rig.times(is_dial);
    assert_eq!(dials.len(), 5, "{dials:?}");
    assert!(near(dials[4], closed + 5_000), "{dials:?} closed {closed}");
}

#[test]
fn a_pingresp_read_before_the_flush_ends_answers_the_ping() {
    // Over TCP the PINGRESP arrives with the ACK the flush of the PINGREQ waits for, so the
    // reader takes it before the write returns. The session must count it as the answer.
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().slow_flushes = true;
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 200_000);
    let pings = rig.times(|e| *e == Ev::PingReq);
    assert!(pings.len() >= 4, "{pings:?}");
    for g in gaps(&pings) {
        assert!((45_000..=45_120).contains(&g), "{pings:?}");
    }
    assert!(
        rig.times(|e| *e == Ev::Dropped).is_empty(),
        "{:?}",
        rig.events()
    );
    assert_eq!(rig.times(is_dial).len(), 1);
    assert!(rig.shared.link().mqtt_connected);
}

#[test]
fn a_pingresp_proves_the_session() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().connacks = [Some(5), Some(0)].into();
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 6_000);
    assert!(rig.shared.link().mqtt_connected);
    // Past the first ping (45 s) and its answer, short of 60 s.
    advance(f.as_mut(), 46_000);
    assert_eq!(rig.times(|e| *e == Ev::PingReq).len(), 1);
    rig.net().eof = true;
    let closed = rig.now();
    advance(f.as_mut(), 6_000);
    let dials = rig.times(is_dial);
    assert_eq!(dials.len(), 3, "{dials:?}");
    // 5 s, not the 10 s the refusal before would have led to.
    assert!(near(dials[2], closed + 5_000), "{dials:?} closed {closed}");
}

#[test]
fn an_unsolicited_pingresp_proves_nothing() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().connacks = [Some(5), Some(0)].into();
    // The broker sends a PINGRESP nobody asked for, right after it accepts.
    rig.net().after_connack = std::vec![0xD0, 0];
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 6_000);
    assert!(rig.shared.link().mqtt_connected);
    // Closed before the first ping and short of 60 s: not proven.
    advance(f.as_mut(), 10_000);
    assert!(rig.times(|e| *e == Ev::PingReq).is_empty());
    rig.net().eof = true;
    let closed = rig.now();
    advance(f.as_mut(), 11_000);
    let dials = rig.times(is_dial);
    assert_eq!(dials.len(), 3, "{dials:?}");
    // 10 s, after the 5 s of the refusal before: the backoff went on.
    assert!(near(dials[2], closed + 10_000), "{dials:?} closed {closed}");
}

#[test]
fn queue_is_drained_before_the_session_is_reported_up() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    // Writes take a poll each, so the drain spans many polls.
    rig.net().slow_writes = true;
    rig.net().ready = false;
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    let mut cx = Context::from_waker(Waker::noop());
    let _ = f.as_mut().poll(&mut cx);
    for i in 0..PUB_QUEUE_LEN {
        assert!(
            rig.shared
                .publish(TARGETS_ALL, TopicKind::Packets, &[b'0' + i as u8])
        );
    }
    rig.net().ready = true;
    let mut polls = 0;
    while !rig.shared.link().mqtt_connected {
        let _ = f.as_mut().poll(&mut cx);
        MockDriver::get().advance(Duration::from_millis(STEP_MS));
        polls += 1;
        assert!(polls < 1_000, "never came up");
    }
    // Online and all eight stale packets went out first; the queue is empty, so the
    // role's connect-time status and advert fit.
    let published = rig.times(|e| matches!(e, Ev::Publish { .. })).len();
    assert_eq!(published, 1 + PUB_QUEUE_LEN);
    assert_eq!(rig.shared.queued(), 0);
    assert!(polls > PUB_QUEUE_LEN);
    assert!(
        rig.shared
            .publish(TARGETS_ALL, TopicKind::Status, b"status")
    );
    assert!(
        rig.shared
            .publish(TARGETS_ALL, TopicKind::Packets, b"advert")
    );
}

#[test]
fn reads_are_never_cancelled_while_the_session_lives() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    // Traffic in both directions: publishes and answered pings over 100 s.
    for i in 0..10u8 {
        assert!(rig.shared.publish(TARGETS_ALL, TopicKind::Packets, &[i]));
        advance(f.as_mut(), 10_000);
    }
    advance(f.as_mut(), 50_000);
    assert!(!rig.times(|e| *e == Ev::PingReq).is_empty());
    assert_eq!(rig.times(is_dial).len(), 1);
    assert_eq!(rig.net().cancelled_reads, 0);
    // Ending the session drops the pending read with the stream, and only then.
    configure_single(rig.shared, &cfg("h", "", ""), Reconnect::Wifi);
    advance(f.as_mut(), 300);
    assert_eq!(rig.net().cancelled_reads, 1);
    assert_eq!(rig.times(is_dial).len(), 2);
}

#[test]
fn config_change_during_a_failing_connect_retries_at_once() {
    let rig = Rig::new(Some(cfg("old", "", "")));
    rig.net().dial_delay_ms = 3_000;
    rig.net().dial_errors = [NetError::Connect].into();
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 1_000);
    configure_single(rig.shared, &cfg("new", "", ""), Reconnect::Mqtt);
    advance(f.as_mut(), 2_500);
    let ev = rig.events();
    let dials: Vec<(u64, String)> = ev
        .iter()
        .filter_map(|(t, e)| match e {
            Ev::Dial { host, .. } => Some((*t, host.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(dials.len(), 2, "{ev:?}");
    assert_eq!(dials[1].1, "new");
    // Right after the failure at 3 s, not 5 s of backoff later.
    assert!(near(dials[1].0, 3_000), "{dials:?}");
}

#[test]
fn config_change_reconnects_with_a_goodbye() {
    let rig = Rig::new(Some(cfg("old", "", "")));
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 1_000);
    // A change without reconnect leaves the session alone.
    configure_single(rig.shared, &cfg("ignored", "", ""), Reconnect::None);
    advance(f.as_mut(), 1_000);
    assert_eq!(rig.times(is_dial).len(), 1);
    let t = rig.now();
    configure_single(rig.shared, &cfg("new", "", ""), Reconnect::Mqtt);
    advance(f.as_mut(), 1_000);
    let ev = rig.events();
    let tail: Vec<Ev> = ev
        .iter()
        .filter(|(at, _)| *at >= t)
        .map(|(_, e)| e.clone())
        .collect();
    assert_eq!(tail[0], status(br#"{"status":"offline"}"#, true));
    assert_eq!(tail[1], Ev::Disconnect);
    assert_eq!(tail[2], Ev::Dropped);
    assert!(matches!(&tail[3], Ev::Dial { host, .. } if host == "new"));
    // Reconnects at once, without a backoff wait.
    let dials = rig.times(is_dial);
    assert!(near(dials[1], t), "{dials:?} from {t}");
    assert!(rig.shared.link().mqtt_connected);
}

#[test]
fn network_drop_ends_the_session_with_a_goodbye_and_waits() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 1_000);
    rig.net().ready = false;
    rig.shared.set_wifi_ready(false);
    advance(f.as_mut(), 60_000);
    assert!(!rig.shared.link().mqtt_connected);
    let ev: Vec<Ev> = rig.events().into_iter().map(|(_, e)| e).collect();
    assert_eq!(
        ev[ev.len() - 3..],
        [
            status(br#"{"status":"offline"}"#, true),
            Ev::Disconnect,
            Ev::Dropped
        ]
    );
    assert_eq!(rig.times(is_dial).len(), 1);
    rig.net().ready = true;
    advance(f.as_mut(), 6_000);
    assert_eq!(rig.times(is_dial).len(), 2);
    assert!(rig.shared.link().mqtt_connected);
}

#[test]
fn no_host_waits_10_s_or_for_a_change() {
    let rig = Rig::new(None);
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 25_000);
    assert!(rig.events().is_empty());
    // Configured, but with no host: still nothing.
    configure_single(rig.shared, &cfg("", "", ""), Reconnect::Mqtt);
    advance(f.as_mut(), 25_000);
    assert!(rig.events().is_empty());
    // A host set without a reconnect is picked up by the 10 s look.
    configure_single(rig.shared, &cfg("h", "", ""), Reconnect::None);
    let t = rig.now();
    advance(f.as_mut(), 11_000);
    let dials = rig.times(is_dial);
    assert_eq!(dials.len(), 1);
    assert!(dials[0] > t && dials[0] <= t + 10_020, "{dials:?} from {t}");
}

#[test]
fn dial_failures_back_off() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().dial_errors = [NetError::Dns, NetError::Connect, NetError::Tls].into();
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 40_000);
    let dials = rig.times(is_dial);
    assert_eq!(dials.len(), 4);
    let g = gaps(&dials);
    assert!(
        near(g[0], 5_000) && near(g[1], 10_000) && near(g[2], 20_000),
        "{g:?}"
    );
    assert!(rig.shared.link().mqtt_connected);
}

#[test]
fn hostile_broker_bytes_end_the_session() {
    let cases: [&[u8]; 5] = [
        // A second CONNACK.
        &[0x20, 2, 0, 0],
        // A client-only packet type.
        &[0xC0, 0],
        // Over the length cap.
        &[0x30, 0xFF, 0xFF, 0xFF, 0x7F],
        // Five length bytes.
        &[0x30, 0x80, 0x80, 0x80, 0x80, 0x01],
        // Reserved type.
        &[0xF0, 0],
    ];
    for bytes in cases {
        let rig = Rig::new(Some(cfg("h", "", "")));
        rig.net().after_connack = bytes.to_vec();
        let mut conn = rig.conn();
        let mut bufs = Box::new(MqttBufs::new());
        let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
        advance(f.as_mut(), 1_000);
        assert!(
            rig.events().iter().any(|(_, e)| *e == Ev::Dropped),
            "{bytes:02X?}: {:?}",
            rig.events()
        );
    }
}

#[test]
fn ignored_broker_packets_keep_the_session() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    // An unsolicited QoS 1 PUBLISH, a SUBACK and the largest skippable body.
    let mut extra = std::vec![0x32, 7, 0, 1, b't', 0, 1, b'h', b'i', 0x90, 2, 0, 1];
    extra.push(0x30);
    extra.extend([0x80, 0x20]); // 4096
    extra.extend(std::vec![0u8; SKIP_MAX as usize]);
    rig.net().after_connack = extra;
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 3_000);
    assert!(!rig.events().iter().any(|(_, e)| *e == Ev::Dropped));
    assert!(rig.shared.link().mqtt_connected);
}

#[test]
fn packet_before_connack_is_refused() {
    let rig = Rig::new(Some(cfg("h", "", "")));
    rig.net().connacks = [None].into();
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 100);
    rig.net().to_client.extend([0xD0, 0]);
    advance(f.as_mut(), 100);
    let drops = rig.times(|e| *e == Ev::Dropped);
    assert_eq!(drops.len(), 1);
    assert!(drops[0] < 1_000);
}

#[test]
fn bad_client_id_is_an_encode_failure_not_a_panic() {
    let mut c = cfg("h", "", "");
    c.common.client_id.clear();
    let _ = c.common.client_id.push_str("a\0b");
    let rig = Rig::new(Some(c));
    let mut conn = rig.conn();
    let mut bufs = Box::new(MqttBufs::new());
    let mut f = pin!(run0(&mut conn, rig.shared, &mut bufs));
    advance(f.as_mut(), 6_000);
    // Nothing sent; dropped and retried after the backoff.
    assert!(
        !rig.events()
            .iter()
            .any(|(_, e)| matches!(e, Ev::Connect(_)))
    );
    assert_eq!(rig.times(is_dial).len(), 2);
}

#[test]
fn mqtt_bufs_new_is_blank() {
    let b = MqttBufs::default();
    assert!(b.tx.iter().all(|&x| x == 0));
    assert_eq!(b.drain.len, 0);
    assert!(b.token.iter().all(|&x| x == 0));
    assert!(b.common.status_topic.is_empty());
    assert!(!b.cfg.enabled);
}

mod multi;
