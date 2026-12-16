//! How many broker slots the network side runs and how many sockets its stack needs.
//!
//! The slot cap follows the heap per TLS session. Measured with MbedTLS's default 16 KiB record
//! buffers: about 47 KiB steady and 55 KiB during the handshake (the records and context plus
//! the TCP buffers). The uplink images build MbedTLS with [`TLS_IN_CONTENT_LEN`] and
//! [`TLS_OUT_CONTENT_LEN`] records instead (feature `tls-small-records`), which takes
//! [`record_buffers_saved`] bytes off each session: about 25 KiB steady and 33 KiB during the
//! handshake (estimated from the figures above, not yet measured). With the PSRAM in the heap
//! every slot fits. Without it the internal heap holds two TLS sessions next to the WiFi driver
//! and the network thread's stack, and no more: the cap stays at the number that was measured
//! until a board without PSRAM has been soaked with the smaller sessions.

/// MbedTLS's `MBEDTLS_SSL_IN_CONTENT_LEN` in the uplink images (the largest record the broker
/// may send). The default is [`MBEDTLS_DEFAULT_CONTENT_LEN`]. Keep in step with the
/// `ssl-in-content-len-*` feature of `tls-small-records` in `fw-esp/Cargo.toml` (a host test
/// checks it).
pub const TLS_IN_CONTENT_LEN: usize = 8192;
/// MbedTLS's `MBEDTLS_SSL_OUT_CONTENT_LEN` in the uplink images (the largest record the node
/// sends; a longer write goes out as several records). Keep in step with the
/// `ssl-out-content-len-*` feature of `tls-small-records`.
pub const TLS_OUT_CONTENT_LEN: usize = 2048;
/// MbedTLS's default for both record buffers, and the largest record TLS allows.
pub const MBEDTLS_DEFAULT_CONTENT_LEN: usize = 16 * 1024;
/// The per-record bytes MbedTLS 3.6 adds to a content length in each record buffer in this
/// build (AEAD suites only: no CBC, so no padding room and a 16-byte tag; no DTLS): the 13-byte
/// internal header, the 16-byte IV room and the 16-byte tag room (`MBEDTLS_SSL_HEADER_LEN`,
/// `MBEDTLS_MAX_IV_LENGTH`, `MBEDTLS_SSL_MAC_ADD`).
pub const MBEDTLS_RECORD_OVERHEAD: usize = 13 + 16 + 16;

/// The heap bytes of one session's two record buffers (`in_buf` and `out_buf`) for the content
/// lengths `in_len` and `out_len`.
pub const fn record_buffer_bytes(in_len: usize, out_len: usize) -> usize {
    (MBEDTLS_RECORD_OVERHEAD + in_len) + (MBEDTLS_RECORD_OVERHEAD + out_len)
}

/// The heap bytes each session saves with [`TLS_IN_CONTENT_LEN`] and [`TLS_OUT_CONTENT_LEN`]
/// against the 16 KiB default.
pub const fn record_buffers_saved() -> usize {
    record_buffer_bytes(MBEDTLS_DEFAULT_CONTENT_LEN, MBEDTLS_DEFAULT_CONTENT_LEN)
        - record_buffer_bytes(TLS_IN_CONTENT_LEN, TLS_OUT_CONTENT_LEN)
}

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

/// The stack guard offset esp-rtos uses when `ESP_HAL_CONFIG_STACK_GUARD_OFFSET` is not set
/// (esp-rtos 0.4 `build.rs`).
pub const DEFAULT_STACK_GUARD_OFFSET: usize = 60;

/// The bytes esp-rtos 0.4 allocates for a thread stack of `stack` bytes (`Task::new`):
/// `stack` plus `4 + guard_offset` when stack overflow detection is built in (counted always
/// here, an upper bound), at least 6 KiB extra in its debug builds (`debug_build`, opt-level
/// 0 or 1), then rounded down to 16 bytes and 16 added.
pub const fn rtos_stack_bytes(stack: usize, guard_offset: usize, debug_build: bool) -> usize {
    let mut extra = 4 + guard_offset;
    if debug_build && extra < 6 * 1024 {
        extra = 6 * 1024;
    }
    ((stack + extra) & !15) + 16
}

/// Parses a decimal `usize` at compile time (an environment value); `None` for an empty or
/// non-decimal text, or one that overflows.
pub const fn parse_usize(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut v: usize = 0;
    let mut i = 0;
    while i < b.len() {
        let d = b[i];
        if !d.is_ascii_digit() {
            return None;
        }
        v = match v.checked_mul(10) {
            Some(x) => match x.checked_add((d - b'0') as usize) {
                Some(y) => y,
                None => return None,
            },
            None => return None,
        };
        i += 1;
    }
    Some(v)
}

/// Sockets the station's stack needs for `slots` broker sessions.
pub const fn sockets(slots: usize) -> usize {
    BASE_SOCKETS + slots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_buffer_sizes() {
        // MbedTLS's defaults: two 16 KiB records plus their overhead.
        assert_eq!(record_buffer_bytes(16_384, 16_384), 32_858);
        assert_eq!(
            record_buffer_bytes(TLS_IN_CONTENT_LEN, TLS_OUT_CONTENT_LEN),
            10_330
        );
        assert_eq!(record_buffers_saved(), 22_528);
    }

    #[test]
    fn the_records_are_smaller_but_hold_the_writers_frame() {
        assert!(TLS_IN_CONTENT_LEN < MBEDTLS_DEFAULT_CONTENT_LEN);
        assert!(TLS_OUT_CONTENT_LEN < MBEDTLS_DEFAULT_CONTENT_LEN);
        // A WebSocket frame (at most 1400 bytes of payload plus its header) fits one record.
        assert!(TLS_OUT_CONTENT_LEN >= 1400 + 14);
        // A broker's certificate message is one record: 8 KiB holds the long public chains.
        assert!(TLS_IN_CONTENT_LEN >= 8 * 1024);
        // Only the sizes MbedTLS's features offer.
        for n in [TLS_IN_CONTENT_LEN, TLS_OUT_CONTENT_LEN] {
            assert!([256, 512, 1024, 2048, 4096, 8192, 16384].contains(&n));
        }
    }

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
    fn rtos_stack_formula() {
        // 16 KiB with the default guard: 16384 + 64, rounded down to 16 and 16 added.
        assert_eq!(rtos_stack_bytes(16 * 1024, 60, false), 16_384 + 64 + 16);
        // Debug builds add at least 6 KiB.
        assert_eq!(rtos_stack_bytes(16 * 1024, 60, true), 16_384 + 6_144 + 16);
        assert_eq!(
            rtos_stack_bytes(16 * 1024, 8_192, true),
            16_384 + 8_196 - 4 + 16
        );
        // Always 16-byte multiples, never smaller than asked.
        for s in [1usize, 15, 16, 17, 1000] {
            let n = rtos_stack_bytes(s, 60, false);
            assert!(n.is_multiple_of(16) && n >= s + 64, "{s}");
        }
    }

    #[test]
    fn parses_the_guard_offset() {
        assert_eq!(parse_usize("60"), Some(60));
        assert_eq!(parse_usize("0"), Some(0));
        assert_eq!(parse_usize(""), None);
        assert_eq!(parse_usize("6x"), None);
        assert_eq!(parse_usize("-1"), None);
        assert_eq!(parse_usize("99999999999999999999999"), None);
    }

    #[test]
    fn socket_count() {
        // DHCP, DNS, SNTP and two upload listeners, plus one per broker.
        assert_eq!(sockets(0), 5);
        assert_eq!(sockets(6), 11);
    }
}
