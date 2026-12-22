//! Compiles `fw-esp/src/pure` for the host so its unit tests run:
//!
//! ```text
//! cargo test --manifest-path fw-esp/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu
//! ```
//!
//! (`--target` is needed because `fw-esp/.cargo/config.toml` defaults to the chip.)

#![no_std]

#[cfg(test)]
extern crate std;

#[path = "../../src/pure/mod.rs"]
#[allow(missing_docs)]
pub mod pure;

#[cfg(test)]
mod heltec_pins;

#[cfg(test)]
mod tbeam_pins;

#[cfg(test)]
mod g2_pins;

#[cfg(test)]
mod tbeam_supreme_pins;

#[cfg(test)]
mod partitions;

#[cfg(test)]
mod ota_path_matrix;

/// The hardware-free parts of the chip modules (their hardware parts are behind
/// `cfg(target_os = "none")`), for their unit tests.
#[cfg(test)]
#[path = "../../src/chip"]
mod chip {
    pub mod adc1_oneshot;
    pub mod adc2_oneshot;
    pub mod ota;
    pub mod retained;
    pub mod rng;
    pub mod temp;
    pub mod wired;
}

/// The hardware-free parts of the T-Deck modules (feature `tdeck-ui` in the firmware), for their
/// unit tests.
#[cfg(test)]
#[path = "../../src/tdeck"]
mod tdeck {
    pub mod backlight;
    pub mod battery;
}

/// The hardware-free parts of the network modules (features `wifi` and `ota` in the firmware; their
/// hardware parts are behind `cfg(target_os = "none")`), for their unit tests.
#[cfg(test)]
#[path = "../../src/net"]
// The timeouts, buffer sizes and the RNG adapter are used only by the hardware parts.
#[allow(dead_code)]
mod net {
    pub mod conn;
    pub mod dhcpd;
    pub mod ota_http;
    pub mod sntp;
    pub mod softap;
    pub mod tls;
    pub mod wifi;
}

/// The handheld's URL host limit is the TLS layer's, which the firmware hands the host to.
#[cfg(test)]
mod handheld_limits {
    #[test]
    fn the_url_host_limit_is_the_tls_limit() {
        assert_eq!(
            crate::pure::handheld_ota::url::HOST_MAX,
            crate::net::tls::HOST_MAX
        );
    }
}

/// The uplink images' MbedTLS record sizes: the constants of `net_limits` and the features that
/// build them (`tls-small-records` in `fw-esp/Cargo.toml`) say the same, `wifi` turns the
/// feature on, and the handheld's update fetcher (16 KiB download records) does not get it.
#[cfg(test)]
mod tls_records {
    use crate::pure::net_limits::{TLS_IN_CONTENT_LEN, TLS_OUT_CONTENT_LEN};

    const CARGO: &str = include_str!("../../Cargo.toml");

    /// The text of the array of the feature `name` (`name = [ ... ]`).
    fn feature(name: &str) -> &'static str {
        let head = std::format!("\n{name} = [");
        let start = CARGO.find(&head).expect("feature present") + head.len();
        let end = CARGO[start..].find(']').expect("array closes");
        &CARGO[start..start + end]
    }

    #[test]
    fn the_features_match_the_limits() {
        let f = feature("tls-small-records");
        assert!(f.contains(&std::format!(
            "\"mbedtls-rs/ssl-in-content-len-{TLS_IN_CONTENT_LEN}\""
        )));
        assert!(f.contains(&std::format!(
            "\"mbedtls-rs/ssl-out-content-len-{TLS_OUT_CONTENT_LEN}\""
        )));
        // Exactly the two: one size per direction (the largest of several would win).
        assert_eq!(f.matches("content-len").count(), 2);
    }

    #[test]
    fn wifi_has_small_records_and_the_handheld_does_not() {
        assert!(feature("wifi").contains("\"tls-small-records\""));
        assert!(!feature("handheld-ota").contains("tls-small-records"));
        assert!(!feature("handheld-hotspot").contains("tls-small-records"));
    }
}
