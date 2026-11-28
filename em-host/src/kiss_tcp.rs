//! A raw TCP byte stream for the KISS modem's console: one client, no framing of its own (KISS
//! does its own), 4096 bytes of output queue.
//!
//! The bytes are never logged. A new client replaces the old one.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// Bytes the output queue holds; `write_room` is this minus what is queued.
pub const OUT_QUEUE_BYTES: usize = 4096;
/// Bytes read from the socket and not yet taken by the node before the reader pauses.
const IN_QUEUE_BYTES: usize = 8192;

#[derive(Default)]
struct State {
    stream: Option<TcpStream>,
    inbox: VecDeque<u8>,
    outbox: VecDeque<u8>,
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
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn poke(&self) {
        let w = self.wake.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = w.as_ref() {
            let _ = tx.send(());
        }
    }
}

/// The raw TCP transport of a KISS node's console.
pub struct KissTcp {
    shared: Arc<Shared>,
    addr: SocketAddr,
}

impl std::fmt::Debug for KissTcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KissTcp").field("addr", &self.addr).finish()
    }
}

impl KissTcp {
    /// Listens on `addr`. `wake` is poked when input arrives.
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
            .name(format!("kiss-accept-{}", addr.port()))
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

    /// Replaces the channel that is poked on input.
    pub fn set_wake(&self, wake: Option<Sender<()>>) {
        *self.shared.wake.lock().unwrap_or_else(|e| e.into_inner()) = wake;
    }

    /// Whether a client is connected.
    pub fn is_connected(&self) -> bool {
        self.shared.lock().stream.is_some()
    }

    /// Whether input is waiting for the node.
    pub fn has_input(&self) -> bool {
        !self.shared.lock().inbox.is_empty()
    }

    /// A reboot of the node: queued bytes both ways are dropped, the client stays.
    pub fn bounce(&self) {
        let mut s = self.shared.lock();
        s.inbox.clear();
        s.outbox.clear();
        self.shared.cv.notify_all();
    }

    /// Moves queued input into `buf`; returns the byte count.
    pub fn read(&self, buf: &mut [u8]) -> usize {
        let mut s = self.shared.lock();
        let n = buf.len().min(s.inbox.len());
        for (d, b) in buf.iter_mut().zip(s.inbox.drain(..n)) {
            *d = b;
        }
        if n > 0 {
            self.shared.cv.notify_all();
        }
        n
    }

    /// Queues `data` for the client. Dropped without one (a USB port nobody opened); bytes that
    /// do not fit the queue are dropped too (callers check [`write_room`](Self::write_room)).
    pub fn write(&self, data: &[u8]) {
        let mut s = self.shared.lock();
        if s.stream.is_none() {
            return;
        }
        let room = OUT_QUEUE_BYTES.saturating_sub(s.outbox.len());
        s.outbox.extend(&data[..data.len().min(room)]);
        self.shared.cv.notify_all();
    }

    /// Free bytes of the output queue.
    pub fn write_room(&self) -> usize {
        OUT_QUEUE_BYTES.saturating_sub(self.shared.lock().outbox.len())
    }
}

impl Drop for KissTcp {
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
        let (Ok(reader), Ok(writer)) = (stream.try_clone(), stream.try_clone()) else {
            continue;
        };
        let epoch = {
            let mut s = sh.lock();
            if s.shutdown {
                return;
            }
            if let Some(old) = s.stream.take() {
                let _ = old.shutdown(Shutdown::Both);
            }
            s.epoch += 1;
            s.inbox.clear();
            s.outbox.clear();
            s.stream = Some(stream);
            sh.cv.notify_all();
            s.epoch
        };
        let (a, b) = (Arc::clone(sh), Arc::clone(sh));
        let _ = thread::Builder::new()
            .name("kiss-read".into())
            .spawn(move || read_loop(reader, &a, epoch));
        let _ = thread::Builder::new()
            .name("kiss-write".into())
            .spawn(move || write_loop(writer, &b, epoch));
    }
}

fn end_conn(sh: &Shared, epoch: u64) {
    let mut s = sh.lock();
    if s.epoch == epoch && !s.shutdown {
        if let Some(st) = s.stream.take() {
            let _ = st.shutdown(Shutdown::Both);
        }
        s.inbox.clear();
        s.outbox.clear();
        s.epoch += 1;
    }
    sh.cv.notify_all();
}

fn read_loop(mut stream: TcpStream, sh: &Shared, epoch: u64) {
    let mut buf = [0u8; 512];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let mut s = sh.lock();
        // Backpressure: stop reading the socket while the node has a backlog.
        while s.epoch == epoch && s.inbox.len() >= IN_QUEUE_BYTES {
            s = sh.cv.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        if s.epoch != epoch {
            return;
        }
        s.inbox.extend(&buf[..n]);
        drop(s);
        sh.poke();
    }
    end_conn(sh, epoch);
}

fn write_loop(mut stream: TcpStream, sh: &Shared, epoch: u64) {
    loop {
        let chunk: Vec<u8> = {
            let mut s = sh.lock();
            loop {
                if s.epoch != epoch {
                    return;
                }
                if !s.outbox.is_empty() {
                    break s.outbox.drain(..).collect();
                }
                s = sh.cv.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        if stream.write_all(&chunk).is_err() {
            end_conn(sh, epoch);
            return;
        }
    }
}
