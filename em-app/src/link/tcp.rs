//! The TCP companion link (upstream `SerialWifiInterface` / ZephCore `TcpCompanionTransport`).
//!
//! Frames from the app are `'<'`, a little-endian u16 length and the payload; frames to the app
//! are `'>'`, the length and the payload. The socket task (firmware) owns the byte stream: it
//! feeds received bytes to a [`TcpDeframer`] and moves frames between the socket and
//! [`TcpShared`]. [`TcpLink`] is the mesh side. There is no authentication, as upstream.

use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use core::time::Duration;

use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embermesh::link::{ClientId, CompanionLink, Frame, LinkBusy, LinkEvent, LinkTrust};
use meshcore::consts::MAX_FRAME_SIZE;

use zeroize::Zeroize;

use crate::Cs;

/// The companion TCP port (upstream `TCP_PORT`, ZephCore `CONFIG_ZEPHCORE_TCP_PORT`).
pub const TCP_PORT: u16 = 5000;
/// The first byte of a frame from the app.
pub const SYNC_FROM_APP: u8 = b'<';
/// The first byte of a frame to the app.
pub const SYNC_TO_APP: u8 = b'>';
/// Bytes before the payload: the sync byte and the u16 length.
pub const HEADER_LEN: usize = 3;
/// Frames queued towards the app (ZephCore `TCP_QUEUE_SIZE`).
pub const TX_FRAMES: usize = 8;
/// Queue slots towards the app that the contact dump leaves free, for the pushes and replies
/// sent meanwhile. It also keeps the queue from staying full, which closes the client.
const DUMP_SPARE: usize = 2;
/// Frames queued from the app.
pub const RX_FRAMES: usize = 4;
/// Seconds without a frame from the client after which a new connection from its address may
/// replace it (see [`replaces_client`]).
pub const STALE_CLIENT_S: u64 = 30;

/// Whether a new connection takes over from the connected client: only one from the same
/// address, and only when the client has sent no complete `'<'` frame for [`STALE_CLIENT_S`].
///
/// `quiet` is the time since the client's last frame, or since it connected if it sent none.
/// Keep-alive answers do not count: the client host's kernel still answers them for a socket
/// that the app has forgotten. The address condition stops another host from displacing the
/// client on a port that has no authentication.
pub fn replaces_client<A: PartialEq>(current: &A, newcomer: &A, quiet: Duration) -> bool {
    current == newcomer && quiet >= Duration::from_secs(STALE_CLIENT_S)
}

/// The header of a frame to the app: `'>'`, then the length, least significant byte first.
///
/// `len` must be at most [`MAX_FRAME_SIZE`]; a larger value is truncated to 16 bits (and trips a
/// debug assertion).
pub fn encode_header(len: usize) -> [u8; HEADER_LEN] {
    debug_assert!(len <= MAX_FRAME_SIZE);
    let [lo, hi] = (len as u16).to_le_bytes();
    [SYNC_TO_APP, lo, hi]
}

/// What [`TcpDeframer::push`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Deframed {
    /// A frame from the app: type `'<'`, 1 to [`MAX_FRAME_SIZE`] bytes.
    Frame(Frame),
    /// A frame of another type, or of length 0: the payload was drained and the stream is in sync.
    Skipped {
        /// The sync byte received.
        kind: u8,
        /// The announced length.
        len: u16,
    },
    /// The announced length exceeds [`MAX_FRAME_SIZE`]. The stream cannot be trusted any more:
    /// the caller closes the client (ZephCore does). The deframer is reset.
    Oversized(u16),
}

/// Splits the byte stream from the app into frames. Never panics, whatever the input.
#[derive(Debug, Clone)]
pub struct TcpDeframer {
    hdr: [u8; HEADER_LEN],
    /// Header bytes held (`HEADER_LEN` while a payload is being read).
    hdr_n: usize,
    /// Payload bytes still to come.
    remaining: usize,
    /// The payload so far (only for type `'<'`).
    buf: Frame,
}

impl Default for TcpDeframer {
    fn default() -> Self {
        Self::new()
    }
}

impl TcpDeframer {
    /// A deframer waiting for a header.
    pub const fn new() -> Self {
        Self {
            hdr: [0; HEADER_LEN],
            hdr_n: 0,
            remaining: 0,
            buf: Frame::new(),
        }
    }

