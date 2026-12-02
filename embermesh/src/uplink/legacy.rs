//! The single-broker port the observer role still uses. The observer moves onto the
//! multi-broker [`UplinkPort`](super::UplinkPort) when it is rebuilt on the uplink add-on; this
//! module goes away then.

use super::{LinkState, Reconnect, SntpSample, TopicKind, UplinkConfig};

/// News from the network side since the last call to [`UplinkPort::take_news`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UplinkNews {
    /// A broker session came up.
    pub connected: bool,
    /// A new time reading, if any.
    pub sntp: Option<SntpSample>,
}

/// The role's view of the network. Synchronous and non-blocking.
pub trait UplinkPort {
    /// Applies a new configuration; `reconnect` says what to tear down.
    fn configure(&mut self, cfg: &UplinkConfig, reconnect: Reconnect);
    /// Sets the broker CA (PEM) for the next connect; empty clears it.
    fn set_ca(&mut self, pem: &[u8]);
    /// Queues a QoS 0, not retained message. `false` means it was dropped.
    fn publish(&mut self, topic: TopicKind, payload: &[u8]) -> bool;
    /// The current link state.
    fn link(&self) -> LinkState;
    /// Takes the news since the last call.
    fn take_news(&mut self) -> UplinkNews;
}
