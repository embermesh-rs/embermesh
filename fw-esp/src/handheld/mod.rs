//! The handheld's network side (feature `handheld-ota`, the LilyGo T-Deck): the on-demand WiFi
//! next to BLE ([`wifi`]), the update controller every update source feeds ([`ota`]), the web
//! upload page on the WiFi address ([`web`]), the update URL's fetcher ([`fetch`]) and the
//! Bluetooth upload ([`ble_ota`]). The update logic that needs no hardware is in
//! [`crate::pure::handheld_ota`].

pub mod ble_ota;
pub mod fetch;
pub mod ota;
pub mod web;
pub mod wifi;
