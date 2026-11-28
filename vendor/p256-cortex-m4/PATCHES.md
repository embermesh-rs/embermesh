# Local patches to p256-cortex-m4 0.1.0-alpha.6

crates.io `p256-cortex-m4` 0.1.0-alpha.6 (SHA-256 `647353e4...af38a`), used by `trouble-host`'s
`security-p256-cortex-m4` feature for LESC P-256. Changes, all in the Cortex-M4 path
(`src/cortex_m4.rs`) except the last:

## 1. `agree` checks the C result (`src/cortex_m4.rs`, was line 197)

`p256_ecdh_calc_shared_secret` returns `bool` (false when the scalar multiplication fails) and is
`warn_unused_result` in C. The upstream wrapper ignored it on the assumption that `other` is
already a valid public key. `SecretKey::agree` now returns `Result<SharedSecret>`: `Err(Error)`
when the C function returns false, and the buffer is then wiped on drop. (The fallback
implementation, not built on thumbv7em, gets the same signature and always returns `Ok`.)
`trouble-host` maps the error to "pairing key rejected" (`dh_key` returns `None`).

## 2. Secrets are wiped on drop (`src/cortex_m4.rs`)

`SecretKey` and `SharedSecret` derived `Zeroize` but not `ZeroizeOnDrop`, so a dropped LESC
private key or shared secret stayed in RAM. Both now derive `ZeroizeOnDrop`. (`Clone` copies are
wiped too; `SecretKey::to_bytes` stays `unsafe` and its caller owns the returned bytes.)

## 3. `PublicKey::from_sec1_bytes` rejects an empty slice (`src/cortex_m4.rs`)

The wrapper took `&bytes[0]` before the C decoder could check the length, which panics on an
empty slice. It now returns `Err(Error)`. `trouble-host` always passes 64 bytes, so this was not
reachable from BLE; it is checked by the `p256_selftest` image.

## 4. `build.rs`: `cargo:rustc-check-cfg=cfg(cortex_m4)`

Silences the `unexpected_cfgs` warning for the `cortex_m4` cfg the build script sets.

## 5. Stack wipe after secret-dependent C calls (`src/cortex_m4.rs`)

`Keypair::random`, `SecretKey::public_key` and `SecretKey::agree` call the C scalar
multiplication, which leaves the scalar, Jacobian temporaries and the result x/y in dead stack
below the caller. After the call they run `wipe_stack_below()`: an inline `asm!` loop (only on
`target_arch = "arm"`; a no-op on the host) that zeroes `[sp - 2048, sp)`. Everything below SP is
dead on ARM, so no margin is needed (reading SP inside an inlined asm block means no wiper frame
sits in the range). The bound, `WIPE_STACK_BYTES` = 2048, comes from the `p256_selftest` image,
which measures the whole LESC DH stack (callers included) at about 2.1 KiB; the C code is a part
of that, and the range was already touched by the C call, so it stays within the stack and its
MPU guard. Re-measure if the C code changes.

Re-measured with the wipe disabled (D157, after keygen moved to the generic base-point
multiplication, `use_fast_p256_basemult=0`): below `run()` of the `p256_selftest` image, one
keygen (`SecretKey::new` + `public_key`) reaches 1584 bytes, one DH 2048 bytes, the keygen x2 +
DH x2 sequence 1784 bytes (each includes the frames of the callers above the wipe site, so
it overstates what the wipe must cover). 2048 holds for both; the bound is unchanged.
`wipe_stack_below` is `pub` so `trouble-host` can wipe after the CMAC functions. Reads SP with `mov` instead of
`cortex_m::register::msp::read()`: no new dependency, and it is right if the stack is the PSP.

## 6. `zeroize` dependency

`version = "1.5"` with `features = ["zeroize_derive"]` (the derive macros are used for
`ZeroizeOnDrop`).

## `Signature::from_untagged_bytes` checks `s`

Upstream's range check for `s` passes `signature.r` (copy-paste), so an out-of-range `s` is accepted. Now `s` is checked. EmberMesh does not use ECDSA from this crate (BLE LESC uses only ECDH), so this has no effect on the firmware's behaviour. It is fixed so the vendored copy is not knowingly wrong.

