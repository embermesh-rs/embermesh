# Local patches to nrf-mpsl 0.4.0

This is crates.io `nrf-mpsl` 0.4.0, copied unchanged except for the four changes below.
The S1, S4 and S10 spikes and fw-nrf use it through `[patch.crates-io]`. Drop it once a fixed release is out.

## 1. `flash.rs`: `TimeslotRawMutex` masks all MPSL high-priority IRQs

**Bug.** `TimeslotRawMutex::lock` guards the `STATE` `RefCell`. It disabled only
`TIMESLOT_TIMER_INTERRUPT` (TIMER0 on nRF52, TIMER10 on nRF54L) while the closure ran.
MPSL also delivers `MPSL_TIMESLOT_SIGNAL_START` to `timeslot_session_callback` from the RTC0
handler: IPSR 27 (exception 27 = IRQ 11 = RTC0) was seen on an nRF52840. If that happens
while thread code is inside `STATE.with_inner` (in `do_op`'s `poll_fn`, for example), the
callback calls `borrow_mut` again and panics with `RefCell already borrowed` at
`flash.rs:467:35`. This was reproduced on hardware with an S140-layout nRF52840 doing littlefs
writes while BLE advertised.

**Fix.** `lock` now masks the same IRQ set as `RESERVED_IRQS` in `critical_section_impl.rs`:

| chip feature | IRQs masked |
| --- | --- |
| `nrf52` | `RADIO` (1), `RTC0` (11), `TIMER0` (8) |
| `nrf54l-s` | `RADIO_0` (138), `GRTC_3` (229), `TIMER10` (133) |

The mask is built at compile time and OR-ed per ISER/ICER word, because TIMER10 and RADIO_0
share word 4. Under PRIMASK, `lock` reads `ISER & mask`, then writes `ICER = mask`, then runs
DSB and ISB. After the closure it writes the saved bits back to `ISER`, so it re-enables only
the IRQs that were enabled on entry. That makes it safe to nest, to call from inside one of
the masked handlers, and to call while MPSL has one of them disabled itself. In 0.4.0 the lock
is never actually nested: no `with_inner` closure calls `with_inner`.

The hardware test (S4 write test: 4 erases, 136 writes, 0 failures, no panic) used an earlier
version of this change. It masked the same nRF52 set but unconditionally re-enabled all three
IRQs on unlock. The save/restore form here has been built but not yet run on hardware.

## 2. `critical_section_impl.rs`: nRF54L `RESERVED_IRQS` lost RADIO_0 (D38)

**Bug.** The nRF54L branch built `RESERVED_IRQS` with `irqs[w] = bit` per IRQ instead of `|=`.
TIMER10 (133) and RADIO_0 (138) both fall in NVIC word 4, so the TIMER10 store overwrote
RADIO_0 and `critical_section::acquire` disabled RADIO_0 for the length of every critical
section on nRF54L (the radio handler is meant to stay live). GRTC_3 (229, word 7) was unaffected.

**Fix.** The mask is now built by `irq_mask::irq_mask` (new file `src/irq_mask.rs`, a
dependency-free `const fn` that ORs each bit into its word). `critical_section_impl.rs` also
has a `const _` assertion that all three bits are present, so a regression fails the target build.

**Test.** `src/irq_mask.rs` has unit tests (shared word keeps both bits, other words, empty and
duplicate input, out-of-range panics). The crate itself cannot be built for the host, so run them
with `rustc --edition 2021 --test src/irq_mask.rs -o /tmp/irq_mask_test && /tmp/irq_mask_test`.

**Checked elsewhere.** No similar bug in `nrf-mpsl` or `nrf-sdc` 0.4: the other per-IRQ NVIC code
(`flash.rs` upstream: one IRQ per ISER/ICER write; our patch 1: OR-ed per word) is correct.
`flash.rs` still gates on `feature = "nrf54l-s"` only, so the `nrf54l-ns` features have no flash API.

## 3. `hfclk.rs`: a refused HFXO request left `ENABLED` set

**Bug.** `Hfclk::new` sets `ENABLED` first and returned the `mpsl_clock_hfclk_src_request` error
without clearing it, and no guard exists to clear it on drop. After one failed request every later
`request_hfclk` returned `EINVAL`, so a retry could never succeed.

**Fix.** The flag is cleared when the request fails. fw-nrf's `hfxo_task` retries after an error.

## 4. `fault-hook` feature: the assert handler records its cause (D154)

**Why.** fw-nrf builds release images with `-Cpanic=immediate-abort`, which removes the panic
message the old handler classified (`MultiprotocolServiceLayer: file:line`). With the new feature
`fault-hook`, `assert_handler` calls the application's `embermesh_fault_hook(0) -> !` (an
`extern "Rust"` symbol) instead of `panic!`, so the firmware writes the `mpsl assert` marker
itself and resets. Without the feature (the spikes) the handler is unchanged. Files: `Cargo.toml`
(feature), `src/mpsl.rs`.

## Upstream report (for <https://github.com/alexmoon/nrf-sdc/issues>)

> **nrf-mpsl 0.4.0: `flash::TimeslotRawMutex` only masks TIMER0, so RTC0-delivered timeslot
> signals panic with `RefCell already borrowed`**
>
> `TimeslotRawMutex::lock` (src/flash.rs) disables only `TIMESLOT_TIMER_INTERRUPT` while the
> `STATE` RefCell is borrowed. MPSL also calls the timeslot session callback with
> `MPSL_TIMESLOT_SIGNAL_START` from the RTC0 IRQ. We saw IPSR 27 on an nRF52840 running
> nrf-sdc with BLE advertising while doing `Flash::write`/`erase` in a loop. When this
> preempts thread code inside `STATE.with_inner`, the callback calls `borrow_mut()` again and
> panics at flash.rs:467:35 with `RefCell already borrowed`.
>
> Fix that we tested: mask the full MPSL high-priority set, the same as `RESERVED_IRQS` in
> critical_section_impl.rs (nRF52: RADIO, RTC0, TIMER0; nRF54L: RADIO_0, GRTC_3, TIMER10).
> Snapshot `ISER & mask` under PRIMASK before writing ICER, and on unlock write back only the
> snapshotted bits. With that change our write test (4 erases, 136 writes) passes with no
> panic. A patch is available.
>
> Related (fixed in our copy, patch 2): in critical_section_impl.rs, the nRF54L
> `RESERVED_IRQS` initialiser uses `=` rather than `|=`. TIMER10 and RADIO_0 share NVIC word 4,
> so RADIO_0 is lost from the reserved set. Report: upstream-reports/02-*.md.
