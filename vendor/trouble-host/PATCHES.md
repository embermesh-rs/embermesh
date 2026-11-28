# Local patches to trouble-host 0.8.0

crates.io `trouble-host` 0.8.0 (SHA-256 `19a566cc...cbe9`), copied unchanged except for the
changes below. fw-nrf uses it through `[patch.crates-io]` with the `security-p256-cortex-m4`
feature (LESC P-256 on the P256-Cortex-M4 assembly instead of RustCrypto `p256`). Everything
here is under that feature (or `selftest`); the default RustCrypto path is unchanged.

## 1. LESC secrets are wiped (`src/security_manager/crypto.rs`)

- `DHKey` (the `[u8; 32]` of the cortex-m4 build) derives `Zeroize` and `ZeroizeOnDrop`, so the
  DHKey is wiped when the pairing state drops it. (`DHKey::clone` copies are wiped too.)
- `SecretKey::dh_key`: the peer point buffer (public data) is a `Zeroizing`; the `SharedSecret` from
  `agree` is wiped on drop (p256-cortex-m4 patch) and is copied once, straight into the returned
  `DHKey` (`dh_from_agree`), with no intermediate `Zeroizing`/by-value copy.
- `DHKey::f5` MACs the DHKey in place (no by-value copy) and wipes the intermediate key T
  (`Key::wipe`) once the second CMAC has taken it. `aes/zeroize` and `cmac/zeroize` are enabled by
  `security-p256-cortex-m4`, so the AES key schedules and the CMAC core (cipher and running
  state) are wiped on drop. The CMAC subkeys K1 and K2 are not in that core: `cmac` 0.8's
  `CmacCore` holds only `{cipher, state}`, and the subkeys are stack locals of
  `finalize_fixed_core`, never zeroized. `f4`, `f5`, `f6` and `g2` therefore call
  `p256_cortex_m4::wipe_stack_below()` (see section 5 of `vendor/p256-cortex-m4/PATCHES.md`) before they return, which zeroes 2 KiB
  of dead stack below the call site and takes the subkeys, the block buffers and the AES
  temporaries with it (about 40 us at 64 MHz; a no-op off the chip). Not covered: the `Key` values `f5` returns (`MacKey`/LTK are `Copy`
  and live on until the pairing code stores them), and moved-from copies below.
- Residual: `DHKey` is moved by value (into `LescPhaseData`, then through the `Step` enum on each
  transition), and a Rust move leaves the old stack slot unwiped. The final location is wiped on
  drop, and the C scalar-mult temporaries are wiped by the stack wipe (p256-cortex-m4 patch), but
  the moved-from slots are only overwritten when the stack is reused. Fixing that needs a
  state-machine rewrite (boxed or in-place phase data); not done.
- The LESC private key is generated once per boot (`set_random_generator_seed`, `security_manager/
  mod.rs`) and kept in the security manager for the life of the boot, so every pairing in a boot
  uses the same keypair. Wipe-on-drop (p256-cortex-m4 patch) therefore only covers the clones
  the pairing state machines make (`ops.secret_key().clone()`), not the manager's own copy.
  Regenerating the keypair after each completed pairing was considered and not done: the central
  and peripheral machines take the key and public key from the manager at different steps, and
  changing them between pairings needs a hook at a point the state machine does not expose.
- The private key is `p256_cortex_m4::SecretKey`, which is `ZeroizeOnDrop` through the
  p256-cortex-m4 patch, so `trouble_host`'s `SecretKey` wrapper wipes it on drop.
- `SecretKey::dh_key` maps `agree`'s new `Err` to `None`.
- CVE-2020-26558 (peer-visible): `dh_key` refused the peer only when its whole public key equalled
  the local one. It now refuses when the peer's X equals the local X (Core spec errata), which also
  rejects the negated local key (same X, y -> p - y), a key an attacker can use to force a
  predictable DHKey. The RustCrypto (default) path is unchanged.

## 2. `Cargo.toml`

- `zeroize` 1.5 with `zeroize_derive` (no default features) as an optional dependency, enabled by
  `security-p256-cortex-m4`, which also enables `aes/zeroize` and `cmac/zeroize`.
- New feature `selftest` (implies `security-p256-cortex-m4`).

