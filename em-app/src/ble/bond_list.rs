//! Bond list hygiene: which bonds may be kept in the stack and in flash.
//!
//! TrouBLE 0.8 stores a bond twice during one pairing. When the LTK is ready it adds a stub keyed
//! on the connection address (the phone's resolvable private address, no IRK); after key
//! distribution it adds the real bond (identity address and IRK). Its `add_bond` replaces the
//! *first* entry that matches, so when a phone re-pairs with a new IRK the stub no longer
//! resolves against the old bond: the stub is appended, the real bond replaces the old one, and
//! the stub is left behind. Restoring such a list in order then lets the stub overwrite the real
//! bond.
//!
//! [`sanitize`] is the rule applied before a bond list is saved, after it is loaded, and to the
//! stack's table after a pairing:
//!
//! - a record without an IRK whose address is a resolvable private address is a stub and is
//!   dropped. Such a key could only be found again by that exact RPA, which the phone rotates, so
//!   it is never worth keeping;
//! - when two records belong to the same peer (same identity address, or the same IRK), only the
//!   later one is kept. The list is oldest first, so the later record is the newer key.
//!
//! Everything else, including random identities that do carry an IRK, is kept in its original
//! order.

use super::bonds::BondRecord;

/// HCI address type bit that marks a random address.
const ADDR_KIND_RANDOM: u8 = 0x01;

/// Whether an address is a resolvable private address: random, with the two most significant
/// bits `0b01` (Core Spec Vol 6 Part B 1.3.2.2). `addr` is little-endian, so the top bits are in
/// the last byte.
pub const fn is_resolvable_private(addr_kind: u8, addr: &[u8; 6]) -> bool {
    addr_kind & ADDR_KIND_RANDOM != 0 && addr[5] & 0xC0 == 0x40
}

/// Whether a record is a pre-identity stub: no IRK and an RPA as its address.
pub fn is_stub(rec: &BondRecord) -> bool {
    rec.irk.is_none() && is_resolvable_private(rec.addr_kind, &rec.addr)
}

/// Whether two records belong to the same peer: same identity address (kind and value), or the
/// same IRK.
pub fn same_peer(a: &BondRecord, b: &BondRecord) -> bool {
    (a.addr_kind == b.addr_kind && a.addr == b.addr) || (a.irk.is_some() && a.irk == b.irk)
}

/// What [`sanitize`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dropped {
    /// Pre-identity stubs (RPA, no IRK).
    pub stubs: usize,
    /// Older records superseded by a later record for the same peer.
    pub duplicates: usize,
}

impl Dropped {
    /// Whether nothing was removed.
    pub const fn is_empty(&self) -> bool {
        self.stubs == 0 && self.duplicates == 0
    }
}

