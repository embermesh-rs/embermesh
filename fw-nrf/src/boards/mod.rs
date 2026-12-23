//! Board modules: pin maps, `park()` and `SPEC`. The only code that names a board.

// The nRF52840 boards.
#[cfg(feature = "nrf52840")]
pub mod elecrow_thinknode_m1;
#[cfg(feature = "nrf52840")]
pub mod elecrow_thinknode_m3;
#[cfg(feature = "nrf52840")]
pub mod heltec_t096;
#[cfg(feature = "nrf52840")]
pub mod heltec_t1;
#[cfg(feature = "nrf52840")]
pub mod heltec_t114;
#[cfg(feature = "nrf52840")]
pub mod lilygo_techo;
#[cfg(feature = "nrf52840")]
pub mod lilygo_techo_lite;
#[cfg(feature = "nrf52840")]
pub mod rak3401_1w;
#[cfg(feature = "nrf52840")]
pub mod rak4631;
#[cfg(feature = "nrf52840")]
pub mod rak_wismesh_tag;
#[cfg(feature = "nrf52840")]
pub mod seeed_sensecap_solar;
#[cfg(feature = "nrf52840")]
pub mod seeed_t1000e;
#[cfg(feature = "nrf52840")]
pub mod seeed_wio_tracker_l1;
#[cfg(feature = "nrf52840")]
pub mod xiao_nrf52840;

// The nRF54L15 boards.
#[cfg(feature = "nrf54l15")]
pub mod ablabs_xiao_nrf54l15_lr2021;
#[cfg(feature = "nrf54l15")]
pub mod xiao_nrf54l15;
