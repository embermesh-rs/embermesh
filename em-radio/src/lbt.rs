//! Listen-before-talk outcome counters and their status text (`get lbt.stats`).

use core::fmt;

/// What became of the transmit attempts since boot or the last reset.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct LbtCounters {
    /// Channel found clear and the transmission started. Sends that skip the check do not count.
    pub clear: u32,
    /// Channel found busy.
    pub busy: u32,
    /// Busy verdicts that a reception followed within one full-length packet: the channel really
    /// was in use.
    pub busy_rx: u32,
    /// The channel check or the transmit start failed.
    pub err: u32,
    /// Refused before the channel check: a frame was arriving, or the radio was not ready or
    /// still sending.
    pub gate: u32,
}

/// ZephCore `LoRaRadio::formatLbtCounters`, byte for byte, with its leading space. `has_cad` is
/// false for a radio without a channel check (or not configured yet).
pub fn format_lbt_counters(
    c: &LbtCounters,
    has_cad: bool,
    slot_ms: u32,
    cad_symbols: u8,
    out: &mut dyn fmt::Write,
) -> fmt::Result {
    if !has_cad {
        return write!(out, " lbt:none gate:{} slot:{slot_ms}ms", c.gate);
    }
    // Wrapping, as the C computes it.
    let tries = c.clear.wrapping_add(c.busy);
    let busy_pct = c
        .busy
        .wrapping_mul(100)
        .wrapping_add(tries / 2)
        .checked_div(tries)
        .unwrap_or(0);
    write!(
        out,
        " clr:{} busy:{}({busy_pct}%) rx:{} err:{} gate:{} slot:{slot_ms}ms cad:{cad_symbols}s",
        c.clear, c.busy, c.busy_rx, c.err, c.gate
    )
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;

    use super::*;

    fn text(c: &LbtCounters, has_cad: bool) -> String {
        let mut s = String::new();
        format_lbt_counters(c, has_cad, 12, 4, &mut s).unwrap();
        s
    }

    #[test]
    fn texts() {
        assert_eq!(
            text(&LbtCounters::default(), true),
            " clr:0 busy:0(0%) rx:0 err:0 gate:0 slot:12ms cad:4s"
        );
        let c = LbtCounters {
            clear: 2,
            busy: 1,
            busy_rx: 1,
            err: 3,
            gate: 9,
        };
        assert_eq!(
            text(&c, true),
            " clr:2 busy:1(33%) rx:1 err:3 gate:9 slot:12ms cad:4s"
        );
        assert_eq!(text(&c, false), " lbt:none gate:9 slot:12ms");
    }

    #[test]
    fn a_failing_sink_is_an_error() {
        struct Bad;
        impl fmt::Write for Bad {
            fn write_str(&mut self, _: &str) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        for has_cad in [false, true] {
            assert!(format_lbt_counters(&LbtCounters::default(), has_cad, 0, 0, &mut Bad).is_err());
        }
    }
}
