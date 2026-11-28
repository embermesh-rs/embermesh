//! Companion links for the host: an in-memory one for tests and the TCP one.
//!
//! Frame contents are never logged: only the opcode and the length (decision 30, M1).

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use embermesh::link::{CompanionLink, Frame, LinkBusy, LinkEvent};
use meshcore::consts::MAX_FRAME_SIZE;

/// Outbound frames queued before the link reports busy (`CONFIG_ZEPHCORE_TCP_QUEUE_SIZE`).
pub const QUEUE_FRAMES: usize = 32;
/// First TCP port tried for the first node.
pub const DEFAULT_TCP_PORT: u16 = 5000;
/// Sync byte of frames from the app.
pub const SYNC_FROM_APP: u8 = b'<';
/// Sync byte of frames to the app.
pub const SYNC_TO_APP: u8 = b'>';

/// Formats a frame for a log line without its content: opcode and length only.
pub fn frame_summary(frame: &[u8]) -> String {
    match frame.first() {
        Some(op) => format!("op=0x{op:02x} len={}", frame.len()),
        None => "len=0".to_string(),
    }
}

/// An in-memory link driven by the test API (`app_send` / `app_recv`).
#[derive(Debug, Default)]
pub struct MemLink {
    connected: bool,
    rx: VecDeque<Frame>,
    tx: VecDeque<Vec<u8>>,
    events: VecDeque<LinkEvent>,
}

impl MemLink {
    /// A disconnected link.
    pub fn new() -> Self {
        Self::default()
    }

    /// The app connects.
    pub fn connect(&mut self) {
        if !self.connected {
            self.connected = true;
            self.events.push_back(LinkEvent::Connected);
        }
    }

    /// The app goes away; queued frames both ways are dropped.
    pub fn disconnect(&mut self) {
        if self.connected {
            self.connected = false;
            self.rx.clear();
            self.tx.clear();
            self.events.push_back(LinkEvent::Disconnected);
        }
    }

    /// A reboot of the node: a real link drops and comes back. Queued frames both ways are lost
    /// and the role sees `Disconnected` then `Connected`. Does nothing when not connected.
    pub fn bounce(&mut self) {
        if self.connected {
            self.rx.clear();
            self.tx.clear();
            self.events.push_back(LinkEvent::Disconnected);
            self.events.push_back(LinkEvent::Connected);
        }
    }

    /// The connection events not yet taken by the role.
    pub fn pending_events(&self) -> Vec<LinkEvent> {
        self.events.iter().copied().collect()
    }

    /// Queues a frame from the app. False if it is empty, longer than 176 bytes or the receive
    /// queue is full.
    pub fn push_from_app(&mut self, frame: &[u8]) -> bool {
        if frame.is_empty() || self.rx.len() >= QUEUE_FRAMES {
            return false;
        }
        match Frame::from_slice(frame) {
            Ok(f) => {
                self.rx.push_back(f);
                true
            }
            Err(_) => false,
        }
    }

    /// Takes every frame the node has sent to the app.
    pub fn drain_to_app(&mut self) -> Vec<Vec<u8>> {
        self.tx.drain(..).collect()
    }

    /// Whether the node has a frame waiting for the app.
    pub fn has_rx(&self) -> bool {
        !self.rx.is_empty() || !self.events.is_empty()
    }
}

impl CompanionLink for MemLink {
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn is_write_busy(&self) -> bool {
        self.connected && self.tx.len() >= QUEUE_FRAMES
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if !self.connected {
            return Ok(());
        }
        if self.tx.len() >= QUEUE_FRAMES {
            return Err(LinkBusy);
        }
        self.tx.push_back(frame.to_vec());
        Ok(())
    }
    fn try_recv(&mut self) -> Option<Frame> {
        self.rx.pop_front()
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }
}

#[derive(Default)]
struct State {
    inbox: VecDeque<Frame>,
    outbox: VecDeque<Vec<u8>>,
    events: VecDeque<LinkEvent>,
    stream: Option<TcpStream>,
    /// Connection generation; a thread of an older one stops touching the state.
    epoch: u64,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    wake: Mutex<Option<Sender<()>>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panicked helper thread must not take the simulation down with it.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn poke(&self) {
        let w = self.wake.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = w.as_ref() {
            let _ = tx.send(());
        }
    }
}

