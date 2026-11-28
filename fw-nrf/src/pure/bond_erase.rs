//! Whether the boot must erase the BLE bond region again (a factory reset could not finish it).
//! Pure.
//!
//! Two sources say yes. The volatile one is the previous run's `bond erase` abort marker
//! (`GPREGRET2` plus the retained RAM); it is lost on a power cut. The persistent one is the
//! erase-pending file in `/lfs` (`embermesh::datastore::BOND_ERASE_PENDING`), written before the
//! erase and cleared after it. An unreadable file counts as pending: erasing bonds that were
//! already gone costs the user a re-pair, while skipping the erase would keep the old LTKs valid.

/// What the `/lfs` probe found: `Some(present)`, or `None` if it could not be read.
pub type PendingFlag = Option<bool>;

/// Whether the boot erases the bond region before BLE starts.
pub const fn retry_needed(abort_marker: bool, flag: PendingFlag) -> bool {
    abort_marker
        || match flag {
            Some(present) => present,
            None => true,
        }
}

#[cfg(test)]
mod tests {
    use super::retry_needed;

    #[test]
    fn nothing_pending_is_no_retry() {
        assert!(!retry_needed(false, Some(false)));
    }

    #[test]
    fn the_abort_marker_alone_retries() {
        assert!(retry_needed(true, Some(false)));
    }

    #[test]
    fn the_persistent_flag_alone_retries() {
        // A power cut lost the volatile marker; the flag in /lfs still says so.
        assert!(retry_needed(false, Some(true)));
    }

    #[test]
    fn both_retry() {
        assert!(retry_needed(true, Some(true)));
    }

    #[test]
    fn an_unreadable_flag_retries() {
        assert!(retry_needed(false, None));
        assert!(retry_needed(true, None));
    }
}
