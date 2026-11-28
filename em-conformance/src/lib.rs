//! Test-only conformance suites for `embermesh`.
//!
//! The golden vectors live in the `ember-meshcore` repository (`vectors/`, generated from the C++
//! oracle by its `meshcore-conformance` crate and never edited here). The tests in `tests/` replay
//! them into the firmware-level crate: the roles (companion, repeater CLI, KISS modem, room server,
//! sensor), the prefs JSON and the ZephCore policy. This crate has no code of its own; it exists so
//! `ember-meshcore`'s `cargo test --workspace` does not need the firmware repository.
