//! The uplink add-on: what a role embeds to publish what it hears. Roles reach it through
//! [`UplinkHook`]; [`NoUplink`] is the build without an uplink and costs nothing.

use heapless::String as HString;
use meshcore::identity::LocalIdentity;
use meshcore::packet::Packet;

use super::SntpSample;
use crate::effects::ModemConfig;
use crate::storage::{Storage, StoreError};

/// Longest CLI reply the hook writes.
pub const CLI_REPLY_MAX: usize = 256;

/// What the hook did with a CLI line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliOutcome {
    /// Not an uplink command; the role handles the line.
    NotMine,
    /// Handled; the reply is written. `save` asks for [`SaveMask::UPLINK`].
    ///
    /// [`SaveMask::UPLINK`]: crate::effects::SaveMask::UPLINK
    Done {
        /// The settings changed and must be written.
        save: bool,
    },
}

/// What the role knows that goes into the status message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StatusFacts<'a> {
    /// The node name.
    pub name: &'a str,
    /// The board name.
    pub model: &'a str,
    /// The radio settings in use.
    pub radio: ModemConfig,
    /// The role forwards packets.
    pub repeat: bool,
    /// Seconds since the role started.
    pub uptime_secs: u32,
    /// Radio noise floor, dBm.
    pub noise_floor: i16,
    /// Radio receive errors.
    pub recv_errors: u32,
}

/// The seam between a role and its uplink. Every method is cheap and never blocks on the
/// network.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait UplinkHook {
    /// Reads the uplink settings from `st`; `pubkey` and `name` build the topics and client id.
    async fn load<S: Storage>(
        &mut self,
        st: &mut S,
        pubkey: &[u8; 32],
        name: &str,
    ) -> Result<(), StoreError>;
    /// Writes the uplink settings (when the role saves [`SaveMask::UPLINK`]).
    ///
    /// [`SaveMask::UPLINK`]: crate::effects::SaveMask::UPLINK
    async fn save<S: Storage>(&self, st: &mut S) -> Result<(), StoreError>;
    /// Offers a CLI line to the hook.
    fn cli(&mut self, line: &str, reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome;
    /// A received frame as the radio delivered it.
    fn on_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]);
    /// A received frame, decoded, with its score and the trusted time.
    fn on_rx(&mut self, pkt: &Packet, score: f32, epoch: u32);
    /// Periodic work: the news from the network, status messages and tokens. Returns a new
    /// time reading, if there was one, and the next time (ms) it wants to run.
    fn service(
        &mut self,
        now_ms: u32,
        trusted_epoch: Option<u32>,
        id: &LocalIdentity,
        f: &StatusFacts<'_>,
    ) -> (Option<SntpSample>, u32);
    /// Whether the uplink is turned on.
    fn enabled(&self) -> bool;
}

/// No uplink: every method does nothing. The builds without WiFi use it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoUplink;

impl UplinkHook for NoUplink {
    async fn load<S: Storage>(
        &mut self,
        _st: &mut S,
        _pubkey: &[u8; 32],
        _name: &str,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn save<S: Storage>(&self, _st: &mut S) -> Result<(), StoreError> {
        Ok(())
    }

    fn cli(&mut self, _line: &str, _reply: &mut HString<CLI_REPLY_MAX>) -> CliOutcome {
        CliOutcome::NotMine
    }

    fn on_rx_raw(&mut self, _snr: f32, _rssi: f32, _raw: &[u8]) {}

    fn on_rx(&mut self, _pkt: &Packet, _score: f32, _epoch: u32) {}

    fn service(
        &mut self,
        _now_ms: u32,
        _trusted_epoch: Option<u32>,
        _id: &LocalIdentity,
        _f: &StatusFacts<'_>,
    ) -> (Option<SntpSample>, u32) {
        (None, u32::MAX)
    }

    fn enabled(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_uplink_is_zero_sized_and_inert() {
        assert_eq!(core::mem::size_of::<NoUplink>(), 0);
        let mut n = NoUplink;
        let mut reply = HString::new();
        assert_eq!(n.cli("uplink.enable on", &mut reply), CliOutcome::NotMine);
        assert!(reply.is_empty());
        assert!(!n.enabled());
        n.on_rx_raw(0.0, 0.0, &[1, 2]);
    }
}
