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
mod partitions;

#[cfg(test)]
mod ota_path_matrix;

/// The hardware-free parts of the chip modules (their hardware parts are behind
/// `cfg(target_os = "none")`), for their unit tests.
#[cfg(test)]
#[path = "../../src/chip"]
mod chip {
    pub mod adc1_oneshot;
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
