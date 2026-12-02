//! How many broker slots the network side runs and how many sockets its stack needs.
//!
//! The slot cap follows the measured heap per TLS session (about 47 KiB steady and 55 KiB
//! during the handshake: MbedTLS's records and context plus the TCP buffers). With the PSRAM in
//! the heap every slot fits. Without it the internal heap holds two TLS sessions next to the
//! WiFi driver and the network thread's stack, and no more.

/// Broker slots with the PSRAM in the heap.
pub const SLOTS_WITH_PSRAM: usize = 6;
/// Broker slots without PSRAM (internal heap only). The uplink add-on's default cap
/// (`embermesh::uplink::addon::DEFAULT_BROKER_CAP`) is the same number; the firmware checks it
/// at compile time.
pub const SLOTS_INTERNAL: usize = 2;
/// TLS (or secure WebSocket) slots without PSRAM: as many as there are slots, so any slot may
/// use TLS. It is its own number because the measured limit is on TLS sessions (about 47 KiB of
/// heap each); a cap of more plain slots would leave it at 2.
pub const TLS_INTERNAL: usize = 2;

/// Sockets of the station's stack besides the broker sessions: the DHCP client, DNS, the SNTP
/// query and the upload page's two listeners.
pub const BASE_SOCKETS: usize = 5;

/// The broker slots this boot can run: [`SLOTS_WITH_PSRAM`] when `psram_bytes` of PSRAM are in
/// the heap, else [`SLOTS_INTERNAL`]; never more than `max_brokers` (the shared slot table).
pub const fn broker_limit(psram_bytes: usize, max_brokers: usize) -> usize {
    let cap = if psram_bytes > 0 {
        SLOTS_WITH_PSRAM
    } else {
        SLOTS_INTERNAL
    };
    if cap < max_brokers { cap } else { max_brokers }
}

/// How many of the slots may use TLS this boot: all of them with PSRAM, [`TLS_INTERNAL`]
/// without.
pub const fn tls_limit(psram_bytes: usize, max_brokers: usize) -> usize {
    let slots = broker_limit(psram_bytes, max_brokers);
    if psram_bytes > 0 || slots < TLS_INTERNAL {
        slots
    } else {
        TLS_INTERNAL
    }
}

/// Sockets the station's stack needs for `slots` broker sessions.
pub const fn sockets(slots: usize) -> usize {
    BASE_SOCKETS + slots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_slots_with_psram() {
        assert_eq!(broker_limit(8 * 1024 * 1024, 6), 6);
        assert_eq!(broker_limit(1, 6), 6);
        assert_eq!(tls_limit(8 * 1024 * 1024, 6), 6);
    }

    #[test]
    fn two_slots_without_psram() {
        assert_eq!(broker_limit(0, 6), 2);
        assert_eq!(tls_limit(0, 6), 2);
    }

    #[test]
    fn never_more_than_the_slot_table() {
        assert_eq!(broker_limit(8 * 1024 * 1024, 3), 3);
        assert_eq!(broker_limit(0, 1), 1);
        assert_eq!(tls_limit(0, 1), 1);
        assert_eq!(broker_limit(0, 0), 0);
        assert_eq!(tls_limit(usize::MAX, 0), 0);
    }

    #[test]
    fn tls_never_above_the_slots() {
        for psram in [0, 1, 8 << 20] {
            for max in 0..8 {
                assert!(tls_limit(psram, max) <= broker_limit(psram, max));
            }
        }
    }

    #[test]
    fn socket_count() {
        // DHCP, DNS, SNTP and two upload listeners, plus one per broker.
        assert_eq!(sockets(0), 5);
        assert_eq!(sockets(6), 11);
    }
}
