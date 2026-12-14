//! The handheld's network side (feature `handheld-ota`, the LilyGo T-Deck): the on-demand WiFi
//! next to BLE ([`wifi`]). The update logic that needs no hardware is in
//! [`crate::pure::handheld_ota`].

pub mod wifi;
