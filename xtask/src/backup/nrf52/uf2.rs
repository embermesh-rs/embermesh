//! UF2 files for the nRF52840 bootloader: reading the bootloader's `CURRENT.UF2` into an app
//! image, writing an app image back as a UF2, and checking a UF2 before it is flashed.
//!
//! The format code is `em_backup::uf2` (shared with the web flasher); this file gives it xtask's
//! error type. The checks match `fw-nrf/tools/check_uf2.py`.

use crate::{Error, Result};

pub use em_backup::uf2::{APP_LIMIT, AppImage, Block, PAYLOAD, Span};
/// Test helpers of the e2e and sim modules.
#[cfg(test)]
pub use em_backup::uf2::{FAMILY, Writer, encode};

fn conv(e: em_backup::Error) -> Error {
    Error::from(e.to_string())
}

/// Parses a UF2 file of 256-byte data blocks.
///
/// # Errors
///
/// See [`em_backup::uf2::parse`].
pub fn parse(bytes: &[u8]) -> Result<Vec<Block>> {
    em_backup::uf2::parse(bytes).map_err(conv)
}

/// Checks a UF2 file the way `check_uf2.py` does and returns what it covers.
///
/// # Errors
///
/// See [`em_backup::uf2::check_app`].
pub fn check_app(bytes: &[u8], base: u32, limit: u32) -> Result<Span> {
    em_backup::uf2::check_app(bytes, base, limit).map_err(conv)
}

/// Cuts the app area `[base, limit)` out of a `CURRENT.UF2`.
///
/// # Errors
///
/// See [`em_backup::uf2::app_from_current`].
pub fn app_from_current(
    bytes: &[u8],
    base: u32,
    limit: u32,
    require_all: bool,
) -> Result<AppImage> {
    em_backup::uf2::app_from_current(bytes, base, limit, require_all).map_err(conv)
}

/// The UF2 that puts `app` back.
///
/// # Errors
///
/// See [`em_backup::uf2::app_to_uf2`].
pub fn app_to_uf2(app: &AppImage, cover_to: u32) -> Result<Vec<u8>> {
    em_backup::uf2::app_to_uf2(app, cover_to).map_err(conv)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u32 = 0x27000;

    fn sparse(len: usize) -> AppImage {
        AppImage {
            base: BASE,
            bytes: (0..(APP_LIMIT - BASE) as usize)
                .map(|i| if i < len { (i % 251) as u8 } else { 0xFF })
                .collect(),
        }
    }

    #[test]
    fn check_app_matches_check_uf2_py() {
        let ok = app_to_uf2(&sparse(4096), 0).unwrap();
        assert!(check_app(&ok, BASE, APP_LIMIT).is_ok());
        let mut w = Writer::new(BASE, 0xD_4000);
        w.push(BASE, &[1; PAYLOAD]).unwrap();
        w.push(0xD_0000, &[1; PAYLOAD]).unwrap();
        let high = w.finish();
        assert!(check_app(&high, BASE, APP_LIMIT).is_err());
        // The same files through the script.
        let py =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-nrf/tools/check_uf2.py");
        let dir = std::env::temp_dir().join(format!("xtask-uf2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes, want_ok) in [("ok.uf2", &ok, true), ("high.uf2", &high, false)] {
            let f = dir.join(name);
            std::fs::write(&f, bytes).unwrap();
            let run = crate::platform::python().map(|mut c| {
                c.arg("-I")
                    .arg(&py)
                    .arg(&f)
                    .arg(format!("{BASE:#x}"))
                    .output()
            });
            if let Ok(Ok(o)) = run {
                assert_eq!(o.status.success(), want_ok, "{name}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn errors_carry_over_with_their_text() {
        let e = parse(&[0; 511]).unwrap_err().to_string();
        assert!(e.contains("not a multiple of 512"), "{e}");
    }
}
