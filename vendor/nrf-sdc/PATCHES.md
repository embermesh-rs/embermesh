# Local patches to nrf-sdc 0.4.0

crates.io `nrf-sdc` 0.4.0, copied unchanged except for the change below (the `.cargo-ok` and
`.cargo_vcs_info.json` registry markers were dropped). fw-nrf uses it through `[patch.crates-io]`
with the `fault-hook` feature; it is not used by the spikes.

## 1. `fault-hook` feature: the fault handler records its cause (D154)

**Why.** fw-nrf builds release images with `-Cpanic=immediate-abort`, which removes the panic
message the old handler classified (`SoftdeviceController: file:line`). With the new feature
`fault-hook`, `fault_handler` calls the application's `embermesh_fault_hook(1) -> !` (an
`extern "Rust"` symbol, defined in `fw-nrf/src/chip/boot.rs`) instead of `panic!`, so the firmware
writes the `sdc fault` marker itself and resets. Without the feature the handler is unchanged.
Files: `Cargo.toml` (feature), `src/sdc.rs`. The same hook serves `nrf-mpsl` (kind 0).
