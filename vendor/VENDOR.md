# Vendored crates

Copies of crates.io releases, wired in through `[patch.crates-io]` in `fw-nrf/Cargo.toml` and
`fw-esp/Cargo.toml` (and the workspace `Cargo.toml` for littlefs2 and trouble-host). Each patched crate documents
its changes in its own `PATCHES.md`. The `.cargo_vcs_info.json`/`.cargo-ok` registry markers were dropped.

`curve25519-dalek` is patched too, but lives in the `ember-meshcore` repository
(`vendor/curve25519-dalek`, see its `vendor/VENDOR.md`) and is reached through that path.
`vendor/meshcore/` is not a crate: it holds MeshCore's `uf2conv.py` for `cargo xtask`
(see its `UPSTREAM` file).

| Directory | Crate and version | Source | Registry checksum (SHA-256 of the .crate, from `Cargo.lock`) | License | Patched |
| --- | --- | --- | --- | --- | --- |
| `p256-cortex-m4` | p256-cortex-m4 0.1.0-alpha.6 | crates.io, https://github.com/ycrypto/p256-cortex-m4 | `647353e42d97cbbc7018cb27c0258a7f5ec1db69a0ac336bd954f468a66af38a` | MIT | yes, see its PATCHES.md |
| `p256-cortex-m4-sys` | p256-cortex-m4-sys 0.1.0 | crates.io, https://github.com/ycrypto/p256-cortex-m4-sys (wraps Emil Lenngren's P256-Cortex-M4) | `54a73da4b90c4bb139ff5cca5526f796451cfeea58f5915bc739df36803977de` | MIT (`P256-Cortex-M4/LICENSE.txt`: Emil Lenngren, Shortcut Labs AB) | `build.rs` only: check-cfg line, config defines; see its PATCHES.md |
| `trouble-host` | trouble-host 0.8.0 | crates.io, https://github.com/embassy-rs/trouble | `19a566cc37ceaff5cc2a6ff8cc02debd1ee6b95d59ced8830d005da8b080cbe9` | Apache-2.0 OR MIT | yes, see its PATCHES.md: LESC secrets wiped (cortex-m4 backend); RustCrypto `p256` opt-in (`security-rustcrypto`) and on 0.14 (RUSTSEC-2026-0387); peer X-coordinate refusal on both backends; secrets wiped on the RustCrypto path too; `host-rng-seed` (application seed XORed into the `LE_Rand` seed, then wiped); `aes` 0.9/`cmac` 0.8; packet pool in `.bss`; central pairing only with `central`; `Cargo.lock` re-resolved; GAP builder with Zephyr's GATT/GAP layout (Service Changed first, writable Device Name, PPCP; 248-byte name limit; CCCD read permission follows write; `indicate_raw_unencrypted`; section 13); pairing f5/f6 and pairing-state keys use the over-the-air peer address (`peer_air_addr`), not the bond's identity; a pairing never replaces a stronger bond, bonds are replaced only by equal address or IRK, `set_require_mitm` refuses Just Works at the Pairing Request; a deferred resolving-list update is re-queued, not dropped (section 14); wired in fw-nrf, fw-esp and the workspace (host, `security-rustcrypto`) |
| `nrf-mpsl` | nrf-mpsl 0.4.0 | crates.io (embassy-rs/nrf-sdc) | see its PATCHES.md | MIT OR Apache-2.0 | yes |
| `nrf-sdc` | nrf-sdc 0.4.0 | crates.io (embassy-rs/nrf-sdc) | `Cargo.lock` of the registry copy (not recorded for a path dependency); see its PATCHES.md | MIT OR Apache-2.0 | yes: `fault-hook` feature |
| `littlefs2` | littlefs2 0.8.1 | crates.io, https://github.com/trussed-dev/littlefs2 | `162d215700412b0173e3c8cfde130176fb799beccdd3d8db7cee57be3fb72ada` | MIT OR Apache-2.0 | yes, see its PATCHES.md: `Config::disk_version` (mounts a Zephyr 2.1 volume); `ReadDir` skips entries whose name or type it cannot represent (they panicked, broke the ASCII guarantee or gave a path outside the directory) |
| `embedded-sdmmc` | embedded-sdmmc 0.10.0 | crates.io, https://github.com/rust-embedded-community/embedded-sdmmc-rs | `3fc3ac32bcb461732f1cbc1f199ae3c09f150b18ac6f48a560bef91e0d73ca30` | MIT OR Apache-2.0 | yes, see its PATCHES.md: cluster numbers from the card range-checked (`next_cluster` no longer panics, `cluster_to_block` returns an error instead of wrapping), chain walks bounded (a looped chain is an error), boot sector sizes checked, no cluster past the end of the volume handed out on a full card; wired in the workspace (em-sdstore) and fw-esp |
| `embassy-nrf` | embassy-nrf 0.11.0 | crates.io, https://github.com/embassy-rs/embassy | `82051f67e8a06a8faebd183f62cfade184c96be68126c5f064abb8223a591ff1` | MIT OR Apache-2.0 | yes: `time_driver.rs` GRTC compare channel 0 (not 11, shared with MPSL); nRF54L `buffered_uarte/v2.rs` drops and counts instead of panicking; `cracen.rs` bounded waits, error state, ENABLE read-modify-write; see its PATCHES.md; wired in fw-nrf only |
| `lua` | PUC-Rio Lua 5.4.9, C sources (not a crate) | https://www.lua.org/ftp/lua-5.4.9.tar.gz | `2335b6c582a52654f94612bf10d2f4672805d05329aa6568b1d8cd9e5c6fb8e6` (of the `.tar.gz`, as published on https://www.lua.org/ftp/) | MIT (`LICENSE`; Lua.org, PUC-Rio) | yes, see its PATCHES.md: a stop that no script code survives, polled before every instruction and in long C loops; C stack limit; no addresses shown to scripts; no files, precompiled chunks, `load`, `string.dump`, to-be-closed variables or `__gc`; only the files `em-lua` needs, which builds them (`em-lua/build.rs`) |

To verify an unpatched crate: `cargo download`/`cargo vendor` the same version and diff the tree.
Only the files named in the PATCHES.md of each directory differ from the registry copy
(`Cargo.lock` carries no checksum for a path dependency, so the table above is the record).
