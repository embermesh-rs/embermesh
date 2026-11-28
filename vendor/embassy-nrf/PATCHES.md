# Local patches to embassy-nrf 0.11.0

This is crates.io `embassy-nrf` 0.11.0, copied unchanged except for the changes below.
fw-nrf uses it through `[patch.crates-io]` in `fw-nrf/Cargo.toml`. Drop it once a release
carries the fix (or a configurable GRTC compare channel). The copy has no `.cargo-ok` or
`.cargo_vcs_info.json` (registry markers, dropped as in the other vendored crates).

## 1. `time_driver.rs`: GRTC time driver uses CC[0], not CC[11]

**Bug.** On nRF54L (feature `_grtc`) the time driver arms its alarm on GRTC compare channel
`TIME_DRIVER_CC_N = 11`. The Nordic MPSL library owns GRTC_CH7..CH11 (`nrf_mpsl::Peripherals`
takes `grtc_ch7..ch11`), so the two share CC[11]. An alarm from one overwrites the other's
compare value.

**Fix.** `TIME_DRIVER_CC_N` is 0 for every chip, not 11 under `_grtc`. The nRF52 path (RTC1,
no `_grtc`) already used 0, so its code is unchanged. The time driver never arms the
periodic-interval mode of CC[0] (it always reprograms the compare value), so CC[0] is a
plain compare channel for it. The constant's comment says so.

**Cost.** CC[0] is no longer kept free for application PPI-driven periodic events (the
upstream reason for 11). fw-nrf's nRF54 chip layer must not route any PPI event through
GRTC CC[0]. This is checked in the P7 nRF54 work (U4), not by this patch.

**Scope.** Only the value of `TIME_DRIVER_CC_N` and its comment changed. Nothing else in
the file, and no other file.

## 2. `buffered_uarte/v2.rs` (nRF54L): a full RX ring or an overrun drops bytes, no panic

**Bug.** The nRF54L buffered UARTE panics in its interrupt handler when the RX ring is full
(`"BufferedUarte buffer overrun"`) and on a UARTE overrun error (`"BufferedUarte UART
overrun"`). A host that sends more than the ring holds while the application is not reading
resets the chip; on EmberMesh two such resets in a row open the fault console. A UART without
flow control must be able to lose bytes.

**Fix.** With the ring full, the next RX DMA transfer goes to a 64-byte discard area in the
driver state instead of the ring, and its byte count is added to `rx_dropped`; the frame
timeout ends each transfer, so reception returns to the ring at the next transfer once the
reader has made room. An overrun error adds one to `rx_overruns` and reception goes on.
`BufferedUarteRx::dropped_bytes()` and `overruns()` return the counts. The nRF52 driver (v1)
is not touched.

**Scope.** `State` gains four fields; the two `panic!` sites are replaced; two accessors are
added. No API is removed. Not host-testable (the driver only builds for a chip); covered by the
P7-H2 UART tests on hardware.

## 3. `cracen.rs`: bounded waits, error state, read-modify-write of `ENABLE`

**Bug.** `start_rng` spins until the RNG leaves `Startup` and accepts any other state,
including `Error` (a failed NIST start-up test) and `Reset`; the fill spins on
`FIFOLEVEL == 0` forever and never looks at the state; `stop_rng` spins until `Reset`. A broken
or failing TRNG hangs the caller (with interrupts possibly masked by the caller's lock) instead
of being reported. `start_rng`/`stop_rng` also overwrite the whole CRACEN `ENABLE` register,
clearing the CRYPTOMASTER and PKEIKG bits that other users may have set.

**Fix.** Every wait is bounded (`POLL_LIMIT` status polls, about 1 s worst case at 128 MHz).
`start_rng` succeeds only in `Idleron`, `Idleroff` or `Fillfifo`; `Error` (or any other state)
is `Error::HealthTest`. The fill checks for `Error` before each word. New
`try_blocking_fill_bytes() -> Result<(), Error>` (`Error::{Timeout, HealthTest}`);
`blocking_fill_bytes` calls it and panics on an error (it used to hang). `ENABLE` is changed by
read-modify-write, the RNG bit only, and only cleared again if this driver set it.
`RNGCONTROL.CONTROL` is still written whole, now with its reset values spelled out (ring
oscillators, `TESTEN` Normal, `CONDBYPASS` Normal, health tests not bypassed).

**Scope.** `Cracen` gains a private `enabled_rng` field; `Error` and `try_blocking_fill_bytes`
are new; the rand_core impls are unchanged (they go through `blocking_fill_bytes`).

## Upstream report

Text for <https://github.com/embassy-rs/embassy/issues>: `upstream-report.txt` in this
directory.
