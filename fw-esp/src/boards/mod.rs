//! Board modules: pin maps, parking and `SPEC`. The only code that names a board.

pub mod heltec_fem;
pub mod heltec_v3;
pub mod heltec_v4;
pub mod heltec_v4r8;
#[cfg(feature = "tdeck-ui")]
pub mod lilygo_tdeck;
pub mod rak3112;
pub mod xiao_esp32s3;

pub use heltec_v3::HeltecV3;
pub use heltec_v4::HeltecV4;
pub use heltec_v4r8::HeltecV4R8;
#[cfg(feature = "tdeck-ui")]
pub use lilygo_tdeck::LilygoTdeck;
pub use rak3112::Rak3112;
pub use xiao_esp32s3::XiaoEsp32s3;
