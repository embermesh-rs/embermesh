# Reading the log over RTT (nRF54L15 `-dev` images)

The nRF54L15 `-dev` images carry the `rtt` feature. It mirrors every log line, and the cause of a
panic or fault, to a SEGGER RTT up channel named `Terminal`, so you can read the log through the
debug probe with no UART wired. Release images do not have it.

The lines are the ones the USB and UART links read from the log ring: `[sss.mmm] LEVEL target: msg`.
Reading RTT does not take lines from the UART. The companion `-dev` image is built with
`verbose-logs` (all records, DEBUG level, as with `VERBOSE=1`), not `quiet-logs` as the release
companion is; the repeater, room server, sensor and KISS `-dev` images show INFO.

The channel never blocks. When no probe is reading, a line that does not fit the 2 KiB buffer is
skipped whole, so a node on its own is not slowed. The first lines after boot are kept until the
probe attaches.

## Read it

Build and flash the `-dev` image (see [`flashing.md`](flashing.md)), then attach. `probe-rs attach`
does not reset or reflash; it needs the ELF from the build to find the RTT control block:

```sh
cargo xtask build xiao54 companion --dev
probe-rs attach --chip nRF54L15 --probe "$NRF54_PROBE" --no-catch-reset \
  fw-nrf/out/xiao_nrf54l15_companion-dev.elf
```

`--no-catch-reset` is needed after a reset: without it probe-rs halts at the reset vector and
stops with "Firmware exited unexpectedly: Exception".

`NRF54_PROBE` is your probe, as in `flashing.md`. To also see the lines from the boot, reset the
board from the attach session (probe-rs `reset`) or use `probe-rs run`, which flashes and resets
first. Do not run it while `cargo xtask backup`, `restore` or `recover` (or `nrf54-flash.sh` or `nrf54-backup.sh`) is using the probe: one tool at
a time.

If probe-rs says it cannot find the control block, the ELF does not match the image on the board.
If the board is in System OFF (a `-dev` image stays awake after a power-off, but stock firmware
does not), press its button first.

## Panics and faults

The image is built with immediate abort, so a panic has no message. The `-dev` images have the
`hang-test` feature: send `panic` on the console (the UART, or USB) to trigger one. What RTT shows
instead:

- `*** <source> ***` at the moment of the panic or fault, with the source the next boot reports
  (`fault`, `mpsl assert`, `sdc fault`, `rng fault`, `bond erase`, `panic`);
- for a HardFault, `fault: pc=0x... lr=0x...`: look the addresses up with
  `arm-none-eabi-addr2line -e <elf> <pc>` or `cargo objdump`;
- after the reset, the boot line `previous run ended in a panic: ...`.

Lines written just before a fault are in the buffer only if the probe read them first. Keep the
probe attached while you reproduce.

## Not for release

`rtt` is on only in the `-dev` images, with `uart-companion`, `debug-awake` and `hang-test`. The RTT control
block sits in RAM and costs a few KiB of flash; a shipped image has neither.
