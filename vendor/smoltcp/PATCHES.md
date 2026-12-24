# Local patches to smoltcp 0.13.1

crates.io `smoltcp` 0.13.1 (SHA-256 `5f73d404...535e`), copied unchanged except for the changes
below (the `.cargo-ok` and `.cargo_vcs_info.json` registry markers and `.github/` were dropped).
fw-esp uses it through `[patch.crates-io]`, for every image with WiFi. The changes are in
`src/socket/tcp.rs` and `src/iface/interface/`; each is marked `EmberMesh patch`.

**Why (1 and 2).** On a weak WiFi link a companion went quiet for seconds after a lost packet, and an app that
waits 10 seconds for the contact list gave up. The receiver reports a lost segment with duplicate
ACKs, and the third should make the sender send again at once. smoltcp counted a duplicate only if
the window was the same as before. Linux grows its window while segments arrive behind a hole, so
smoltcp kept starting its count again and waited for the retransmission timer: at least a second,
doubled each time.

## 1. A duplicate ACK with SACK blocks counts whatever its window

An ACK that carries SACK blocks reports data behind a hole, so it is a duplicate even when it
changes the window (RFC 6675, section 2). The first block must start above the ACK number: one below
it only reports a segment that arrived twice (RFC 2883). An ACK without them counts as before, only with an
unchanged window (RFC 5681), so a plain window update is still not a duplicate.

## 2. A fast retransmit does not back off the timer

`RttEstimator::on_retransmit` doubled the timeout for a fast retransmit too. RFC 6298 (section 5.5)
doubles it only when the timer expires. Duplicate ACKs show that segments still arrive.

## 3. A TCP reset is not lost when the neighbor is unknown

smoltcp sends a TCP reset once, while it handles the segment that asked for it. If the next hop was
not in the neighbor cache (entries last 60 seconds), it sent only an ARP request and dropped the
reset. An app behind a router that kept its connection through a restart of the node tried again
about every 2 minutes, so it met an expired entry each time and noticed the closed connection only
after 14 minutes. `lookup_hardware_addr` (`src/iface/interface/mod.rs`) now sends the reset back to
the hardware address that the segment came from. A valid cache entry still wins, and the cache does
not change. Other replies still wait for ARP: an ACK for a live connection must not go to a sender
that only claims its address.

## Tests

In `src/iface/interface/tests/ipv4.rs`: `test_reset_is_sent_without_a_neighbor_entry`,
`test_reset_does_not_replace_a_known_neighbor` and `test_ping_reply_waits_for_a_neighbor_entry`. In `src/socket/tcp.rs`:
`test_fast_retransmit_when_sacks_grow_the_window`,
`test_window_updates_without_a_hole_are_not_duplicates` and `test_retransmit_timer_still_backs_off`.
The crate is not a workspace member, so copy it out of the repository to run its tests:

```sh
cp -r vendor/smoltcp /tmp/smoltcp && cargo test --manifest-path /tmp/smoltcp/Cargo.toml --lib
```
