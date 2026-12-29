//! The signing prefix a node never signs for a caller.
//!
//! EmberMesh Fleet signs its messages with the node's identity key, and starts every such message
//! with `embermesh-fleet/`, so that a signature made for Fleet cannot stand for anything else. A
//! phone app (`CMD_SIGN_*`) and a KISS host (`HW_CMD_SIGN_DATA`) can have the same key sign bytes
//! of their choice. If those bytes could start with the prefix, either one could forge this node's
//! Fleet messages, so both refuse them.

/// The start of every message EmberMesh Fleet signs.
pub const RESERVED_SIGN_PREFIX: &[u8; 16] = b"embermesh-fleet/";

/// Whether `msg` must not be signed for a caller: it starts with [`RESERVED_SIGN_PREFIX`],
/// compared byte for byte.
pub fn is_reserved(msg: &[u8]) -> bool {
    msg.starts_with(RESERVED_SIGN_PREFIX)
}

/// Whether `label` starts with [`RESERVED_SIGN_PREFIX`] and says more after it.
pub(crate) fn is_reserved_and_more(label: &[u8]) -> bool {
    is_reserved(label) && label.len() > RESERVED_SIGN_PREFIX.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_prefix_at_the_start_is_reserved() {
        assert!(is_reserved(b"embermesh-fleet/"));
        assert!(is_reserved(b"embermesh-fleet/change"));
        assert!(!is_reserved(b""));
        assert!(!is_reserved(b"embermesh-fleet"));
        assert!(!is_reserved(b" embermesh-fleet/"));
        assert!(!is_reserved(b"EMBERMESH-FLEET/"));
        assert!(!is_reserved(b"Embermesh-fleet/x"));
    }
}