/// Removes stubs and superseded duplicates from `records`, keeping the order of what remains.
pub fn sanitize<const N: usize>(records: &mut heapless::Vec<BondRecord, N>) -> Dropped {
    let mut dropped = Dropped::default();
    let mut remove = [false; N];
    for (i, rec) in records.iter().enumerate() {
        if is_stub(rec) {
            dropped.stubs += 1;
            remove[i] = true;
        } else if records[i + 1..]
            .iter()
            .any(|later| !is_stub(later) && same_peer(rec, later))
        {
            dropped.duplicates += 1;
            remove[i] = true;
        }
    }
    let mut i = 0;
    records.retain(|_| {
        i += 1;
        !remove[i - 1]
    });
    dropped
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    /// Phone identity (public), as in the S2.5 hardware log.
    const PHONE: [u8; 6] = [0xE8, 0x08, 0x0E, 0x18, 0xD6, 0xAC];
    /// A connection RPA of that phone (top bits 0b01: 0x5F).
    const RPA: [u8; 6] = [0x84, 0x92, 0x7F, 0x9A, 0xEC, 0x5F];

    pub(crate) fn identity(addr_kind: u8, addr: [u8; 6], irk: u8, ltk: u8) -> BondRecord {
        BondRecord {
            gatt: Default::default(),
            addr_kind,
            addr,
            irk: Some([irk; 16]),
            ltk: [ltk; 16],
            security_level: 2,
            bonded: true,
        }
    }

    pub(crate) fn stub(addr: [u8; 6], ltk: u8) -> BondRecord {
        BondRecord {
            gatt: Default::default(),
            addr_kind: 1,
            addr,
            irk: None,
            ltk: [ltk; 16],
            security_level: 2,
            bonded: true,
        }
    }

    fn run(list: &[BondRecord]) -> (Vec<BondRecord>, Dropped) {
        let mut v: heapless::Vec<BondRecord, 10> = heapless::Vec::from_slice(list).unwrap();
        let dropped = sanitize(&mut v);
        (v.iter().cloned().collect(), dropped)
    }

    #[test]
    fn rpa_detection() {
        assert!(is_resolvable_private(1, &RPA));
        // Static random (0b11), non-resolvable private (0b00), reserved (0b10).
        assert!(!is_resolvable_private(1, &[1, 2, 3, 4, 5, 0xC6]));
        assert!(!is_resolvable_private(1, &[1, 2, 3, 4, 5, 0x06]));
        assert!(!is_resolvable_private(1, &[1, 2, 3, 4, 5, 0x86]));
        // A public address with the same bit pattern is not an RPA.
        assert!(!is_resolvable_private(0, &RPA));
    }

    #[test]
    fn empty_list_stays_empty() {
        assert_eq!(run(&[]), (std::vec![], Dropped::default()));
        assert!(Dropped::default().is_empty());
    }

    #[test]
    fn fresh_pair_keeps_the_single_bond() {
        let id = identity(0, PHONE, 0x11, 0xA);
        assert_eq!(
            run(core::slice::from_ref(&id)),
            (std::vec![id], Dropped::default())
        );
    }

    #[test]
    fn repair_with_new_irk_drops_the_stub() {
        // The S2.5 table: [real bond with new IRK, orphaned stub].
        let id = identity(0, PHONE, 0x22, 0xB);
        let (kept, dropped) = run(&[id.clone(), stub(RPA, 0xB)]);
        assert_eq!(kept, std::vec![id]);
        assert_eq!(
            dropped,
            Dropped {
                stubs: 1,
                duplicates: 0
            }
        );
        assert!(!dropped.is_empty());
    }

    #[test]
    fn corrupted_store_recovers_in_either_order() {
        let id = identity(0, PHONE, 0x22, 0xB);
        for list in [[id.clone(), stub(RPA, 0xB)], [stub(RPA, 0xB), id.clone()]] {
            let (kept, dropped) = run(&list);
            assert_eq!(kept, std::vec![id.clone()]);
            assert_eq!((dropped.stubs, dropped.duplicates), (1, 0));
        }
    }

    #[test]
    fn only_stubs_leaves_nothing() {
        let other_rpa = [1, 2, 3, 4, 5, 0x7F];
        let (kept, dropped) = run(&[stub(RPA, 1), stub(other_rpa, 2)]);
        assert!(kept.is_empty());
        assert_eq!(dropped.stubs, 2);
    }

    #[test]
    fn two_different_phones_are_both_kept_in_order() {
        let android = identity(0, PHONE, 0x22, 0xB);
        let iphone = identity(1, [9, 8, 7, 6, 5, 0xD4], 0x33, 0xC);
        assert_eq!(
            run(&[android.clone(), iphone.clone()]),
            (
                std::vec![android.clone(), iphone.clone()],
                Dropped::default()
            )
        );
        assert_eq!(
            run(&[iphone.clone(), stub(RPA, 0xB), android.clone()]).0,
            std::vec![iphone, android]
        );
    }

    #[test]
    fn stale_identity_for_same_address_is_replaced_by_the_later_one() {
        let old = identity(0, PHONE, 0x11, 0xA);
        let new = identity(0, PHONE, 0x22, 0xB);
        let other = identity(1, [9, 8, 7, 6, 5, 0xD4], 0x33, 0xC);
        let (kept, dropped) = run(&[old, other.clone(), new.clone()]);
        assert_eq!(kept, std::vec![other, new]);
        assert_eq!(
            dropped,
            Dropped {
                stubs: 0,
                duplicates: 1
            }
        );
    }

    #[test]
    fn same_irk_under_another_address_is_a_duplicate() {
        let old = identity(1, [1, 1, 1, 1, 1, 0xC1], 0x44, 0xA);
        let new = identity(1, [2, 2, 2, 2, 2, 0xC2], 0x44, 0xB);
        assert_eq!(run(&[old, new.clone()]).0, std::vec![new]);
    }

    #[test]
    fn same_address_but_other_kind_is_another_peer() {
        let public = identity(0, PHONE, 0x11, 0xA);
        let random = identity(1, PHONE, 0x22, 0xB);
        assert_eq!(
            run(&[public.clone(), random.clone()]).0,
            std::vec![public, random]
        );
    }

    #[test]
    fn rpa_entry_with_an_irk_is_kept() {
        let rpa_with_irk = identity(1, RPA, 0x55, 0xD);
        assert_eq!(
            run(core::slice::from_ref(&rpa_with_irk)),
            (std::vec![rpa_with_irk], Dropped::default())
        );
    }

    #[test]
    fn irkless_non_rpa_identities_are_kept() {
        let public = BondRecord {
            irk: None,
            ..identity(0, PHONE, 0, 0xA)
        };
        let static_random = BondRecord {
            irk: None,
            ..identity(1, [1, 2, 3, 4, 5, 0xC6], 0, 0xB)
        };
        assert_eq!(
            run(&[public.clone(), static_random.clone()]),
            (std::vec![public, static_random], Dropped::default())
        );
    }

    #[test]
    fn a_later_stub_does_not_supersede_an_identity() {
        let id = identity(1, RPA, 0x55, 0xD);
        assert_eq!(run(&[id.clone(), stub(RPA, 0xE)]).0, std::vec![id]);
    }

    #[test]
    fn full_list_with_stubs_and_duplicates() {
        let phones: [BondRecord; 6] =
            core::array::from_fn(|i| identity(1, [i as u8, 0, 0, 0, 0, 0xC0], i as u8 + 1, 1));
        let mut list = phones.to_vec();
        list.push(stub(RPA, 2));
        list.push(identity(1, [0, 0, 0, 0, 0, 0xC0], 1, 9)); // newer key for phones[0]
        let (kept, dropped) = run(&list);
        assert_eq!(kept.len(), 6);
        assert_eq!(kept[..5], phones[1..]);
        assert_eq!(kept[5].ltk, [9; 16]);
        assert_eq!(
            dropped,
            Dropped {
                stubs: 1,
                duplicates: 1
            }
        );
    }
}
