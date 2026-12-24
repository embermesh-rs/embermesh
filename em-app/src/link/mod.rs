//! Companion links: USB serial, BLE, TCP, and their fan-out.

#[cfg(feature = "serial")]
pub mod serial;
pub mod tcp;
pub mod usb;
pub mod usb_demux;

use embermesh::link::{ClientId, CompanionLink, Frame, LinkBusy, LinkEvent, LinkTrust};

#[cfg(feature = "serial")]
pub use serial::serial_run;
pub use tcp::{TcpLink, TcpShared};
#[cfg(feature = "usb")]
pub use usb::usb_run;
pub use usb::{USB, UsbCfg, UsbConsole, UsbLink, UsbShared, UsbSink, log_routed};
pub use usb_demux::{DemuxSink, UsbDemux, UsbMode};

/// Which transport a received frame came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// USB serial.
    Usb,
    /// Bluetooth LE.
    Ble,
    /// TCP over WiFi (no authentication: the companion refuses key import there, and key export unless
    /// `wifi.keyexport` is on).
    Tcp,
}

/// A [`CompanionLink`] that can say which transport a received frame came from. (A separate
/// trait, so the core `CompanionLink` is unchanged.)
pub trait TaggedLink: CompanionLink {
    /// Like [`CompanionLink::try_recv`], with the transport the frame arrived on.
    fn try_recv_tagged(&mut self) -> Option<(Frame, LinkKind)>;
}

impl TaggedLink for UsbLink {
    fn try_recv_tagged(&mut self) -> Option<(Frame, LinkKind)> {
        self.try_recv().map(|f| (f, LinkKind::Usb))
    }
}

impl TaggedLink for crate::ble::BleLink {
    fn try_recv_tagged(&mut self) -> Option<(Frame, LinkKind)> {
        self.try_recv().map(|f| (f, LinkKind::Ble))
    }
}

impl<A: TaggedLink, B: TaggedLink> MultiLink<A, B> {
    /// [`CompanionLink::try_recv`] with the source: same alternation, and the tag of the leaf
    /// link that produced the frame (nested `MultiLink`s pass it through). Use this instead of
    /// `try_recv`, not as well as it: both consume frames. The source becomes the reply target.
    pub fn try_recv_tagged(&mut self) -> Option<(Frame, LinkKind)> {
        self.recv_with(A::try_recv_tagged, B::try_recv_tagged)
    }
}

impl<A: TaggedLink, B: TaggedLink> TaggedLink for MultiLink<A, B> {
    fn try_recv_tagged(&mut self) -> Option<(Frame, LinkKind)> {
        MultiLink::try_recv_tagged(self)
    }
}

/// One of the two links of a [`MultiLink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    A,
    B,
}

/// A reply in ZephCore's split (`CompanionSerial`): response codes are below 0x80, pushes 0x80
/// and up.
fn is_reply(frame: &[u8]) -> bool {
    frame.first().is_some_and(|&c| c < 0x80)
}

/// Fans one companion out to two links, as ZephCore 1.19's `CompanionSerial` over its
/// `MultiSerialInterface`: connected if either is; receive alternates, and the link a frame came
/// from becomes the reply target; the aggregate event is `Connected` on 0 to 1 links and
/// `Disconnected` on 1 to 0.
///
/// Sending, with only connected links counted:
/// - A reply (code below 0x80) goes to the reply target, in order: it is refused
///   ([`LinkBusy`], the caller retries) while the target is busy. Once the target took it, the
///   other link gets a [copy](CompanionLink::send_copy) only if it has room now, so a client that
///   stops reading never holds up the one that asked. Copies are whole frames, but a busy client
///   can miss some frames of a multi-frame reply.
/// - A push (0x80 and up), or a reply with no target connected, goes to every link that takes
///   it; refused only when none does (so with one link connected it is retried, never lost).
/// - A frame with a secret ([`try_send_trusted`](CompanionLink::try_send_trusted)) goes to the
///   reply target only, through its own trusted send; with no target connected it is dropped.
/// - A private reply ([`try_send_private`](CompanionLink::try_send_private), the contact dump)
///   goes to the reply target only, whatever its trust; with no target connected it is dropped.
///
/// "Connected" for the reply target means its leaf link: in a nested fan-out, a target whose
/// leaf left counts as gone even while a sibling link of that leaf is up.
#[derive(Debug)]
pub struct MultiLink<A: CompanionLink, B: CompanionLink> {
    /// The first link.
    pub a: A,
    /// The second link.
    pub b: B,
    /// The aggregate state last reported by [`CompanionLink::take_event`].
    up: bool,
    /// The next receive tries `b` first.
    b_first: bool,
    /// The link replies go to (the one the last frame came from, unless set).
    target: Option<Side>,
}

