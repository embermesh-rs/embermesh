//! The companion link (BLE, USB serial or TCP frames) and the console byte stream.

use meshcore::consts::MAX_FRAME_SIZE;

/// One companion protocol frame.
pub type Frame = heapless::Vec<u8, { MAX_FRAME_SIZE }>;

/// The link cannot take a frame now; the sender keeps it and retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkBusy;

/// A change of the link's connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEvent {
    /// A client connected.
    Connected,
    /// The client went away.
    Disconnected,
}

/// How far the companion trusts the link a received frame came over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LinkTrust {
    /// USB (physical access) or Bluetooth (paired): every command is served.
    #[default]
    Trusted,
    /// TCP over WiFi, which has no authentication (as upstream): the companion refuses from it
    /// the private key import, `get wifi.pwd`, signing, the Bluetooth PIN read and set, granting
    /// the remote-CLI permission on a contact, `set find.allow`, `set wifi.keyexport`, and
    /// factory reset (`CMD_FACTORY_RESET` and the CLI `erase`), and the CLI `start dfu`,
    /// `poweroff` and `shutdown`. It also refuses the private key
    /// export, unless the owner turned `wifi.keyexport` on (off by default).
    Untrusted,
}

/// One client of a companion link: a path through nested fan-outs (`MultiLink`) to the leaf link
/// (USB, Bluetooth, TCP) a frame came from. Opaque to the companion, which only hands back what
/// [`CompanionLink::reply_target`] gave it. A plain link has one client, the default. A link
/// whose client can be replaced by another also numbers its [sessions](Self::with_session), so
/// that the new client is not taken for the old one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ClientId(u32);

impl ClientId {
    /// The path is in the low half, the session in the high half.
    const PATH: u32 = 0xFFFF;

    /// This client seen one fan-out up, on the fan-out's `second` branch or its first. Paths
    /// deeper than 16 fan-outs lose their outermost branches.
    #[must_use]
    pub const fn via(self, second: bool) -> Self {
        let path = ((self.0 << 1) | second as u32) & Self::PATH;
        Self((self.0 & !Self::PATH) | path)
    }

    /// This client in session `session` of its leaf link.
    #[must_use]
    pub const fn with_session(self, session: u16) -> Self {
        Self((self.0 & Self::PATH) | ((session as u32) << 16))
    }

    /// The inverse of [`via`](Self::via): the branch of the outermost fan-out and the path below
    /// it.
    #[must_use]
    pub const fn split(self) -> (bool, Self) {
        let path = (self.0 & Self::PATH) >> 1;
        (self.0 & 1 != 0, Self((self.0 & !Self::PATH) | path))
    }
}

/// A framed, non-blocking link to the companion app (`MultiSerialInterface` semantics).
///
/// A fan-out over several links (`MultiLink`) routes as ZephCore 1.19's `CompanionSerial`: a
/// reply (code below 0x80) goes to the [reply target](Self::reply_target), by default the client
/// the last frame was received from, and the others get a [copy](Self::send_copy) only where it
/// fits; a push (0x80 and up) goes to every client.
pub trait CompanionLink {
    /// Whether a client is connected.
    fn is_connected(&self) -> bool;
    /// Whether the next [`try_send`](Self::try_send) would be refused.
    fn is_write_busy(&self) -> bool;
    /// Whether the client that asked takes the next frame of a long reply (the contact dump)
    /// without losing any. A link that is never write-busy because it drops what does not fit
    /// must override it, or most of the dump is lost. Default: not
    /// [write-busy](Self::is_write_busy).
    fn has_dump_room(&self) -> bool {
        !self.is_write_busy()
    }
    /// Whether the next reply to the client that asked would be lost: the link takes it
    /// ([`try_send`](Self::try_send) is `Ok`) and drops it, as TCP does while its queue is full.
    /// A [busy](Self::is_write_busy) link that refuses the frame loses nothing, because the sender
    /// retries: false. Default: false.
    fn would_drop_reply(&self) -> bool {
        false
    }
    /// Queues a whole frame or nothing.
    ///
    /// # Errors
    ///
    /// [`LinkBusy`] when the frame cannot be taken now.
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy>;
    /// Like [`try_send`](Self::try_send), for a frame that carries a secret (the private key, the
    /// WiFi password): it goes only to [`LinkTrust::Trusted`] links and is dropped for the
    /// others. A fan-out sends it to the reply target only, never as a copy to another client.
    /// Default: [`try_send`](Self::try_send), for a link that is trusted; a link without
    /// authentication, and a fan-out holding one, must override it.
    ///
    /// # Errors
    ///
    /// [`LinkBusy`] when the frame cannot be taken now.
    fn try_send_trusted(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        self.try_send(frame)
    }
    /// Like [`try_send`](Self::try_send), for a reply meant for the asking client alone (the
    /// contact dump, the private key a TCP app may export): a fan-out sends it to the [reply target](Self::reply_target) only, never
    /// a copy to another client, and drops it when no target is connected. Unlike
    /// [`try_send_trusted`](Self::try_send_trusted) an untrusted target gets it. Default:
    /// [`try_send`](Self::try_send) (a plain link has one client).
    ///
    /// # Errors
    ///
    /// [`LinkBusy`] when the frame cannot be taken now.
    fn try_send_private(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        self.try_send(frame)
    }
    /// Sends a copy of `frame` where it fits now and drops it where it does not: never
    /// [`LinkBusy`], never waits. A fan-out sends it to each of its connected links this way.
    /// Default: [`try_send`](Self::try_send) when connected and not write-busy.
    fn send_copy(&mut self, frame: &[u8]) {
        if self.is_connected() && !self.is_write_busy() {
            let _ = self.try_send(frame);
        }
    }
    /// The client replies go to now: the one the last frame was received from, unless
    /// [`set_reply_target`](Self::set_reply_target) chose another. `None` before any frame, and
    /// once that client has left: for a fan-out, once the leaf link it names is gone, even while
    /// another link is up. Default: the one client of a plain link (gone when
    /// [`is_connected`](Self::is_connected) is false).
    fn reply_target(&self) -> Option<ClientId> {
        Some(ClientId::default())
    }
    /// Sends the following replies to `to` (a value [`reply_target`](Self::reply_target) gave),
    /// until the next received frame or call. `None`: no client asked, so a reply goes to every
    /// client as a push does. A client that has left, or that another replaced on its leaf link,
    /// counts as none. Default: nothing (a plain link has one client).
    fn set_reply_target(&mut self, _to: Option<ClientId>) {}
    /// The next received frame, if any.
    fn try_recv(&mut self) -> Option<Frame>;
    /// Like [`try_recv`](Self::try_recv) (it consumes the same frames: call one or the other),
    /// with the trust of the link the frame came over. Default: every frame is
    /// [`LinkTrust::Trusted`]; a link without authentication, and a fan-out holding one, must
    /// override it.
    fn try_recv_with_trust(&mut self) -> Option<(Frame, LinkTrust)> {
        self.try_recv().map(|f| (f, LinkTrust::Trusted))
    }
    /// The next connection event. On [`LinkEvent::Disconnected`] the companion cancels
    /// sync-pending, the contact iterator and sign state.
    fn take_event(&mut self) -> Option<LinkEvent>;
    /// The app's initial sync is complete (the companion has answered "no more messages"). BLE
    /// uses it to request its relaxed connection parameters once per connection (ZephCore
    /// `zephcore_ble_conn_params_ready`). Default: nothing.
    fn sync_finished(&mut self) {}
}