## 3. `selftest` feature: `trouble_host::selftest` (`src/lib.rs`, `crypto.rs`)

Dev-only entry points used by fw-nrf's `p256_selftest` image (never enabled in shipped images):
`dh` runs the real `SecretKey::dh_key` (debug-key and local-key refusal, `from_untagged_bytes`
validation, `agree`) for a given secret and peer point; `sec1_dh` runs the generic SEC1 decode;
`public_key`; `keygen_dh` (two key generations from a seeded ChaCha12, both DH directions); `lesc_kat`
(Core spec Vol 3 Part H Appendix D f4/f5/f6/g2 known answers on the cortex build, the little-endian
`PublicKey::from_bytes` decode, and the `agree` `Err` -> `None` mapping).

## 4. RustCrypto `p256` is opt-in (RUSTSEC-2026-0387)

RustCrypto `p256` 0.13 pulls `crypto-bigint` 0.5.5 (RUSTSEC-2026-0387, timing). Upstream's `security`
feature enables `dep:p256`; here `security` only enables the backend-independent parts (aes, cmac,
rand). `p256` is enabled by the new `security-rustcrypto` feature (implies `security`); the default
RustCrypto code path is unchanged. `security-p256-cortex-m4` does not enable it, so fw-nrf's lockfile
has neither `p256` nor `crypto-bigint`. `security` alone, with no backend, is a `compile_error!`
(`src/lib.rs`). The embermesh workspace does not use this vendored copy (crates.io trouble-host, RustCrypto);
host/test lockfiles that still contain `p256` ignore the advisory in `.cargo/audit.toml`.

## 5. `aes` 0.9 and `cmac` 0.8 (D155)

`Cargo.toml` asks for `aes` 0.9.4 and `cmac` 0.8.0 (upstream: 0.8.2 and 0.7.2), so that the
firmware has one RustCrypto generation (cipher 0.5, digest 0.11, hybrid-array) shared with
`meshcore`, `sha2` and `hmac`, instead of two. `src/security_manager/crypto.rs` imports
`BlockCipherEncrypt` (renamed from `BlockEncrypt` in cipher 0.5). The compact software AES backend
is selected by `--cfg aes_backend_soft="compact"` (aes 0.9 reads that cfg; 0.8's `aes_compact` no
longer applies). Bytes are unchanged: the LESC functions (`f4`, `f5`, `f6`, `g2`, `ah`, `c1`, `s1`)
and the GAP database hash keep their vectors (`cargo test` in this crate and the on-target
`--p256-selftest`).

## 6. `selftest::keygen`

One `SecretKey::new` plus `public_key` and nothing else, so the on-target stack measurement can
tell the keygen from the DH.

## 7. Packet pool flag inverted (`src/packet_pool.rs`, P7b item 1)

`PacketBuf::free: bool` (default `true`) is now `used: bool` (default `false`), with `alloc`,
`free` and `available` adjusted. The pool is then all zero, so `DEFAULT_POOL` (4 KB) lives in
`.bss` instead of the flash initialiser image. Behaviour is the same.

## 8. LESC central pairing only with the `central` feature (P7b, D172)

The firmware links the peripheral-only SoftDevice Controller and builds trouble-host without
`central`, but the pairing code chose its role at run time, so the central state machine
(`security_manager::pairing::central`, about 9 KB with its inlined arms) was linked anyway. It is now
`#[cfg(feature = "central")]` (`pairing/mod.rs`, `security_manager/mod.rs`): `mod central`,
`State::Central`, `State::LegacyCentral` and `legacy_central` (also `legacy-pairing`) with every match arm,
`Pairing::{new_central, initiate_central, switch_to_legacy_central, is_lesc_central}`, and both
`handle_central` functions. Without `central` the two role dispatches (`Inner::initiate`,
`SecurityManager::handle_l2cap_command`) return `Error::InvalidState` for a non-peripheral
connection, and `is_waiting_bonded_encryption` is `false`. A central-role connection cannot exist
in that build. The peripheral path is untouched. With `central` the code is as before.
The unit tests that drive a central against the peripheral (`pairing`, `peripheral`, `legacy_peripheral`
test modules) are `#[cfg(test)]` and `central` together, so `cargo test --no-default-features` compiles.

