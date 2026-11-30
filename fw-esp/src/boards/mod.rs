//! Board modules: pin maps, parking and `SPEC`. The only code that names a board.

pub mod rak3112;
pub mod xiao_esp32s3;

pub use rak3112::Rak3112;
pub use xiao_esp32s3::XiaoEsp32s3;
