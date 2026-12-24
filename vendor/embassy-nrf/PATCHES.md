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
GRTC CC[0]. This is checked in the nRF54 chip layer, not by this patch.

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
added. No API is removed. The driver only builds for a chip, but `fw-nrf/host-tests` runs a copy of
its receive path against a model of the UARTE (`src/buffered_uarte_rx.rs`), with a full ring, the
discard area and its count of dropped bytes. The overrun error is covered by the UART tests on
hardware only.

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

## 4. `buffered_uarte/v2.rs` (nRF54L): the last byte after a full DMA transfer could stay undelivered

**Bug.** The driver starts the next RX transfer by software after `DMA.RX.END`. When the last
transfer ended by MAXCNT (no STOP) and a byte is being received at that START, the byte may not
start the frame timeout counter. If it is the last byte of a burst, there is no timeout, no STOP and
no END, and the byte waits for the next one. With the 1024-byte ring, a line whose last byte is the
first after the ring's end hangs. Zephyr describes the same fault and works around it with a timer
(`RX_FRAMETIMEOUT_WORKAROUND` in `drivers/serial/uart_nrfx_uarte.c`). That this is the cause here is
inferred from Zephyr's description and the pattern of the hangs, not measured in the registers.

**Fix.** The interrupt handler clears RXDRDY when it sees END, counts the transfers, and marks one
that follows an end by MAXCNT, in the ring or in the discard area of patch 2. When the ring is empty
and the running transfer is marked, `fill_buf` (and so `read`) also waits on a timer, for at most two
windows of 32 bit times (279 us each at 115200 baud, from the BAUDRATE register; the frame timeout
plus the longest frame is 28). No byte in the first window, or a new one in the second, and the mark is
dropped: a byte that starts after START starts the counter. A byte in the first and none in the second:
the driver triggers `DMA.RX.STOP`, as the frame timeout does. It decides and stops in one critical
section, only if END is not pending, so it cannot stop another transfer, and never an empty one
(RX.AMOUNT may then be stale). The progress is kept in `BufferedUarteRx`, so a dropped `fill_buf`
future loses nothing. `fill_buf` also registers its waker before it looks at the ring, not after: an
interrupt in between woke nobody.

**Limits.** The timer needs the feature `time` (fw-nrf turns it on for the nRF54L15); without it
the driver builds, but the byte can still hang. `read_ready` does not run the watch.

A last byte that completes after END but before the interrupt handler clears RXDRDY (a handler more
than one byte late) leaves no evidence: its RXDRDY looks like one of the ended transfer, so the watch is
dropped. Zephyr's workaround covers this case. It does not clear RXDRDY at the restart, so its first
window always passes and it may stop an empty transfer. This driver does not, because RX.AMOUNT may be
stale after an empty stop (Zephyr documents that for FLUSHRX with an empty FIFO), and a stale count
would push old bytes from the ring. A transfer that follows a STOP is not watched at all, so a last byte
that completes in the few microseconds between that STOP and START is in the same position, as it was
before this patch. In both cases the byte is still delivered if a frame timeout already counting goes
on across START, which is not known.

**Scope.** `State` gains `rx_transfer`, `BufferedUarteRx` a private field; the decision is in the new
`buffered_uarte/rx_watch.rs`, which has no hardware access. No API, ring size or timeout changes; the
nRF52 driver (v1) is not touched. `fw-nrf/host-tests` runs `rx_watch.rs` against a model of the UARTE
(`src/buffered_uarte_rx.rs`); its copy of the interrupt handler must follow the driver. The chip's
behaviour needs a test on hardware.

## Upstream report

Texts for <https://github.com/embassy-rs/embassy/issues>, one issue each, in `upstream-report.txt` in
this directory: the GRTC channel (patch 1), the late waker registration and the missed frame timeout
(both patch 4). None has been sent. Patches 2 and 3 have no text yet.
