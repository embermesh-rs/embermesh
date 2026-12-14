//! The one source of truth for the firmware version.
//!
//! The displayed version is `<upstream MeshCore version>.<EmberMesh revision>`, so a user sees
//! which MeshCore release EmberMesh is based on. Cargo package versions stay at three-part semver
//! and are not used for display.

/// Upstream MeshCore version this firmware is based on (`FIRMWARE_VERSION` without the `v`).
pub const MESHCORE_BASE: &str = "1.19.0";

/// EmberMesh revision on top of [`MESHCORE_BASE`]; bump it for each EmberMesh release.
pub const EMBERMESH_REVISION: u32 = 1;

/// Bare version, `1.19.0.1` (the ESP32-S3 app descriptor's `version`, 9 bytes; the field holds 31).
pub const VERSION: &str = concat!("1.19.0", ".", "1");

/// Short version, `v1.19.0.1` (boot UI line).
pub const VERSION_SHORT: &str = concat!("v", "1.19.0", ".", "1");

/// Full version, `EmberMesh v1.19.0.1` (`ver` reply, boot banner, DEVICE_INFO `version`; 19 bytes,
/// within its 20-byte field).
pub const FIRMWARE_VERSION: &str = concat!("EmberMesh v", "1.19.0", ".", "1");

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    #[test]
    fn constants_agree() {
        assert_eq!(VERSION, format!("{MESHCORE_BASE}.{EMBERMESH_REVISION}"));
        assert_eq!(VERSION_SHORT, format!("v{VERSION}"));
        assert_eq!(
            VERSION_SHORT,
            format!("v{MESHCORE_BASE}.{EMBERMESH_REVISION}")
        );
        assert_eq!(FIRMWARE_VERSION, format!("EmberMesh {VERSION_SHORT}"));
        assert!(
            FIRMWARE_VERSION.len() <= 20,
            "DEVICE_INFO version field is 20 bytes"
        );
    }

    /// The base must equal upstream's `FIRMWARE_VERSION`; skipped when the checkout is absent.
    #[test]
    fn base_matches_upstream_meshcore() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../meshcore/examples/companion_radio/MyMesh.h"
        );
        let Ok(text) = std::fs::read_to_string(path) else {
            std::eprintln!("skipped: {path} not present");
            return;
        };
        let line = text
            .lines()
            .find(|l| l.contains("#define FIRMWARE_VERSION"))
            .expect("upstream defines FIRMWARE_VERSION");
        let upstream = line.split('"').nth(1).expect("quoted value");
        assert_eq!(upstream, format!("v{MESHCORE_BASE}"));
    }
}
