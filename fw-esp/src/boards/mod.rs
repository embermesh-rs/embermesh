//! Board modules: pin maps, parking and `SPEC`. The only code that names a board.

pub mod heltec_fem;
pub mod heltec_v3;
pub mod heltec_v4;
pub mod heltec_v4r8;
// Only with the fan control: a T-Beam 1W image without it would leave its PA fan uncontrolled.
#[cfg(feature = "pa-fan")]
pub mod lilygo_tbeam_1w;
#[cfg(feature = "tdeck-ui")]
pub mod lilygo_tdeck;
// Only with the power chip's driver: without it the radio has no supply.
#[cfg(feature = "axp2101")]
pub mod lilygo_tbeam_supreme;
pub mod rak3112;
// Only with the external-PA drive setting: without it `PaMode::External` is the bare chip's table.
#[cfg(feature = "external-pa")]
pub mod station_g2;
pub mod xiao_esp32s3;

pub use heltec_v3::HeltecV3;
pub use heltec_v4::HeltecV4;
pub use heltec_v4r8::HeltecV4R8;
#[cfg(feature = "pa-fan")]
pub use lilygo_tbeam_1w::LilygoTbeam1w;
#[cfg(feature = "axp2101")]
pub use lilygo_tbeam_supreme::LilygoTbeamSupreme;
#[cfg(feature = "tdeck-ui")]
pub use lilygo_tdeck::LilygoTdeck;
pub use rak3112::Rak3112;
#[cfg(feature = "external-pa")]
pub use station_g2::StationG2;
pub use xiao_esp32s3::XiaoEsp32s3;
