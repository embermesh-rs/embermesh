//! The authentication token a role signs with its identity key for token-login brokers.
//!
//! The role builds the whole message; the network side can only ask for a token for a slot.

use meshcore::identity::LocalIdentity;

use super::TOKEN_MAX;

/// The token did not fit in [`TOKEN_MAX`] bytes (or the signer is not available yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Truncated;

/// Writes `b64url(header) "." b64url(claims) "." hex(signature)` for audience `aud`, issued at
/// `iat` and expiring at `exp` (Unix seconds), into `out` and returns its length.
///
/// # Errors
///
/// [`Truncated`] if the token does not fit in `out`.
///
/// Not implemented yet: always returns [`Truncated`].
pub fn write_token(
    out: &mut [u8; TOKEN_MAX],
    id: &LocalIdentity,
    aud: &str,
    iat: u32,
    exp: u32,
) -> Result<usize, Truncated> {
    let _ = (out, id, aud, iat, exp);
    Err(Truncated)
}
