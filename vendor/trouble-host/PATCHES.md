# Local patches to trouble-host 0.8.0

crates.io `trouble-host` 0.8.0 (SHA-256 `19a566cc...cbe9`), copied unchanged except for the
changes below. fw-nrf uses it through `[patch.crates-io]` with the `security-p256-cortex-m4`
feature (LESC P-256 on the P256-Cortex-M4 assembly instead of RustCrypto `p256`); fw-esp uses it
with `security-rustcrypto` and `host-rng-seed`; the embermesh workspace (host builds and tests)
uses it with `security-rustcrypto`, from em-app's dev-dependencies. Sections 1 to 3 and 6 are under the cortex-m4
feature (or `selftest`); sections 4, 9, 10 and 12 change the RustCrypto path; section 13 (the GAP
builder's Zephyr layout, the CCCD read permission and `indicate_raw_unencrypted`) applies to all
backends.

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
  rejects the negated local key (same X, y -> p - y). CVE-2020-26558 is an authentication bypass
  in Passkey Entry: a man in the middle reflects our own PKx back to us, and because the `f4`
  commitments then have the same inputs on both sides, it can learn the passkey bit by bit from
  our own confirm values and complete the pairing. Refusing a peer PKx equal to ours closes it.
  Section 9 does the same on the RustCrypto path.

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

## 4. RustCrypto `p256` is opt-in, and on 0.14 (RUSTSEC-2026-0387)

Upstream's `security` feature enables `dep:p256`; here `security` only enables the
backend-independent parts (aes, cmac, rand). `p256` is enabled by the new `security-rustcrypto`
feature (implies `security`); `security-p256-cortex-m4` does not enable it, so fw-nrf's lockfile
has neither `p256` nor `crypto-bigint`. `security` alone, with no backend, is a `compile_error!`
(`src/lib.rs`).

`Cargo.toml` asks for `p256` 0.14.0 (upstream: 0.13.2). 0.13 pulls `crypto-bigint` 0.5.5
(RUSTSEC-2026-0387, timing); 0.14 uses `crypto-bigint` 0.7 and `primefield`, which the advisory
does not cover. The API moves in `src/security_manager/crypto.rs`, all on the RustCrypto path:

- `SecretKey::new` draws the scalar with `NonZeroScalar::generate_from_rng` (the `Generate`
  trait; 0.14's rejection sampling, as 0.13's `random`). `p256` 0.14 takes a `rand_core` 0.10
  generator while the security manager's is `rand_core` 0.6 (`ChaCha12Rng`), so a private adapter
  `Rng06` forwards `next_u32`/`next_u64`/`fill_bytes` to the wrapped generator unchanged (no
  buffering). `rand_core` 0.10 comes through `p256::elliptic_curve::rand_core`; no new direct
  dependency.
- `public_key` uses `ToSec1Point::to_sec1_point` and `dh_key` uses `Sec1Point` and
  `FromSec1Point::from_sec1_point` (the 0.14 names of `to_encoded_point`, `EncodedPoint`,
  `from_encoded_point`). The point is still checked to be on the curve and not the identity.
- The unit tests take `OsRng` from the `rand_core` 0.6 dev-dependency (0.14's `rand_core` has none).

The embermesh workspace uses this copy too (with `security-rustcrypto`), so its lockfile has
`p256` 0.14 and no `crypto-bigint` 0.5.5 either. fw-esp uses this copy with `security-rustcrypto`.

## 5. `aes` 0.9 and `cmac` 0.8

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

## 7. Packet pool flag inverted (`src/packet_pool.rs`)

`PacketBuf::free: bool` (default `true`) is now `used: bool` (default `false`), with `alloc`,
`free` and `available` adjusted. The pool is then all zero, so `DEFAULT_POOL` (4 KB) lives in
`.bss` instead of the flash initialiser image. Behaviour is the same.

## 8. LESC central pairing only with the `central` feature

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

## 9. Refusing the peer's key on the RustCrypto path (CVE-2020-26558)

`SecretKey::dh_key` (RustCrypto path) refused the peer only when its whole public key equalled
the local one. It now refuses when the peer's X equals the local X (Core spec errata, Vol 3 Part H
2.3.5.6.1), as the cortex-m4 path does (section 1), so the reflected key is refused whatever its Y
(the Passkey Entry authentication bypass described there). The local key is no longer decoded for
the comparison. Tests: `dh_key_refuses_reflected_negated_and_invalid`, and
`p256_vectors_through_dh_key`, which runs every case of fw-nrf's P-256 self-test table
(`fw-nrf/src/bin/p256_selftest/vectors.rs`, generated by `fw-nrf/tools/p256-vectors`: Wycheproof
plus the hand-made range, negated and invalid points) through this `dh_key`, including the
`ValidButBleRejects` cases. The table is read from the embermesh tree (`#[path]` to
`../../../../fw-nrf/...` from `src/security_manager/`), so the test needs that checkout layout.

## 10. `host-rng-seed`: an application seed for the pairing CSPRNG (`src/lib.rs`, `host.rs`, `security_manager/mod.rs`)

The host runner seeds the security manager's `ChaCha12Rng` (the LESC key pair, the pairing nonces
and random passkeys) from 32 bytes of HCI `LE_Rand` when it starts (`host.rs`,
`ControlRunner::run`). On a controller whose output the firmware cannot test (the ESP32-S3
controller blob), nothing checks that seed. New feature `host-rng-seed` (implies `security`,
enables `zeroize`) adds `StackBuilder::set_random_generator_seed(&[u8; 32])`; the security manager
copies it into `Inner::host_seed`. When the runner seeds, `set_random_generator_seed(&mut seed)`
XORs `host_seed` into the `LE_Rand` seed in place, wipes `host_seed` (the runner seeds once per
run; a second run would get `LE_Rand` alone), seeds the CSPRNG and wipes the `LE_Rand` seed.