impl<A: CompanionLink, B: CompanionLink> MultiLink<A, B> {
    /// A fan-out over `a` and `b`.
    pub const fn new(a: A, b: B) -> Self {
        Self {
            a,
            b,
            up: false,
            b_first: false,
            target: None,
        }
    }

    /// Whether side `s` still holds the asking client: for a nested fan-out, its target leaf,
    /// not just any of its links.
    fn side_has_asker(&self, s: Side) -> bool {
        match s {
            Side::A => self.a.is_connected() && self.a.reply_target().is_some(),
            Side::B => self.b.is_connected() && self.b.reply_target().is_some(),
        }
    }

    /// Whether the asking client is still connected (its leaf link, for a nested fan-out).
    #[cfg(test)]
    fn has_asker(&self) -> bool {
        self.asker().is_some()
    }

    fn busy(&self, s: Side) -> bool {
        match s {
            Side::A => self.a.is_write_busy(),
            Side::B => self.b.is_write_busy(),
        }
    }

    /// The side of the reply target, while the target leaf is connected. A nested fan-out whose
    /// asking leaf left counts as no target, even with a sibling link still up, so it behaves
    /// as a flat fan-out would.
    fn asker(&self) -> Option<Side> {
        self.target.filter(|&s| self.side_has_asker(s))
    }

    /// Receives from either link (alternating) with `fa` / `fb`; the link that produced the
    /// frame becomes the reply target, and the other link forgets its own.
    fn recv_with<T>(
        &mut self,
        fa: impl FnOnce(&mut A) -> Option<T>,
        fb: impl FnOnce(&mut B) -> Option<T>,
    ) -> Option<T> {
        let first_b = self.b_first;
        let got = if first_b {
            match fb(&mut self.b) {
                Some(t) => Some((t, Side::B)),
                None => fa(&mut self.a).map(|t| (t, Side::A)),
            }
        } else {
            match fa(&mut self.a) {
                Some(t) => Some((t, Side::A)),
                None => fb(&mut self.b).map(|t| (t, Side::B)),
            }
        };
        let (t, side) = got?;
        self.b_first = !first_b;
        self.target = Some(side);
        // Only one client in the whole tree is the asker.
        match side {
            Side::A => self.b.set_reply_target(None),
            Side::B => self.a.set_reply_target(None),
        }
        Some(t)
    }

    /// Sends to every connected link that takes the frame. `Err` only when a connected link
    /// refused and none took it (nothing was sent anywhere then).
    fn send_each(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        let mut took = false;
        let mut refused = false;
        if self.a.is_connected() {
            match self.a.try_send(frame) {
                Ok(()) => took = true,
                Err(LinkBusy) => refused = true,
            }
        }
        if self.b.is_connected() {
            match self.b.try_send(frame) {
                Ok(()) => took = true,
                Err(LinkBusy) => refused = true,
            }
        }
        if refused && !took {
            Err(LinkBusy)
        } else {
            Ok(())
        }
    }
}

impl<A: CompanionLink, B: CompanionLink> CompanionLink for MultiLink<A, B> {
    fn is_connected(&self) -> bool {
        self.a.is_connected() || self.b.is_connected()
    }

    /// As busy as the reply target; with no target connected, busy only when every connected
    /// link is (a link that is not connected is not asked).
    fn is_write_busy(&self) -> bool {
        if let Some(s) = self.asker() {
            return self.busy(s);
        }
        let a = self.a.is_connected();
        let b = self.b.is_connected();
        (a || b) && (!a || self.a.is_write_busy()) && (!b || self.b.is_write_busy())
    }