/// Whether `client` is still connected to `link`, in the same session. The reply target stays as
/// it is. A function rather than a method, so that an image holds it once, not per link type.
pub(crate) fn has_client(link: &mut dyn CompanionLink, client: Option<ClientId>) -> bool {
    let target = link.reply_target();
    link.set_reply_target(client);
    let here = link.is_connected() && link.reply_target().is_some();
    link.set_reply_target(target);
    here
}

/// A byte console (USB CDC or stdin).
pub trait Console {
    /// Reads waiting bytes into `buf` without blocking; 0 means nothing is waiting.
    fn read(&mut self, buf: &mut [u8]) -> usize;
    /// Writes best effort; drops what does not fit.
    fn write(&mut self, data: &[u8]);
    /// Bytes [`write`](Self::write) accepts now without dropping. Raw-stream roles (KISS) write
    /// only whole frames that fit.
    fn write_room(&self) -> usize {
        usize::MAX
    }
}

/// The link of a server role: never connected, no traffic.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NullLink;

impl CompanionLink for NullLink {
    fn is_connected(&self) -> bool {
        false
    }
    fn is_write_busy(&self) -> bool {
        false
    }
    /// Accepts and discards the frame.
    fn try_send(&mut self, _frame: &[u8]) -> Result<(), LinkBusy> {
        Ok(())
    }
    fn try_recv(&mut self) -> Option<Frame> {
        None
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        None
    }
}

/// A console with no input that discards output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NullConsole;

impl Console for NullConsole {
    fn read(&mut self, _buf: &mut [u8]) -> usize {
        0
    }
    fn write(&mut self, _data: &[u8]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_link_is_inert() {
        let mut l = NullLink;
        assert!(!l.is_connected() && !l.is_write_busy() && !l.would_drop_reply());
        assert_eq!(l.try_send(&[1, 2]), Ok(()));
        assert_eq!(l.try_recv(), None);
        assert_eq!(l.take_event(), None);
        assert_eq!(l.reply_target(), Some(ClientId::default()));
        l.set_reply_target(None);
        l.send_copy(&[1]);
        assert_eq!(l.try_send_private(&[1]), Ok(()));
    }

    #[test]
    fn client_id_paths_round_trip_through_nested_fan_outs() {
        let leaf = ClientId::default();
        let id = leaf.via(true).via(false);
        assert_eq!(id.split(), (false, leaf.via(true)));
        assert_eq!(id.split().1.split(), (true, leaf));
        assert_ne!(leaf.via(true), leaf.via(false));
    }

    #[test]
    fn null_console_is_inert() {
        let mut c = NullConsole;
        let mut b = [0u8; 4];
        assert_eq!(c.read(&mut b), 0);
        c.write(b"x");
    }
}