    /// Forgets any partial frame (a new client), wiping its bytes.
    pub fn reset(&mut self) {
        self.hdr_n = 0;
        self.remaining = 0;
        self.hdr.zeroize();
        self.buf.zeroize();
    }

    /// Consumes bytes of `input` up to and including at most one completed event. Returns the
    /// number of bytes consumed and the event, if one completed. Call again with the rest.
    pub fn push(&mut self, input: &[u8]) -> (usize, Option<Deframed>) {
        let mut used = 0;
        while used < input.len() {
            if self.hdr_n < HEADER_LEN {
                self.hdr[self.hdr_n] = input[used];
                self.hdr_n += 1;
                used += 1;
                if self.hdr_n < HEADER_LEN {
                    continue;
                }
                let kind = self.hdr[0];
                let len = u16::from_le_bytes([self.hdr[1], self.hdr[2]]);
                if usize::from(len) > MAX_FRAME_SIZE {
                    self.reset();
                    return (used, Some(Deframed::Oversized(len)));
                }
                if len == 0 {
                    self.reset();
                    return (used, Some(Deframed::Skipped { kind, len }));
                }
                self.remaining = usize::from(len);
                self.buf.clear();
            } else {
                let take = self.remaining.min(input.len() - used);
                if self.hdr[0] == SYNC_FROM_APP {
                    // Cannot fail: `remaining` was checked against the capacity.
                    let _ = self.buf.extend_from_slice(&input[used..used + take]);
                }
                used += take;
                self.remaining -= take;
            }
            if self.hdr_n == HEADER_LEN && self.remaining == 0 {
                let kind = self.hdr[0];
                let len = u16::from_le_bytes([self.hdr[1], self.hdr[2]]);
                let event = if kind == SYNC_FROM_APP {
                    Deframed::Frame(core::mem::take(&mut self.buf))
                } else {
                    Deframed::Skipped { kind, len }
                };
                self.reset();
                return (used, Some(event));
            }
        }
        (used, None)
    }
}

/// The state shared by the socket task and [`TcpLink`].
pub struct TcpShared {
    /// Frames from the app, filled by the socket task.
    pub rx: Channel<Cs, Frame, RX_FRAMES>,
    /// Frames to the app, drained by the socket task.
    pub tx: Channel<Cs, Frame, TX_FRAMES>,
    /// Connection events for the mesh side. A full queue drops the event: `MultiLink` aggregates
    /// by level through `is_connected`.
    pub events: Channel<Cs, LinkEvent, 4>,
    connected: AtomicBool,
    /// The mesh side has taken the last `Disconnected` event.
    released: Signal<Cs, ()>,
    /// Frames dropped because [`tx`](Self::tx) was full (the client is not reading).
    dropped: AtomicU32,
    /// Counts the clients, so that one that replaced another is told apart (it may wrap).
    session: AtomicU16,
}

impl Default for TcpShared {
    fn default() -> Self {
        Self::new()
    }
}

impl TcpShared {
    /// Empty queues, no client.
    pub const fn new() -> Self {
        Self {
            rx: Channel::new(),
            tx: Channel::new(),
            events: Channel::new(),
            connected: AtomicBool::new(false),
            released: Signal::new(),
            dropped: AtomicU32::new(0),
            session: AtomicU16::new(0),
        }
    }

    /// Frames dropped so far because the client did not read (see [`TcpLink`]).
    pub fn dropped(&self) -> u32 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Empties both queues, wiping every frame (they may carry messages and keys).
    fn purge(&self) {
        while let Ok(mut f) = self.rx.try_receive() {
            f.zeroize();
        }
        while let Ok(mut f) = self.tx.try_receive() {
            f.zeroize();
        }
    }

    /// Socket side: the next frame for the client. Wakes the mesh loop when half of the queue is
    /// free again, so that a waiting contact dump goes on.
    pub async fn next_tx(&self) -> Frame {
        let f = self.tx.receive().await;
        if self.tx.len() == TX_FRAMES / 2 {
            crate::MESH.raise(embermesh::role::MeshEvent::LINK_RX);
        }
        f
    }