    /// The reply target's room; with no target connected, whether any link takes a frame.
    fn has_dump_room(&self) -> bool {
        match self.asker() {
            Some(Side::A) => self.a.has_dump_room(),
            Some(Side::B) => self.b.has_dump_room(),
            None => !self.is_write_busy(),
        }
    }

    /// The reply target's answer; with no target connected a reply goes out as a push, which no
    /// client waits for.
    fn would_drop_reply(&self) -> bool {
        match self.asker() {
            Some(Side::A) => self.a.would_drop_reply(),
            Some(Side::B) => self.b.would_drop_reply(),
            None => false,
        }
    }

    /// See the routing rules on [`MultiLink`]. `Ok` when nobody is connected.
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if is_reply(frame)
            && let Some(s) = self.asker()
        {
            // The target first: if it refuses, nobody got a copy, so the retry duplicates
            // nothing.
            match s {
                Side::A => {
                    self.a.try_send(frame)?;
                    self.b.send_copy(frame);
                }
                Side::B => {
                    self.b.try_send(frame)?;
                    self.a.send_copy(frame);
                }
            }
            return Ok(());
        }
        self.send_each(frame)
    }

    /// To the reply target only, through its own trusted send (an untrusted link drops it);
    /// never a copy to the other link. Dropped (`Ok`) when no target is connected.
    fn try_send_trusted(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        match self.asker() {
            Some(Side::A) => self.a.try_send_trusted(frame),
            Some(Side::B) => self.b.try_send_trusted(frame),
            None => Ok(()),
        }
    }

    /// To the reply target only, whatever its trust; never a copy to the other link. Dropped
    /// (`Ok`) when no target is connected.
    fn try_send_private(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        match self.asker() {
            Some(Side::A) => self.a.try_send_private(frame),
            Some(Side::B) => self.b.try_send_private(frame),
            None => Ok(()),
        }
    }

    /// A copy to each connected link where it fits.
    fn send_copy(&mut self, frame: &[u8]) {
        if self.a.is_connected() {
            self.a.send_copy(frame);
        }
        if self.b.is_connected() {
            self.b.send_copy(frame);
        }
    }

    /// `None` once the asking leaf has left (see [`asker`](Self::asker)).
    fn reply_target(&self) -> Option<ClientId> {
        match self.asker()? {
            Side::A => self.a.reply_target().map(|c| c.via(false)),
            Side::B => self.b.reply_target().map(|c| c.via(true)),
        }
    }

    fn set_reply_target(&mut self, to: Option<ClientId>) {
        match to.map(ClientId::split) {
            Some((false, inner)) => {
                self.target = Some(Side::A);
                self.a.set_reply_target(Some(inner));
                self.b.set_reply_target(None);
                // Another client took the leaf link over: the one asked for is gone.
                if self.a.reply_target() != Some(inner) {
                    self.target = None;
                }
            }
            Some((true, inner)) => {
                self.target = Some(Side::B);
                self.b.set_reply_target(Some(inner));
                self.a.set_reply_target(None);
                if self.b.reply_target() != Some(inner) {
                    self.target = None;
                }
            }
            None => {
                self.target = None;
                self.a.set_reply_target(None);
                self.b.set_reply_target(None);
            }
        }
    }

    /// Alternates between the links so neither starves the other.
    fn try_recv(&mut self) -> Option<Frame> {
        self.recv_with(A::try_recv, B::try_recv)
    }

    /// [`try_recv`](CompanionLink::try_recv) with the trust of the leaf link the frame came
    /// over (same alternation), so a TCP link inside a fan-out stays untrusted.
    fn try_recv_with_trust(&mut self) -> Option<(Frame, LinkTrust)> {
        self.recv_with(A::try_recv_with_trust, B::try_recv_with_trust)
    }

    /// Drains the links' own events and reports only the aggregate edge.
    fn take_event(&mut self) -> Option<LinkEvent> {
        loop {
            let pulled = self.a.take_event().is_some() | self.b.take_event().is_some();
            let up = self.is_connected();
            if up != self.up {
                self.up = up;
                return Some(if up {
                    LinkEvent::Connected
                } else {
                    LinkEvent::Disconnected
                });
            }
            if !pulled {
                return None;
            }
        }
    }

    /// Both links hear it; each acts only if it has a connection that cares.
    fn sync_finished(&mut self) {
        self.a.sync_finished();
        self.b.sync_finished();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::vec::Vec;

    use super::*;

    #[derive(Default)]
    struct Fake {
        up: bool,
        busy: bool,
        refuse: bool,
        untrusted: bool,
        sent: Vec<Vec<u8>>,
        rx: VecDeque<Frame>,
        ev: VecDeque<LinkEvent>,
        synced: u32,
        kind: Option<LinkKind>,
    }

    impl TaggedLink for Fake {
        fn try_recv_tagged(&mut self) -> Option<(Frame, LinkKind)> {
            let kind = self.kind.unwrap_or(LinkKind::Usb);
            self.rx.pop_front().map(|f| (f, kind))
        }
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
            if self.refuse || self.busy {
                return Err(LinkBusy);
            }
            self.sent.push(frame.to_vec());
            Ok(())
        }
        /// An untrusted fake drops secrets, as the TCP link does.
        fn try_send_trusted(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
            if self.untrusted {
                return Ok(());
            }
            self.try_send(frame)
        }
        fn try_recv(&mut self) -> Option<Frame> {
            self.rx.pop_front()
        }
        fn take_event(&mut self) -> Option<LinkEvent> {
            self.ev.pop_front()
        }
        fn sync_finished(&mut self) {
            self.synced += 1;
        }
    }

    fn fr(b: u8) -> Frame {
        Frame::from_slice(&[b]).unwrap()
    }

    fn multi() -> MultiLink<Fake, Fake> {
        MultiLink::new(Fake::default(), Fake::default())
    }

    #[test]
    fn connected_if_either() {
        let mut m = multi();
        assert!(!m.is_connected());
        m.b.up = true;
        assert!(m.is_connected());
        m.b.up = false;
        m.a.up = true;
        assert!(m.is_connected());
    }

    /// Reply codes (below 0x80) and a push (0x80 and up), as the companion sends them.
    const REPLY_A: &[u8] = &[0x03, b'a'];
    const REPLY_B: &[u8] = &[0x03, b'b'];
    const PUSH: &[u8] = &[0x83, 7];

    /// `m` with both links connected and `side` (false: `a`, true: `b`) the asker.
    fn asked_by(second: bool) -> MultiLink<Fake, Fake> {
        let mut m = multi();
        m.a.up = true;
        m.b.up = true;
        if second {
            m.b.rx.push_back(fr(0x0A));
        } else {
            m.a.rx.push_back(fr(0x0A));
        }
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        m
    }

    #[test]
    fn without_an_asker_busy_only_when_every_connected_link_is() {
        let mut m = multi();
        m.a.busy = true;
        assert!(!m.is_write_busy());
        m.a.up = true;
        assert!(m.is_write_busy());
        m.b.up = true;
        assert!(!m.is_write_busy(), "b has room");
        m.b.busy = true;
        assert!(m.is_write_busy());
    }

    #[test]
    fn with_an_asker_busy_follows_the_asker_only() {
        let mut m = asked_by(true);
        m.a.busy = true;
        assert!(!m.is_write_busy(), "a stalled other link holds up nobody");
        m.b.busy = true;
        assert!(m.is_write_busy());
        m.a.busy = false;
        assert!(m.is_write_busy());
        // The asker leaves: the rule without an asker applies.
        m.b.up = false;
        assert!(!m.is_write_busy());
    }

    #[test]
    fn a_reply_goes_to_the_asker_and_a_copy_to_the_other_link() {
        let mut m = asked_by(false);
        assert_eq!(m.reply_target(), Some(ClientId::default().via(false)));
        m.try_send(REPLY_A).unwrap();
        assert_eq!(m.a.sent, [REPLY_A]);
        assert_eq!(m.b.sent, [REPLY_A]);
        // A command from the other link moves the target.
        m.b.rx.push_back(fr(0x0A));
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        m.b.busy = true;
        assert_eq!(m.try_send(REPLY_B), Err(LinkBusy));
        assert_eq!(m.a.sent, [REPLY_A], "no copy before the asker took it");
    }

    #[test]
    fn a_stalled_other_link_never_blocks_or_reorders_the_askers_stream() {
        let mut m = asked_by(true);
        m.a.busy = true; // a program holding the USB port open without reading
        let stream: Vec<Vec<u8>> = (0..20u8).map(|i| std::vec![0x03, i]).collect();
        for f in &stream {
            assert_eq!(m.try_send(f), Ok(()));
        }
        assert_eq!(m.b.sent, stream);
        assert!(m.a.sent.is_empty());
        // It frees up mid-stream: it gets whole copies of what follows, the asker is unchanged.
        m.a.busy = false;
        m.try_send(&[0x04, 1]).unwrap();
        assert_eq!(m.a.sent, [std::vec![0x04, 1]]);
        assert_eq!(m.b.sent.len(), 21);
    }

    #[test]
    fn a_reply_refused_by_the_asker_is_retried_without_duplicates() {
        let mut m = asked_by(false);
        m.a.busy = true;
        assert_eq!(m.try_send(REPLY_A), Err(LinkBusy));
        assert_eq!(m.try_send(REPLY_A), Err(LinkBusy));
        assert!(m.b.sent.is_empty());
        m.a.busy = false;
        m.try_send(REPLY_A).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (1, 1));
    }

    #[test]
    fn a_push_goes_to_every_link_that_takes_it() {
        let mut m = asked_by(false);
        m.try_send(PUSH).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (1, 1));
        // The asker busy: the push still reaches the other link, and is not refused.
        m.a.busy = true;
        m.try_send(PUSH).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (1, 2));
        // Every connected link busy: refused, nothing sent, the caller retries.
        m.b.busy = true;
        assert_eq!(m.try_send(PUSH), Err(LinkBusy));
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (1, 2));
        // A busy link that is not connected does not count.
        m.b.up = false;
        m.a.busy = false;
        m.try_send(PUSH).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (2, 2));
    }

    #[test]
    fn a_reply_without_a_connected_asker_goes_out_as_a_push() {
        // No frame received yet.
        let mut m = multi();
        m.a.up = true;
        m.b.up = true;
        assert_eq!(m.reply_target(), None);
        m.a.busy = true;
        m.try_send(REPLY_A).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (0, 1));
        // The asker disconnects mid-reply: the rest goes to whoever takes it.
        let mut m = asked_by(true);
        m.try_send(REPLY_A).unwrap();
        m.b.up = false;
        m.try_send(REPLY_B).unwrap();
        assert_eq!(m.a.sent, [REPLY_A, REPLY_B]);
        assert_eq!(m.b.sent, [REPLY_A]);
        // With one link left, it is retried rather than lost.
        m.a.busy = true;
        assert_eq!(m.try_send(REPLY_B), Err(LinkBusy));
    }

    #[test]
    fn a_pinned_reply_target_survives_commands_from_the_other_link() {
        let mut m = asked_by(false);
        let dump_client = m.reply_target();
        // The other link sends a command; its reply goes to it.
        m.b.rx.push_back(fr(0x0A));
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        let cmd_client = m.reply_target();
        assert_ne!(dump_client, cmd_client);
        // The dump pins its client back.
        m.set_reply_target(dump_client);
        m.b.busy = true;
        m.try_send(REPLY_A).unwrap();
        assert_eq!(m.a.sent, [REPLY_A]);
        assert!(!m.is_write_busy());
        m.set_reply_target(cmd_client);
        assert!(m.is_write_busy());
        m.set_reply_target(None);
        assert_eq!(m.reply_target(), None);
    }

    #[test]
    fn a_secret_goes_to_the_asker_only() {
        let mut m = asked_by(false);
        m.try_send_trusted(REPLY_A).unwrap();
        assert_eq!(m.a.sent, [REPLY_A]);
        assert!(m.b.sent.is_empty(), "never a copy");
        // A busy asker refuses it (retried); nothing reaches the other link.
        m.a.busy = true;
        assert_eq!(m.try_send_trusted(REPLY_B), Err(LinkBusy));
        assert!(m.b.sent.is_empty());
        // An untrusted asker drops it.
        let mut m = asked_by(true);
        m.b.untrusted = true;
        assert_eq!(m.try_send_trusted(REPLY_A), Ok(()));
        assert!(m.a.sent.is_empty() && m.b.sent.is_empty());
        // No connected asker: dropped, not sent to anyone.
        let mut m = asked_by(true);
        m.b.up = false;
        assert_eq!(m.try_send_trusted(REPLY_A), Ok(()));
        assert!(m.a.sent.is_empty());
    }

    #[test]
    fn a_private_reply_goes_to_the_asker_only_whatever_its_trust() {
        let mut m = asked_by(true);
        m.b.untrusted = true;
        m.try_send_private(REPLY_A).unwrap();
        assert_eq!(m.b.sent, [REPLY_A], "an untrusted asker gets it");
        assert!(m.a.sent.is_empty(), "never a copy");
        m.b.busy = true;
        assert_eq!(m.try_send_private(REPLY_B), Err(LinkBusy));
        assert!(m.a.sent.is_empty());
        // The asker gone: dropped, not sent to the other link.
        m.b.up = false;
        assert!(!m.has_asker());
        assert_eq!(m.try_send_private(REPLY_B), Ok(()));
        assert!(m.a.sent.is_empty());
    }

    #[test]
    fn a_nested_asker_whose_leaf_left_counts_as_gone_even_with_its_sibling_up() {
        let mut m = MultiLink::new(multi(), multi());
        for l in [&mut m.a.a, &mut m.a.b, &mut m.b.a] {
            l.up = true;
        }
        // USB (a.a) asks, then leaves; Bluetooth (a.b, its sibling) stays, busy.
        m.a.a.rx.push_back(fr(0x0A));
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        assert!(m.has_asker());
        m.a.a.up = false;
        m.a.b.busy = true;
        assert!(!m.has_asker());
        assert!(!m.a.has_asker());
        // As in a flat fan-out: not busy while another link has room, and the reply goes to
        // whoever takes it instead of waiting on the busy sibling.
        assert!(!m.is_write_busy());
        assert_eq!(m.try_send(REPLY_A), Ok(()));
        assert_eq!(m.b.a.sent, [REPLY_A]);
        assert!(m.a.b.sent.is_empty());
        // Secrets and private replies are dropped, not sent to the sibling or TCP.
        m.a.b.busy = false;
        assert_eq!(m.try_send_trusted(REPLY_B), Ok(()));
        assert_eq!(m.try_send_private(REPLY_B), Ok(()));
        assert!(m.a.b.sent.is_empty());
        assert_eq!(m.b.a.sent, [REPLY_A]);
    }

    #[test]
    fn nested_fan_outs_route_to_the_leaf_that_asked() {
        let mut m = MultiLink::new(multi(), multi());
        for l in [&mut m.a.a, &mut m.a.b, &mut m.b.a, &mut m.b.b] {
            l.up = true;
        }
        m.a.b.rx.push_back(fr(0x0A));
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        let asker = m.reply_target();
        m.a.a.busy = true;
        m.try_send(REPLY_A).unwrap();
        assert_eq!(m.a.b.sent, [REPLY_A]);
        assert!(m.a.a.sent.is_empty());
        assert_eq!((m.b.a.sent.len(), m.b.b.sent.len()), (1, 1));
        // A command on the other branch clears the first branch's target.
        m.b.b.rx.push_back(fr(0x0A));
        assert_eq!(m.try_recv(), Some(fr(0x0A)));
        assert_eq!(m.a.reply_target(), None);
        m.try_send_trusted(REPLY_B).unwrap();
        assert_eq!(m.b.b.sent.last().unwrap(), REPLY_B);
        assert_eq!(m.a.b.sent.len(), 1);
        // Pinning the first asker again reaches the same leaf.
        m.set_reply_target(asker);
        m.try_send_trusted(REPLY_B).unwrap();
        assert_eq!(m.a.b.sent.last().unwrap(), REPLY_B);
        assert_eq!(m.b.b.sent.iter().filter(|f| f == &REPLY_B).count(), 1);
    }

    #[test]
    fn send_with_nobody_connected_is_ok_and_sends_nothing() {
        let mut m = multi();
        assert_eq!(m.try_send(&[1]), Ok(()));
        assert!(m.a.sent.is_empty() && m.b.sent.is_empty());
    }

    #[test]
    fn send_goes_to_every_connected_link_only() {
        let mut m = multi();
        m.a.up = true;
        m.try_send(&[1]).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (1, 0));
        m.b.up = true;
        m.try_send(&[2]).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (2, 1));
    }

    #[test]
    fn a_link_refusing_despite_room_loses_only_its_own_copy() {
        let mut m = asked_by(false);
        // The other link refuses its copy: the asker keeps the reply, nothing is repeated.
        m.b.refuse = true;
        assert_eq!(m.try_send(REPLY_A), Ok(()));
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (1, 0));
        // A push one link refuses still reaches the other.
        assert_eq!(m.try_send(PUSH), Ok(()));
        assert_eq!(m.a.sent.len(), 2);
        // With only the refusing link connected its refusal is reported.
        m.a.up = false;
        assert_eq!(m.try_send(PUSH), Err(LinkBusy));
    }

    #[test]
    fn receive_alternates_and_falls_back() {
        let mut m = multi();
        m.a.rx.extend([fr(1), fr(2), fr(3)]);
        m.b.rx.extend([fr(10), fr(11)]);
        let got: Vec<u8> = core::iter::from_fn(|| m.try_recv()).map(|f| f[0]).collect();
        assert_eq!(got, [1, 10, 2, 11, 3]);
        assert_eq!(m.try_recv(), None);
    }

    #[test]
    fn sync_finished_reaches_both_links() {
        let mut m = multi();
        m.sync_finished();
        assert_eq!((m.a.synced, m.b.synced), (1, 1));
    }

    #[test]
    fn events_are_aggregated_on_zero_to_one_and_one_to_zero() {
        let mut m = multi();
        assert_eq!(m.take_event(), None);
        m.a.up = true;
        m.a.ev.push_back(LinkEvent::Connected);
        assert_eq!(m.take_event(), Some(LinkEvent::Connected));
        assert_eq!(m.take_event(), None);
        // The second link joins: no new event.
        m.b.up = true;
        m.b.ev.push_back(LinkEvent::Connected);
        assert_eq!(m.take_event(), None);
        // One leaves: still up.
        m.a.up = false;
        m.a.ev.push_back(LinkEvent::Disconnected);
        assert_eq!(m.take_event(), None);
        // The last leaves.
        m.b.up = false;
        m.b.ev.push_back(LinkEvent::Disconnected);
        assert_eq!(m.take_event(), Some(LinkEvent::Disconnected));
        assert_eq!(m.take_event(), None);
    }

    #[test]
    fn text_session_events_without_a_connection_raise_nothing() {
        let mut m = multi();
        // A text session: the link raised an event but is not connected.
        m.a.ev
            .extend([LinkEvent::Connected, LinkEvent::Disconnected]);
        assert_eq!(m.take_event(), None);
        assert!(m.a.ev.is_empty());
    }

    #[test]
    fn tagged_receive_alternates_like_receive_and_names_the_source() {
        let mut m = multi();
        m.a.kind = Some(LinkKind::Usb);
        m.b.kind = Some(LinkKind::Ble);
        m.a.rx.extend([fr(1), fr(2)]);
        m.b.rx.extend([fr(10)]);
        let got: Vec<(u8, LinkKind)> = core::iter::from_fn(|| m.try_recv_tagged())
            .map(|(f, k)| (f[0], k))
            .collect();
        assert_eq!(
            got,
            [(1, LinkKind::Usb), (10, LinkKind::Ble), (2, LinkKind::Usb)]
        );
        assert_eq!(m.try_recv_tagged(), None);
    }

    #[test]
    fn nested_tagging_passes_the_leaf_kind_through() {
        let mut m = MultiLink::new(multi(), multi());
        m.a.a.kind = Some(LinkKind::Usb);
        m.a.b.kind = Some(LinkKind::Ble);
        m.b.a.kind = Some(LinkKind::Tcp);
        m.a.a.rx.push_back(fr(1));
        m.a.b.rx.push_back(fr(2));
        m.b.a.rx.push_back(fr(3));
        let mut got: Vec<(u8, LinkKind)> = core::iter::from_fn(|| m.try_recv_tagged())
            .map(|(f, k)| (f[0], k))
            .collect();
        got.sort_by_key(|g| g.0);
        assert_eq!(
            got,
            [(1, LinkKind::Usb), (2, LinkKind::Ble), (3, LinkKind::Tcp)]
        );
    }
}