/// A TCP companion link: framing `'<' len_lo len_hi payload` from the app and `'>' ...` to it,
/// one client at a time (a new client replaces the old one), a 32-frame outbound queue.
///
/// Frames of the wrong sync byte or zero length are skipped; a length above 176 closes the
/// client (ZephCore `TcpCompanionTransport.c`).
pub struct TcpLink {
    shared: Arc<Shared>,
    addr: SocketAddr,
}

impl std::fmt::Debug for TcpLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpLink").field("addr", &self.addr).finish()
    }
}

impl TcpLink {
    /// Listens on `addr`. `wake` is poked whenever input arrives or the client changes.
    ///
    /// # Errors
    ///
    /// The I/O error if the address cannot be bound.
    pub fn bind(addr: SocketAddr, wake: Option<Sender<()>>) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            wake: Mutex::new(wake),
        });
        let sh = Arc::clone(&shared);
        thread::Builder::new()
            .name(format!("tcp-accept-{}", addr.port()))
            .spawn(move || accept_loop(&listener, &sh))?;
        Ok(Self { shared, addr })
    }

    /// Listens on loopback at `port` (0 picks a free one).
    ///
    /// # Errors
    ///
    /// The I/O error if the port cannot be bound.
    pub fn bind_loopback(port: u16, wake: Option<Sender<()>>) -> io::Result<Self> {
        Self::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port), wake)
    }

    /// The address actually bound.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Replaces the channel that is poked on input (the runner calls this once it exists).
    pub fn set_wake(&self, wake: Option<Sender<()>>) {
        *self.shared.wake.lock().unwrap_or_else(|e| e.into_inner()) = wake;
    }

    /// A reboot of the node. The TCP client stays connected, but the role is a new one: its
    /// queued frames are dropped and it sees `Disconnected` then `Connected`. Does nothing
    /// without a client.
    pub fn bounce(&self) {
        let mut s = self.shared.lock();
        if s.stream.is_some() {
            s.inbox.clear();
            s.outbox.clear();
            s.events.push_back(LinkEvent::Disconnected);
            s.events.push_back(LinkEvent::Connected);
            self.shared.cv.notify_all();
        }
    }

    /// Whether input is waiting for the node.
    pub fn has_input(&self) -> bool {
        let s = self.shared.lock();
        !s.inbox.is_empty() || !s.events.is_empty()
    }
}

