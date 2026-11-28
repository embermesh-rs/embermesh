//! Login helpers: constant-time compare, password match, small pure helpers.

use zeroize::Zeroize;

/// Reads a little-endian `u32`, zero-padding a short slice.
pub(crate) fn read_u32(b: &[u8]) -> u32 {
    let mut a = [0u8; 4];
    let n = b.len().min(4);
    a[..n].copy_from_slice(&b[..n]);
    u32::from_le_bytes(a)
}

/// Constant-time equality of two equally sized buffers.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A secret copied out of the ACL for one call, wiped on drop.
pub(crate) struct Secret(pub(crate) [u8; 32]);

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Whether `deadline` is at or before `now` (wrapping ms).
pub(crate) fn is_due(now: u32, deadline: u32) -> bool {
    (now.wrapping_sub(deadline) as i32) >= 0
}

/// The outcome of [`match_password`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PwMatch {
    /// The admin password.
    Admin,
    /// The guest password.
    Guest,
    /// Neither.
    None,
}

/// ZephCore server password check. `rx` is the received password (cut to 15 bytes), `admin` and
/// `guest` the stored ones zero-padded to 16 bytes. All comparisons are constant-time over the
/// full 16 bytes. An empty admin password never matches (D52: it would match an empty request).
/// Admin wins over guest.
///
/// The guest comparison is exactly the repeater's: an empty stored guest password matches an empty
/// request. A role that wants "non-empty guest only" (the room server) checks `guest[0] != 0`
/// itself.
pub(crate) fn match_password(rx: &[u8], admin: &[u8; 16], guest: &[u8; 16]) -> PwMatch {
    let mut received = [0u8; 16];
    let n = rx.len().min(15);
    received[..n].copy_from_slice(&rx[..n]);
    let admin_match = ct_eq(&received, admin) & (admin[0] != 0);
    let guest_match = ct_eq(&received, guest);
    received.zeroize();
    if admin_match {
        PwMatch::Admin
    } else if guest_match {
        PwMatch::Guest
    } else {
        PwMatch::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pw(s: &[u8]) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..s.len()].copy_from_slice(s);
        b
    }

    #[test]
    fn match_password_cases() {
        let (a, g) = (pw(b"adm"), pw(b"gst"));
        assert_eq!(match_password(b"adm", &a, &g), PwMatch::Admin);
        assert_eq!(match_password(b"gst", &a, &g), PwMatch::Guest);
        assert_eq!(match_password(b"xxx", &a, &g), PwMatch::None);
        assert_eq!(match_password(b"adm2", &a, &g), PwMatch::None);
        // An empty admin password never matches, even an empty request.
        assert_eq!(match_password(b"", &pw(b""), &g), PwMatch::None);
        // The repeater's guest rule: an empty guest password matches an empty request.
        assert_eq!(match_password(b"", &a, &pw(b"")), PwMatch::Guest);
        // Admin wins when both are equal.
        assert_eq!(
            match_password(b"same", &pw(b"same"), &pw(b"same")),
            PwMatch::Admin
        );
        // Longer than 15 bytes is cut.
        assert_eq!(
            match_password(b"0123456789abcdefXYZ", &pw(b"0123456789abcde"), &g),
            PwMatch::Admin
        );
    }

    #[test]
    fn is_due_wraps() {
        assert!(is_due(10, 10));
        assert!(!is_due(9, 10));
        assert!(is_due(5, u32::MAX - 5));
    }
}