    /// Whether a client is connected.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Socket side: a client was accepted. Purges both queues and raises `Connected`.
    pub fn on_connect(&self) {
        self.purge();
        self.session.fetch_add(1, Ordering::Relaxed);
        self.connected.store(true, Ordering::Release);
        let _ = self.events.try_send(LinkEvent::Connected);
    }

    /// Socket side: the client is gone. Purges both queues; raises `Disconnected` if it was up.
    pub fn on_disconnect(&self) {
        let was_up = self.connected.swap(false, Ordering::AcqRel);
        self.purge();
        if was_up {
            self.released.reset();
            let _ = self.events.try_send(LinkEvent::Disconnected);
        }
    }

    /// Socket side: waits until the mesh side has taken the `Disconnected` event of the session
    /// that [`on_disconnect`](Self::on_disconnect) just ended. Call it before the next
    /// [`on_connect`](Self::on_connect): a `MultiLink` reports changes of state, so a client
    /// that left and another that came between two of its looks would be one session to the
    /// companion, and the old client's replies and contact dump would go to the new one.
    ///
    /// Call it once, and only after a session that was up.
    pub async fn disconnect_taken(&self) {
        self.released.wait().await;
    }
}

/// The mesh side of the TCP companion link.
///
/// It is never write-busy: a client that stops reading must not hold up Bluetooth and USB, even
/// when it is the one that asked. When [`TcpShared::tx`] is full the frame is dropped for this
/// link only and counted; the socket task closes a client whose queue stays full. The contact
/// dump waits for room instead ([`CompanionLink::has_dump_room`]), which holds up nothing else.
/// It is untrusted: frames from it are [`LinkTrust::Untrusted`], and frames that carry a secret
/// ([`CompanionLink::try_send_trusted`]) never go to it. The one exception is the private key,
/// which the companion sends as a private reply ([`CompanionLink::try_send_private`]) when this
/// client asks for it and the owner turned `wifi.keyexport` on.
#[derive(Clone, Copy)]
pub struct TcpLink(pub &'static TcpShared);

impl CompanionLink for TcpLink {
    fn is_connected(&self) -> bool {
        self.0.is_connected()
    }

    fn is_write_busy(&self) -> bool {
        false
    }

    /// Room in the queue beyond [`DUMP_SPARE`].
    fn has_dump_room(&self) -> bool {
        self.0.tx.free_capacity() > DUMP_SPARE
    }

    /// Not connected: `Ok`, the frame is dropped. Queue full: `Ok`, the frame is dropped and
    /// counted ([`TcpShared::dropped`]). Never [`LinkBusy`].
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if !self.is_connected() || frame.is_empty() {
            return Ok(());
        }
        let Ok(frame) = Frame::from_slice(frame) else {
            // Unreachable for a `Frame`. Dropping beats a caller retrying for ever.
            log::warn!("tcp tx: frame of {} bytes dropped", frame.len());
            return Ok(());
        };
        if let Err(embassy_sync::channel::TrySendError::Full(mut f)) = self.0.tx.try_send(frame) {
            f.zeroize();
            self.0.dropped.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// A frame for trusted links only never goes to a TCP client: dropped.
    fn try_send_trusted(&mut self, _frame: &[u8]) -> Result<(), LinkBusy> {
        Ok(())
    }

    /// The one client, numbered by its session: a client that replaced another is not it.
    fn reply_target(&self) -> Option<ClientId> {
        Some(ClientId::default().with_session(self.0.session.load(Ordering::Relaxed)))
    }

    fn try_recv(&mut self) -> Option<Frame> {
        self.0.rx.try_receive().ok()
    }

    /// Every TCP frame is untrusted: the port has no authentication.
    fn try_recv_with_trust(&mut self) -> Option<(Frame, LinkTrust)> {
        self.try_recv().map(|f| (f, LinkTrust::Untrusted))
    }

    fn take_event(&mut self) -> Option<LinkEvent> {
        let event = self.0.events.try_receive().ok();
        if event == Some(LinkEvent::Disconnected) {
            self.0.released.signal(());
        }
        event
    }
}

impl super::TaggedLink for TcpLink {
    fn try_recv_tagged(&mut self) -> Option<(Frame, super::LinkKind)> {
        self.try_recv().map(|f| (f, super::LinkKind::Tcp))
    }
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::vec::Vec;

    use super::super::MultiLink;
    use super::*;

    fn wire(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = std::vec![kind];
        v.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    /// Feeds `bytes` in chunks of `chunk` and collects the events.
    fn run(d: &mut TcpDeframer, bytes: &[u8], chunk: usize) -> Vec<Deframed> {
        let mut out = Vec::new();
        for part in bytes.chunks(chunk) {
            let mut rest = part;
            while !rest.is_empty() {
                let (n, ev) = d.push(rest);
                assert!(n > 0);
                rest = &rest[n..];
                out.extend(ev);
            }
        }
        out
    }

    fn frame(b: &[u8]) -> Deframed {
        Deframed::Frame(Frame::from_slice(b).unwrap())
    }

    fn shared() -> &'static TcpShared {
        Box::leak(Box::new(TcpShared::new()))
    }

    fn fr(b: u8) -> Frame {
        Frame::from_slice(&[b]).unwrap()
    }

    #[test]
    fn encode_header_is_sync_then_le_length() {
        assert_eq!(encode_header(0), [b'>', 0, 0]);
        assert_eq!(encode_header(5), [0x3E, 5, 0]);
        assert_eq!(encode_header(MAX_FRAME_SIZE), [0x3E, 176, 0]);
    }

    #[test]
    fn one_frame_in_one_chunk() {
        let mut d = TcpDeframer::new();
        let (n, ev) = d.push(&wire(b'<', &[1, 2, 3]));
        assert_eq!((n, ev), (6, Some(frame(&[1, 2, 3]))));
    }

    #[test]
    fn header_split_across_chunks() {
        let w = wire(b'<', &[9, 8, 7, 6]);
        for chunk in 1..=w.len() {
            let mut d = TcpDeframer::new();
            assert_eq!(
                run(&mut d, &w, chunk),
                [frame(&[9, 8, 7, 6])],
                "chunk {chunk}"
            );
        }
    }

    #[test]
    fn back_to_back_frames_stop_after_each_event() {
        let mut w = wire(b'<', &[1]);
        w.extend(wire(b'<', &[2, 3]));
        let mut d = TcpDeframer::new();
        let (n, ev) = d.push(&w);
        assert_eq!((n, ev), (4, Some(frame(&[1]))));
        let (n2, ev2) = d.push(&w[n..]);
        assert_eq!((n2, ev2), (5, Some(frame(&[2, 3]))));
        assert_eq!(
            run(&mut TcpDeframer::new(), &w, 1),
            [frame(&[1]), frame(&[2, 3])]
        );
    }

    #[test]
    fn max_size_frame_is_accepted_and_one_more_is_oversized() {
        let payload = [0xA5u8; MAX_FRAME_SIZE];
        let mut d = TcpDeframer::new();
        assert_eq!(run(&mut d, &wire(b'<', &payload), 7), [frame(&payload)]);
        let (n, ev) = d.push(&[b'<', (MAX_FRAME_SIZE + 1) as u8, 0, 1, 2]);
        assert_eq!((n, ev), (3, Some(Deframed::Oversized(177))));
        // Reset: the next bytes start a header again.
        assert_eq!(run(&mut d, &wire(b'<', &[4]), 3), [frame(&[4])]);
        let (_, ev) = d.push(&[b'<', 0xFF, 0xFF]);
        assert_eq!(ev, Some(Deframed::Oversized(0xFFFF)));
    }

    #[test]
    fn zero_length_and_wrong_type_are_skipped_in_sync() {
        let mut w = wire(b'<', &[]);
        w.extend(wire(b'>', &[1, 2, 3]));
        w.extend(wire(0x00, &[0x3C, 1, 0, 9]));
        w.extend(wire(b'<', &[7]));
        let want = [
            Deframed::Skipped { kind: b'<', len: 0 },
            Deframed::Skipped { kind: b'>', len: 3 },
            Deframed::Skipped { kind: 0, len: 4 },
            frame(&[7]),
        ];
        for chunk in [1, 2, 3, 100] {
            assert_eq!(
                run(&mut TcpDeframer::new(), &w, chunk),
                want,
                "chunk {chunk}"
            );
        }
    }

    #[test]
    fn reset_drops_a_partial_frame() {
        let mut d = TcpDeframer::new();
        assert_eq!(d.push(&[b'<', 5, 0, 1, 2]).1, None);
        d.reset();
        assert_eq!(run(&mut d, &wire(b'<', &[3]), 1), [frame(&[3])]);
        assert_eq!(d.push(&[]), (0, None));
    }

    #[test]
    fn arbitrary_bytes_never_panic_and_always_progress() {
        let mut x: u32 = 0x1234_5678;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let mut d = TcpDeframer::new();
        for round in 0..2000 {
            let n = (next() % 600) as usize;
            let bytes: Vec<u8> = (0..n)
                .map(|_| match next() % 4 {
                    0 => b'<',
                    1 => 0,
                    _ => next() as u8,
                })
                .collect();
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                let (used, ev) = d.push(rest);
                assert!(used > 0 && used <= rest.len());
                if let Some(Deframed::Frame(f)) = ev {
                    assert!(!f.is_empty() && f.len() <= MAX_FRAME_SIZE);
                }
                rest = &rest[used..];
            }
            if round % 50 == 0 {
                d.reset();
            }
        }
    }

    #[test]
    fn link_not_connected_drops_sends_and_is_never_busy() {
        let s = shared();
        let mut l = TcpLink(s);
        assert!(!l.is_connected() && !l.is_write_busy());
        assert_eq!(l.try_send(&[1]), Ok(()));
        assert!(s.tx.try_receive().is_err());
        assert_eq!(l.try_recv(), None);
        assert_eq!(l.take_event(), None);
    }

    #[test]
    fn a_full_queue_drops_for_tcp_only_and_is_never_busy() {
        let s = shared();
        let mut l = TcpLink(s);
        s.on_connect();
        for i in 0..TX_FRAMES {
            assert_eq!(l.try_send(&[i as u8]), Ok(()));
        }
        assert!(s.tx.is_full());
        assert!(!l.is_write_busy());
        assert_eq!(s.dropped(), 0);
        assert_eq!(l.try_send(&[99]), Ok(()));
        assert_eq!(s.dropped(), 1);
        // The queued frames are untouched; the dropped one never arrives.
        assert_eq!(s.tx.try_receive().unwrap().as_slice(), &[0]);
        assert_eq!(l.try_send(&[100]), Ok(()));
        let rest: Vec<u8> = core::iter::from_fn(|| s.tx.try_receive().ok())
            .map(|f| f[0])
            .collect();
        assert_eq!(rest, [1, 2, 3, 4, 5, 6, 7, 100]);
        // An empty frame writes nothing.
        assert_eq!(l.try_send(&[]), Ok(()));
        assert!(s.tx.is_empty());
    }

    #[test]
    fn the_contact_dump_leaves_room_for_other_frames() {
        let s = shared();
        s.on_connect();
        // Through a nested fan-out, as on the board, once the TCP app asked.
        let other = TcpLink(shared());
        let mut m = MultiLink::new(other, TcpLink(s));
        s.rx.try_send(fr(4)).unwrap();
        assert!(m.try_recv().is_some());
        let mut n = 0;
        while m.has_dump_room() {
            m.try_send_private(&[3]).unwrap();
            n += 1;
        }
        assert_eq!(n, TX_FRAMES - DUMP_SPARE);
        assert!(!m.is_write_busy(), "other replies and pushes still go");
        for _ in 0..DUMP_SPARE {
            m.try_send(&[0x83]).unwrap();
        }
        assert_eq!(s.dropped(), 0);
    }

    #[test]
    fn secret_frames_never_reach_the_tcp_queue() {
        let s = shared();
        let mut l = TcpLink(s);
        s.on_connect();
        assert_eq!(l.try_send_trusted(&[5, 1, 2]), Ok(()));
        assert!(s.tx.is_empty());
        assert_eq!(s.dropped(), 0);
    }

    #[test]
    fn link_receives_in_order() {
        let s = shared();
        let mut l = TcpLink(s);
        s.on_connect();
        s.rx.try_send(fr(1)).unwrap();
        s.rx.try_send(fr(2)).unwrap();
        assert_eq!(l.try_recv(), Some(fr(1)));
        assert_eq!(l.try_recv(), Some(fr(2)));
        assert_eq!(l.try_recv(), None);
    }

    #[test]
    fn connect_and_disconnect_purge_queues_and_raise_events() {
        let s = shared();
        let mut l = TcpLink(s);
        // Stale data from before the client is purged on connect.
        s.rx.try_send(fr(1)).unwrap();
        s.tx.try_send(fr(2)).unwrap();
        s.on_connect();
        assert!(l.is_connected());
        assert_eq!(l.try_recv(), None);
        assert!(s.tx.try_receive().is_err());
        assert_eq!(l.take_event(), Some(LinkEvent::Connected));
        assert_eq!(l.take_event(), None);
        s.rx.try_send(fr(3)).unwrap();
        s.tx.try_send(fr(4)).unwrap();
        s.on_disconnect();
        assert!(!l.is_connected() && !l.is_write_busy());
        assert_eq!(l.try_recv(), None);
        assert!(s.tx.try_receive().is_err());
        assert_eq!(l.take_event(), Some(LinkEvent::Disconnected));
        // A second disconnect raises nothing.
        s.on_disconnect();
        assert_eq!(l.take_event(), None);
    }

    #[test]
    fn only_a_quiet_client_is_replaced_and_only_from_its_address() {
        let ms = Duration::from_millis;
        let limit = STALE_CLIENT_S * 1000;
        let app = [192, 168, 1, 20];
        let other = [192, 168, 1, 21];
        assert!(!replaces_client(&app, &app, ms(0)));
        assert!(!replaces_client(&app, &app, ms(limit - 1)));
        assert!(replaces_client(&app, &app, ms(limit)));
        assert!(replaces_client(&app, &app, ms(limit + 1)));
        assert!(!replaces_client(&app, &other, ms(limit)));
        assert!(!replaces_client(&app, &other, ms(u64::MAX)));
    }

    fn poll_once(f: core::pin::Pin<&mut impl core::future::Future<Output = ()>>) -> bool {
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        f.poll(&mut cx).is_ready()
    }

    /// Without the wait, a client swapped between two looks of the mesh side goes unnoticed.
    #[test]
    fn a_back_to_back_reconnect_is_unnoticed_without_the_wait() {
        let s = shared();
        let mut m = MultiLink::new(Fake::default(), TcpLink(s));
        s.on_connect();
        assert_eq!(m.take_event(), Some(LinkEvent::Connected));
        s.on_disconnect();
        s.on_connect();
        assert_eq!(m.take_event(), None);
    }

    #[test]
    fn disconnect_taken_holds_the_next_client_until_the_mesh_side_saw_the_end() {
        let s = shared();
        let mut m = MultiLink::new(MultiLink::new(Fake::default(), Fake::default()), TcpLink(s));
        // Twice: the second session must not see the first one's signal.
        for _ in 0..2 {
            s.on_connect();
            assert_eq!(m.take_event(), Some(LinkEvent::Connected));
            s.on_disconnect();
            let mut wait = core::pin::pin!(s.disconnect_taken());
            assert!(!poll_once(wait.as_mut()));
            assert_eq!(m.take_event(), Some(LinkEvent::Disconnected));
            assert!(poll_once(wait.as_mut()));
        }
        // Also when the mesh side had not yet taken the `Connected` event.
        s.on_connect();
        s.on_disconnect();
        let mut wait = core::pin::pin!(s.disconnect_taken());
        assert_eq!(m.take_event(), None);
        assert!(poll_once(wait.as_mut()));
    }

    #[test]
    fn a_full_event_queue_drops_events_without_panicking() {
        let s = shared();
        for _ in 0..10 {
            s.on_connect();
            s.on_disconnect();
        }
        let mut l = TcpLink(s);
        let mut n = 0;
        while l.take_event().is_some() {
            n += 1;
        }
        assert_eq!(n, 4);
    }

    #[derive(Default)]
    struct Fake {
        up: bool,
        busy: bool,
        sent: Vec<Vec<u8>>,
        rx: std::collections::VecDeque<Frame>,
    }

    impl CompanionLink for Fake {
        fn is_connected(&self) -> bool {
            self.up
        }
        fn is_write_busy(&self) -> bool {
            self.busy
        }
        /// Refuses while busy, as the real links do.
        fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
            if self.busy {
                return Err(LinkBusy);
            }
            self.sent.push(frame.to_vec());
            Ok(())
        }
        fn try_recv(&mut self) -> Option<Frame> {
            self.rx.pop_front()
        }
        fn take_event(&mut self) -> Option<LinkEvent> {
            None
        }
    }

    #[test]
    fn three_link_nested_multilink() {
        let s = shared();
        let mut m = MultiLink::new(MultiLink::new(Fake::default(), Fake::default()), TcpLink(s));
        assert!(!m.is_connected());
        assert_eq!(m.take_event(), None);

        // Nobody (or only the other links) connected: the TCP link drops, no error.
        m.a.a.up = true;
        assert_eq!(m.try_send(&[1]), Ok(()));
        assert!(s.tx.try_receive().is_err());
        assert_eq!(m.take_event(), Some(LinkEvent::Connected));

        // TCP joins: no new aggregate event; fan-out reaches all three.
        s.on_connect();
        m.a.b.up = true;
        assert_eq!(m.take_event(), None);
        assert_eq!(m.try_send(&[2]), Ok(()));
        assert_eq!(m.a.a.sent.last().unwrap(), &[2]);
        assert_eq!(m.a.b.sent.last().unwrap(), &[2]);
        assert_eq!(s.tx.try_receive().unwrap().as_slice(), &[2]);

        // A full TCP queue never stops the others: the frame is dropped for TCP only.
        for i in 0..TX_FRAMES {
            assert_eq!(m.try_send(&[i as u8]), Ok(()));
        }
        assert!(!m.is_write_busy());
        assert_eq!(m.try_send(&[50]), Ok(()));
        assert_eq!(m.a.a.sent.last().unwrap(), &[50]);
        assert_eq!(m.a.b.sent.last().unwrap(), &[50]);
        assert_eq!(s.dropped(), 1);
        // A busy inner link no longer stops the others: a push reaches every link with room.
        while s.tx.try_receive().is_ok() {}
        m.a.b.busy = true;
        assert_eq!(m.try_send(&[0x83]), Ok(()));
        assert_eq!(m.a.a.sent.last().unwrap(), &[0x83]);
        assert_ne!(m.a.b.sent.last().unwrap(), &[0x83]);
        assert_eq!(s.tx.try_receive().unwrap().as_slice(), &[0x83]);
        m.a.b.busy = false;

        // A reply to a TCP command goes to TCP, and USB and Bluetooth get copies; a busy
        // Bluetooth link holds up nobody.
        s.rx.try_send(fr(0x0A)).unwrap();
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        m.a.b.busy = true;
        assert!(!m.is_write_busy());
        assert_eq!(m.try_send(&[0x03, 1]), Ok(()));
        assert_eq!(s.tx.try_receive().unwrap().as_slice(), &[0x03, 1]);
        assert_eq!(m.a.a.sent.last().unwrap(), &[0x03, 1]);
        assert_ne!(m.a.b.sent.last().unwrap(), &[0x03, 1]);
        m.a.b.busy = false;
        // A reply to a Bluetooth command waits for Bluetooth; TCP gets no copy before it.
        m.a.b.rx.push_back(fr(0x0A));
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        m.a.b.busy = true;
        assert!(m.is_write_busy());
        assert_eq!(m.try_send(&[0x03, 2]), Err(LinkBusy));
        assert!(s.tx.try_receive().is_err());
        m.a.b.busy = false;

        // Receive reaches the TCP frames among the others.
        s.rx.try_send(fr(7)).unwrap();
        m.a.a.rx.push_back(fr(1));
        let mut got = Vec::new();
        while let Some(f) = m.try_recv() {
            got.push(f[0]);
        }
        got.sort_unstable();
        assert_eq!(got, [1, 7]);

        // Aggregated events: leaving one at a time, only the last edge reports.
        m.a.a.up = false;
        m.a.b.up = false;
        assert_eq!(m.take_event(), None);
        s.on_disconnect();
        assert_eq!(m.take_event(), Some(LinkEvent::Disconnected));
        assert_eq!(m.take_event(), None);
    }

    #[test]
    fn tcp_link_tags_frames_as_tcp_through_a_nested_multilink() {
        use super::super::{LinkKind, TaggedLink};
        let s = shared();
        s.on_connect();
        s.rx.try_send(fr(5)).unwrap();
        let mut m = MultiLink::new(
            MultiLink::new(TcpLink(shared()), TcpLink(shared())),
            TcpLink(s),
        );
        assert_eq!(m.try_recv_tagged(), Some((fr(5), LinkKind::Tcp)));
        assert_eq!(TaggedLink::try_recv_tagged(&mut m), None);
    }

    #[test]
    fn trust_marks_only_tcp_frames_untrusted_through_a_nested_multilink() {
        let s = shared();
        s.on_connect();
        let mut m = MultiLink::new(MultiLink::new(Fake::default(), Fake::default()), TcpLink(s));
        m.a.a.rx.push_back(fr(1));
        m.a.b.rx.push_back(fr(2));
        s.rx.try_send(fr(3)).unwrap();
        s.rx.try_send(fr(4)).unwrap();
        let mut got: Vec<(u8, LinkTrust)> = core::iter::from_fn(|| m.try_recv_with_trust())
            .map(|(f, t)| (f[0], t))
            .collect();
        got.sort_by_key(|g| g.0);
        assert_eq!(
            got,
            [
                (1, LinkTrust::Trusted),
                (2, LinkTrust::Trusted),
                (3, LinkTrust::Untrusted),
                (4, LinkTrust::Untrusted)
            ]
        );
        // It consumes what `try_recv` would.
        assert_eq!(m.try_recv(), None);
        assert_eq!(TcpLink(s).try_recv_with_trust(), None);
    }

    #[test]
    fn a_secret_from_bluetooth_reaches_only_bluetooth() {
        let s = shared();
        s.on_connect();
        let mut m = MultiLink::new(MultiLink::new(Fake::default(), Fake::default()), TcpLink(s));
        m.a.a.up = true;
        m.a.b.up = true;
        m.a.b.rx.push_back(fr(0x17));
        assert_eq!(m.try_recv(), Some(fr(0x17)));
        assert_eq!(m.try_send_trusted(&[0x0E, 9, 9]), Ok(()));
        assert_eq!(m.a.b.sent.last().unwrap(), &[0x0E, 9, 9]);
        assert!(
            m.a.a.sent.is_empty(),
            "USB did not ask: no copy of a secret"
        );
        assert!(s.tx.is_empty());
        // Asked over TCP: dropped, not refused (nothing would ever take it), and never copied.
        s.rx.try_send(fr(0x17)).unwrap();
        assert_eq!(m.try_recv(), Some(fr(0x17)));
        assert_eq!(m.try_send_trusted(&[0x0E, 1]), Ok(()));
        assert!(s.tx.is_empty());
        assert!(m.a.a.sent.is_empty());
        assert_eq!(m.a.b.sent.len(), 1);
        // Only TCP connected: dropped.
        m.a.a.up = false;
        m.a.b.up = false;
        assert_eq!(m.try_send_trusted(&[0x0E, 1]), Ok(()));
        assert!(s.tx.is_empty());
        // A plain frame still goes everywhere.
        m.a.b.up = true;
        assert_eq!(m.try_send(&[1]), Ok(()));
        assert_eq!(s.tx.try_receive().unwrap().as_slice(), &[1]);
    }

    #[test]
    fn reset_wipes_the_partial_frame() {
        let mut d = TcpDeframer::new();
        let (_, ev) = d.push(&[b'<', 4, 0, 0xAA, 0xBB]);
        assert_eq!(ev, None);
        d.reset();
        assert!(d.buf.is_empty() && d.hdr == [0; HEADER_LEN]);
        assert_eq!(run(&mut d, &wire(b'<', &[1]), 2), [frame(&[1])]);
    }

    #[test]
    fn trust_receive_alternates_like_receive() {
        let s = shared();
        s.on_connect();
        let mut m = MultiLink::new(Fake::default(), TcpLink(s));
        m.a.rx.extend([fr(1), fr(2)]);
        s.rx.try_send(fr(10)).unwrap();
        let got: Vec<u8> = core::iter::from_fn(|| m.try_recv_with_trust())
            .map(|(f, _)| f[0])
            .collect();
        assert_eq!(got, [1, 10, 2]);
    }
}
