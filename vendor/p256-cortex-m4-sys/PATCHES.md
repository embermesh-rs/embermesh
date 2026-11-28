# Local patches to p256-cortex-m4-sys 0.1.0

crates.io `p256-cortex-m4-sys` 0.1.0 (SHA-256 `54a73da4...977de`), copied unchanged except
for `build.rs` (items 1 and 3 below).

## 1. `build.rs`: `cargo:rustc-check-cfg=cfg(cortex_m4)`

Silences the `unexpected_cfgs` warning for the `cortex_m4` cfg the build script sets. The C and
assembly sources (`P256-Cortex-M4/`, MIT, Emil Lenngren / Shortcut Labs AB) are untouched; the
`fw-nrf` build compiles them with the C wrapper `vendor/cshim/clang-thumb` (clang, `-march=armv7e-m`; see item 2 for the float ABI).

## 3. `build.rs`: only what LESC needs is compiled

The assembly is one `.text` section, so the linker cannot drop routines; the `#if include_*`
guards in `P256-Cortex-M4/p256-cortex-m4-config.h` are the only way. `build.rs` now defines, for
the C and assembly build:

| define | value | effect |
| --- | --- | --- |
| `include_p256_verify`, `include_p256_sign` | 0 | no ECDSA |
| `include_p256_raw_scalarmult_generic`, `include_p256_raw_scalarmult_base` | 0 | no raw scalar multiplication API |
| `include_p256_to_octet_string_compressed`, `include_p256_to_octet_string_hybrid` | 0 | only the uncompressed encoding |
| `use_mul_for_sqr` | 1 | squaring reuses the multiplication routine (smaller, slower) |
| `use_fast_p256_basemult` | 0 | key generation uses the generic scalar multiplication; the 1 KiB base-point table goes |

Kept: key generation, ECDH, decode (including compressed points: `include_p256_decompress_point`
stays 1, because the SEC1 vectors of `--p256-selftest` accept a compressed point and one check failed
with it off) and uncompressed encode of a point. The Rust wrappers for the
dropped routines (`sign`, `verify`, compressed encoding) stay in `p256-cortex-m4` and are never
called by trouble-host, so fat LTO drops them; calling one from fw-nrf would fail at link time.
Checked by the 766-check `--p256-selftest` image and the host tests. The two speed-for-size trades
(`use_mul_for_sqr`, `use_fast_p256_basemult=0`) make key generation and DH slower than the upstream defaults.
