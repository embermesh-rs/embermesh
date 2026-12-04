//! The repeater's bridge transports on the ESP32-S3 (features `rs232-bridge` and
//! `espnow-bridge`, the `repeater-bridge-*` images).
//!
//! Both serve `em_app::bridge::BRIDGE`, which the role's bridge port (`em_app::bridge::Rs232Port`
//! or `EspNowPort`) talks to: the role sends the link settings at boot when `bridge.enabled` is
//! on and again on every `bridge.*` change, and the transport raises the mesh's bridge event
//! for every packet it queues. Both run on the main executor.
//!
//! - [`uart`]: UART1 on GPIO43 (TX) and GPIO44 (RX), a 3.3 V TTL link with upstream MeshCore's
//!   serial framing (`em_app::bridge::serial_run`).
//! - [`espnow`]: ESP-NOW broadcast on the configured WiFi channel, with upstream's frame and XOR.
//!   It owns the WiFi peripheral in a normal boot; the OTA mode's boot gives it to the hotspot
//!   instead, and the bridge does not run there.

#[cfg(feature = "espnow-bridge")]
pub mod espnow;
#[cfg(feature = "rs232-bridge")]
pub mod uart;

/// Wakes the mesh task for a packet the transport queued.
fn wake_mesh() {
    em_app::MESH.raise(embermesh::role::MeshEvent::BRIDGE_RX);
}