impl Drop for TcpLink {
    fn drop(&mut self) {
        let mut s = self.shared.lock();
        s.shutdown = true;
        s.epoch += 1;
        if let Some(st) = s.stream.take() {
            let _ = st.shutdown(Shutdown::Both);
        }
        self.shared.cv.notify_all();
        drop(s);
        // Unblocks the accept thread so it sees `shutdown`.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

fn accept_loop(listener: &TcpListener, sh: &Arc<Shared>) {
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let _ = stream.set_nodelay(true);
        let Ok(reader) = stream.try_clone() else {
            continue;
        };
        let Ok(writer) = stream.try_clone() else {
            continue;
        };
        let epoch = {
            let mut s = sh.lock();
            if s.shutdown {
                return;
            }
            if let Some(old) = s.stream.take() {
                let _ = old.shutdown(Shutdown::Both);
                s.events.push_back(LinkEvent::Disconnected);
            }
            s.epoch += 1;
            s.inbox.clear();
            s.outbox.clear();
            s.stream = Some(stream);
            s.events.push_back(LinkEvent::Connected);
            sh.cv.notify_all();
            s.epoch
        };
        sh.poke();
        let (a, b) = (Arc::clone(sh), Arc::clone(sh));
        let _ = thread::Builder::new()
            .name("tcp-read".into())
            .spawn(move || read_loop(reader, &a, epoch));
        let _ = thread::Builder::new()
            .name("tcp-write".into())
            .spawn(move || write_loop(writer, &b, epoch));
    }
}

/// Ends connection `epoch` if it is still current.
fn end_conn(sh: &Shared, epoch: u64) {
    let mut s = sh.lock();
    if s.epoch == epoch && !s.shutdown {
        if let Some(st) = s.stream.take() {
            let _ = st.shutdown(Shutdown::Both);
        }
        s.inbox.clear();
        s.outbox.clear();
        s.events.push_back(LinkEvent::Disconnected);
        s.epoch += 1;
    }
    sh.cv.notify_all();
    drop(s);
    sh.poke();
}

fn read_loop(mut stream: TcpStream, sh: &Shared, epoch: u64) {
    loop {
        let mut hdr = [0u8; 3];
        if stream.read_exact(&mut hdr).is_err() {
            break;
        }
        let len = usize::from(u16::from_le_bytes([hdr[1], hdr[2]]));
        if len > MAX_FRAME_SIZE {
            break; // Oversized: close the client.
        }
        let mut payload = [0u8; MAX_FRAME_SIZE];
        if stream.read_exact(&mut payload[..len]).is_err() {
            break;
        }
        if hdr[0] != SYNC_FROM_APP || len == 0 {
            continue; // Skipped, payload already drained.
        }
        let Ok(frame) = Frame::from_slice(&payload[..len]) else {
            break;
        };
        let mut s = sh.lock();
        // Backpressure: while the node has not drained its inbox this thread stops reading
        // the socket, so the app's writes back up in TCP. A frame is never dropped; the wait
        // ends when the node reads, or when the client is replaced or the link is dropped.
        while s.epoch == epoch && s.inbox.len() >= QUEUE_FRAMES {
            s = sh.cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        if s.epoch != epoch {
            return;
        }
        s.inbox.push_back(frame);
        drop(s);
        sh.poke();
    }
    end_conn(sh, epoch);
}

fn write_loop(mut stream: TcpStream, sh: &Shared, epoch: u64) {
    loop {
        let frame = {
            let mut s = sh.lock();
            loop {
                if s.epoch != epoch {
                    return;
                }
                if let Some(f) = s.outbox.pop_front() {
                    break f;
                }
                s = sh.cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        let [lo, hi] = u16::try_from(frame.len()).unwrap_or(0).to_le_bytes();
        let mut out = Vec::with_capacity(frame.len() + 3);
        out.extend_from_slice(&[SYNC_TO_APP, lo, hi]);
        out.extend_from_slice(&frame);
        if stream.write_all(&out).is_err() {
            end_conn(sh, epoch);
            return;
        }
    }
}

impl CompanionLink for TcpLink {
    fn is_connected(&self) -> bool {
        self.shared.lock().stream.is_some()
    }
    fn is_write_busy(&self) -> bool {
        let s = self.shared.lock();
        s.stream.is_some() && s.outbox.len() >= QUEUE_FRAMES
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if frame.len() > MAX_FRAME_SIZE {
            return Ok(()); // Dropped, as ZephCore refuses oversize writes.
        }
        let mut s = self.shared.lock();
        if s.stream.is_none() {
            return Ok(()); // No client: dropped.
        }
        if s.outbox.len() >= QUEUE_FRAMES {
            return Err(LinkBusy);
        }
        s.outbox.push_back(frame.to_vec());
        self.shared.cv.notify_all();
        Ok(())
    }
    fn try_recv(&mut self) -> Option<Frame> {
        let f = self.shared.lock().inbox.pop_front();
        if f.is_some() {
            self.shared.cv.notify_all();
        }
        f
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        self.shared.lock().events.pop_front()
    }
}

/// A node's link: in-memory or TCP.
#[derive(Debug)]
pub enum NodeLink {
    /// Driven by the test API.
    Mem(MemLink),
    /// A TCP listener.
    Tcp(TcpLink),
}

impl CompanionLink for NodeLink {
    fn is_connected(&self) -> bool {
        match self {
            Self::Mem(l) => l.is_connected(),
            Self::Tcp(l) => l.is_connected(),
        }
    }
    fn is_write_busy(&self) -> bool {
        match self {
            Self::Mem(l) => l.is_write_busy(),
            Self::Tcp(l) => l.is_write_busy(),
        }
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        match self {
            Self::Mem(l) => l.try_send(frame),
            Self::Tcp(l) => l.try_send(frame),
        }
    }
    fn try_recv(&mut self) -> Option<Frame> {
        match self {
            Self::Mem(l) => l.try_recv(),
            Self::Tcp(l) => l.try_recv(),
        }
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        match self {
            Self::Mem(l) => l.take_event(),
            Self::Tcp(l) => l.take_event(),
        }
    }
}

impl NodeLink {
    /// The node is rebooting; see [`MemLink::bounce`] and [`TcpLink::bounce`].
    pub fn bounce(&mut self) {
        match self {
            Self::Mem(l) => l.bounce(),
            Self::Tcp(l) => l.bounce(),
        }
    }

    /// Whether input is waiting for the node.
    pub fn has_input(&self) -> bool {
        match self {
            Self::Mem(l) => l.has_rx(),
            Self::Tcp(l) => l.has_input(),
        }
    }
}