The two seeds are not independent sources: on the ESP32-S3 the controller's `LE_Rand` most likely
reads the same hardware RNG register as the application. The XOR therefore does not protect
against that generator failing (the application's continuous test is what watches it); it guards
against a controller bug that returns weak or fixed `LE_Rand` output, and makes the pairing seed
at least as good as the application's tested draw. An unset seed (all zero) leaves the `LE_Rand`
seed unchanged. Without the feature the code is as before (fw-nrf does not enable it).
Test: `host_seed_is_mixed_into_controller_seed`.

## 11. `Cargo.lock`

The registry copy's `Cargo.lock` (used only to run this crate's own tests) is re-resolved for the
dependencies above (`aes` 0.9, `cmac` 0.8, `p256` 0.14). Run the unit tests from a copy that keeps
the layout `<dir>/vendor/trouble-host` with `<dir>/fw-nrf` present (a symlink to the embermesh
`fw-nrf` will do; section 9's test reads its table), and with an empty `[workspace]` table
appended to the copy's `Cargo.toml` (this directory sits inside the embermesh workspace):
`cargo test --lib --features security-rustcrypto,legacy-pairing`, and again with
`host-rng-seed`. The integration tests in `tests/` need two HCI controllers on serial ports and do
not run offline.

## 12. Secrets wiped on the RustCrypto path

`security-rustcrypto` now enables `zeroize`, `aes/zeroize` and `cmac/zeroize` (as the cortex-m4
feature does), so the AES key schedules and the CMAC core are wiped on drop.

- `SecretKey` (a `p256::NonZeroScalar`) implements `Drop` with `NonZeroScalar::zeroize` (volatile
  writes; it leaves 1 to keep the non-zero invariant) and is `ZeroizeOnDrop`. This covers the
  manager's key and the clones the pairing state machines make.
- `DHKey` is `ecdh::SharedSecret`, which is `ZeroizeOnDrop` in `elliptic-curve`. `f5` now MACs it
  where it lives (`raw_secret_bytes()`), instead of a by-value `[u8; 32]` copy, and wipes the
  intermediate key T (`Key::wipe`, now on both backends).
- The `host-rng-seed` seeds are wiped as described in section 10.

Remaining gaps on the RustCrypto path (not fixed):
- No stack wipe. The cortex-m4 path calls `p256_cortex_m4::wipe_stack_below()` after `f4`, `f5`,
  `f6` and `g2`, which takes the CMAC subkeys K1/K2 (stack locals of `cmac` 0.8, never zeroized),
  block buffers and AES temporaries with it; RustCrypto has no equivalent here, so those stay on
  the stack until it is reused. The same holds for the scalar-multiplication temporaries of
  `p256` (`PublicKey::from_secret_scalar`, `diffie_hellman`) and the scalar candidates in
  `generate_from_rng`.
- By-value moves: `SecretKey` and `DHKey` are moved by value (into `LescPhaseData`, through the
  `Step` enum), and `DHKey::clone` builds the copy through a temporary `FieldBytes`; moved-from
  and temporary slots are not wiped (as on the cortex path, section 1).
- `MacKey` and the LTK are `Copy` and live on until the pairing code stores them.
- The ChaCha12 state (equivalent to the seed) lives for the whole run, as does the per-boot key
  pair; `ChaCha12Rng::from_seed` takes the seed by value (one unwiped temporary).
- In `host.rs`, the 8-byte `LE_Rand` chunks are copied through a local before they reach `seed`.

## 13. GAP builder: Zephyr's GATT and GAP services (`src/gap.rs`, `src/attribute.rs`)

So that EmberMesh's attribute table can match ZephCore's handle for handle, `PeripheralConfig`
has three new fields (all off reproduces upstream's table):

- `service_changed: bool`: the GATT service gets the Service Changed characteristic (indicate
  only, value permissions none, 4-byte value) with a CCCD open to any link, and comes first, as
  Zephyr's `_1_gatt_svc`: handles 1 (service), 2 (declaration), 3 (value), 4 (CCCD), then GAP.
  Upstream puts GAP first and an empty GATT service after it.
- `device_name_write: Option<PermissionLevel>`: the Device Name gets the read and write
  properties and that write permission (Zephyr `CONFIG_BT_DEVICE_NAME_GATT_WRITABLE`). The value
  stays a read-only reference, so the application must answer the write event itself
  (`accept_unprocessed` or `reject`); a plain `accept` answers "write not permitted". This needs
  `ServiceBuilder::add_characteristic_ro_props` (`pub(crate)`, `attribute.rs`): an
  `add_characteristic_ro` with the properties given.
- `preferred_connection_parameters: Option<PreferredConnectionParameters>`: the Peripheral
  Preferred Connection Parameters characteristic (0x2A04, read only, 8 bytes) after Appearance
  (and after Central Address Resolution when that exists). `PreferredConnectionParameters` is new
  (`min_interval`, `max_interval`, `latency`, `timeout` in the characteristic's units).

`GAP_SERVICE_ATTRIBUTE_COUNT` (which the `gatt_server` macro uses to size the table) is now the
most these services can add: 11, or 13 with `security` and `central` (upstream 6 and 8).

The Device Name limit is 248 bytes (the Core spec maximum), not 22: upstream's limit is what
fits an advertising packet, but the GATT value is not advertised, and a 23-byte or longer name
made `new_with_config` fail (an EmberMesh name is up to 28 bytes). Error messages say 248.

`CharacteristicBuilder::cccd_permission` (what the macro's `permissions(...)` calls for a
characteristic with a CCCD) now sets the CCCD's read permission as well as its write
permission, as Zephyr's `BT_GATT_CCC(..., BT_GATT_PERM_READ_AUTHEN | BT_GATT_PERM_WRITE_AUTHEN)`.

`Characteristic::indicate_raw_unencrypted` is `indicate_raw` (with `store` false) without the
attempt to start encryption when the link does not meet the CCCD's write permission (it returns
the permission error instead); the shared tail is the private `send_indication`. The Service
Changed CCCD is open to any link, so it never needs that attempt, and leaving
`Connection::try_enable_encryption` out saves about 2 KB of flash in the firmware.

Not changed, noted for its users: the connection's `Encrypted` event is queued with `try_send`
(`security_manager`); if the event queue is full it is dropped, and EmberMesh then sends no
Service Changed on that link (the next reconnect does).

Tests: `gap::tests::zephyr_layout` (every handle, declaration, permission and the PPCP bytes)
and `gap::tests::default_layout_is_unchanged`, with and without `central`.

## 14. Pairing uses the over-the-air peer address, not the bond's identity (`src/connection_manager.rs`, `src/security_manager/mod.rs`, `src/host.rs`)

Bug: a node that still holds a bond for a phone, and resolves that phone's RPA with the stored
IRK, replaced `ConnectionStorage::peer_identity` with the bond's identity address in
`connect_with_rpas`. When the phone had removed its bond and paired again, and the controller gave
no resolvable peer address, `connection_peer_address` fell back to that identity address, so f5
and f6 (`handle_dhkey_ea`) ran over the wrong address `A`/`B`. The DHKey check failed (Pairing
Failed 0x0B) after all passkey rounds. Core spec Vol 3 Part H 2.2.8 says A and B are the
connection's addresses; Zephyr (`smp.c`) takes them from the connection event, never from a bond.

- `ConnectionStorage::peer_air_addr` (new): the peer RPA from `resolvable_addrs.peer` (random) if
  there is one, else the reported `peer_addr` with its type reduced to the low bit (a controller
  may report 0x02/0x03; only 0/1 enters f5/f6). Set in `connect_with_rpas` before `peer_identity`
  is replaced, and never changed afterwards (the `BondAdded` handler still updates `peer_identity`).
- One pairing key: `Inner::connection_peer_address` returns `peer_air_addr`, and every pairing-state
  lookup uses it (`pairing_sm_for`, `is_pairing_in_progress`, `wait_finished`,
  `SecurityManager::disconnect`, `try_enable_encryption`). The pairing-timeout lookup in
  `handle_security_event` matches `peer_air_addr` first, then the identity as before.
- Identity Address Information no longer overwrites `PairingData::peer_address` (peripheral,
  central and both legacy machines). The distributed identity goes only into the bond. Before, the
  machine's key stopped equalling `peer_air_addr` once the identity arrived, so `disconnect` left a
  finished machine (with a copy of the LTK) behind, and a later connection whose air address was
  that identity matched the stale machine (`InvalidState`, a spurious Pairing Failed).
- Bond replacement (`add_bond`): an existing bond is replaced only by the same identity address or
  the same IRK, no longer by "the old IRK resolves the new address" (`Identity::match_identity`),
  which let a spoofed RPA that resolves with a victim's IRK select the victim's slot.
- A bond that a pairing has produced (`add_bond_from_pairing`, used by `try_update_bond_information`)
  never replaces a bond of the same peer with a lower security level or, with `legacy-pairing`, a
  smaller key size (Zephyr `update_keys_check`). The refusal is `Error::Security(
  AuthenticationRequirements)`; the peripheral machines (`peripheral`, `legacy_peripheral`) then send
  `PairingFailed` instead of `PairingComplete` (`OutOfMemory` still completes, as before). Policy for
  everything else stays in the application.
- `Stack::set_require_mitm(bool)` (new, default off) and `PairingOps::require_mitm` (default
  `false`): a peripheral pairing that would use Just Works fails at the Pairing Request with
  Pairing Failed 0x03 (Authentication Requirements), before the Pairing Response or any key exists.
  EmberMesh turns it on (`em-app` `ble_run`); `on_pairing_complete` still rejects a level below
  `EncryptedAuthenticated`, and on rejection restores the stack's table from the flash store
  (`reload_table`) instead of trusting what the stack holds.
- `sync_resolving_list` put the update back into the signal when an advertise, connect or scan
  command is active, instead of dropping the update it had already taken (two pending updates
  coalesce into a full sync). `poll_cancelled` only hands an update out while all three are idle,
  so this cannot spin.

Policy is not changed otherwise: the new bond replaces the old by identity in
`add_bond`/`commit_pairing`, and an authenticated re-pair over a bond is allowed.

Tests (`security_manager`): `pairing_address_is_the_air_address_not_the_bond_identity`,
`pairing_state_is_keyed_by_the_air_address_when_a_bond_replaces_the_identity`,
`disconnect_clears_a_finished_pairing_keyed_by_the_air_address`,
`peer_air_address_kind_is_normalised_to_the_low_bit`,
`a_weaker_pairing_never_displaces_an_authenticated_bond`,
`add_bond_replaces_only_an_equal_address_or_irk`; (`pairing`)
`dhkey_check_needs_the_over_the_air_rpa_as_a` (a peripheral with the RPA as A passes, with the
identity fails with DHKeyCheckFailed), `require_mitm_refuses_just_works_at_the_pairing_request`,
`refused_bond_update_is_a_pairing_failure_not_a_completion`; the peripheral IAI test asserts the
pairing address is unchanged. `crypto` already checks f5/f6 against the Core spec Vol 3 Part H
Appendix D vectors.

## 15. A disconnect is never lost to a full event queue (`src/connection_manager.rs`)

Bug: `ConnectionManager::disconnected` put the `Disconnected` event into the connection's event queue
with `try_send` and ignored the error. The queue holds two events (`connection-event-queue-size`). When
two others (connection parameters, PHY, data length, encryption) were still unread, the disconnect was
dropped. `Connection::next` then waited forever, the application kept the dead connection, and it never
advertised again until a reboot. An authenticated link in EmberMesh has no other way out.

- `ConnectionStorage::unqueued_disconnect` (new) keeps the reason when `try_send` fails.
- `ConnectionManager::next` returns `Disconnected` with that reason once the queue is empty, so the order
  of the events stays, and returns it once.
- `connect_with_rpas` clears it together with the queue, so a new link in the slot does not inherit it.

A task that already waits in `next` needs no extra wake: it registers its waker only when the queue is
empty, and the first of the events that filled the queue has woken it. The other events are still dropped
when the queue is full, as upstream (see the note in section 13).

Tests (`connection_manager`):
`a_disconnect_that_finds_the_event_queue_full_is_reported_after_the_queued_events`,
`a_task_waiting_in_next_is_woken_and_sees_a_disconnect_that_was_not_queued`,
`a_new_link_does_not_inherit_an_unread_disconnect`.
