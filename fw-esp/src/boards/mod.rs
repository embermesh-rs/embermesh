//! Board modules: pin maps, parking and `SPEC`. The only code that names a board.

#[cfg(feature = "tdeck-ui")]
pub mod lilygo_tdeck;
pub mod rak3112;
pub mod xiao_esp32s3;

#[cfg(feature = "tdeck-ui")]
pub use lilygo_tdeck::LilygoTdeck;
pub use rak3112::Rak3112;
pub use xiao_esp32s3::XiaoEsp32s3;
