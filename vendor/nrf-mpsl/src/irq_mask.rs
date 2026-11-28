//! Pure, dependency-free NVIC mask construction (embermesh-rs patch, see PATCHES.md).
//!
//! Kept in its own file so the logic can be tested on the host without building the
//! crate for a Cortex-M target:
//! `rustc --edition 2021 --test src/irq_mask.rs -o /tmp/irq_mask_test && /tmp/irq_mask_test`.

/// Builds the NVIC ISER/ICER bit mask for `irqs`, `L` 32-bit words long.
///
/// Bits are OR-ed in, so IRQs sharing a word are all kept. Evaluated at compile time; an
/// IRQ number outside `32 * L` fails const evaluation.
#[allow(dead_code)] // unused on nRF52 builds, which use a literal mask
pub(crate) const fn irq_mask<const L: usize>(irqs: &[usize]) -> [u32; L] {
    let mut mask = [0u32; L];
    let mut i = 0;
    while i < irqs.len() {
        mask[irqs[i] / 32] |= 1u32 << (irqs[i] % 32);
        i += 1;
    }
    mask
}

#[cfg(test)]
mod tests {
    use super::irq_mask;

    // nRF54L15 application core IRQ numbers (nrf-pac): TIMER10 133, RADIO_0 138, GRTC_3 229.
    const RADIO_0: usize = 138;
    const GRTC_3: usize = 229;
    const TIMER10: usize = 133;

    const NRF54L: [u32; 10] = irq_mask(&[RADIO_0, GRTC_3, TIMER10]);

    #[test]
    fn shared_word_keeps_both_bits() {
        // TIMER10 (133) and RADIO_0 (138) are both in word 4.
        assert_eq!(RADIO_0 / 32, TIMER10 / 32);
        assert_eq!(NRF54L[4], (1 << (RADIO_0 % 32)) | (1 << (TIMER10 % 32)));
        assert_ne!(NRF54L[4] & (1 << (RADIO_0 % 32)), 0, "RADIO_0 must survive");
    }

    #[test]
    fn other_words() {
        assert_eq!(NRF54L[7], 1 << (GRTC_3 % 32));
        for (i, w) in NRF54L.iter().enumerate() {
            if i != 4 && i != 7 {
                assert_eq!(*w, 0, "word {i}");
            }
        }
    }

    #[test]
    fn empty_and_duplicates() {
        assert_eq!(irq_mask::<2>(&[]), [0, 0]);
        assert_eq!(irq_mask::<1>(&[3, 3]), [8]);
        assert_eq!(irq_mask::<2>(&[31, 32]), [1 << 31, 1]);
    }

    #[test]
    #[should_panic]
    fn out_of_range_panics() {
        let _ = irq_mask::<1>(&[32]);
    }
}
