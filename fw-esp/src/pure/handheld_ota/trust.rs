//! What a package's signature check means to the user, from the result of
//! `embermesh::ota_image::check_signature`.
//!
//! The firmware passes the check's outcome in as [`SigOutcome`] (this module cannot name the
//! `embermesh` types: the pure modules stay free of the firmware's crates), with the build's key
//! policy and the package's unsigned flag:
//!
//! | build | package | `check_signature` | [`Trust`] |
//! |---|---|---|---|
//! | release key | signed by it | `Ok` | `Signed` |
//! | release key | unsigned flag | `Err(Unsigned)` | `Unsigned` |
//! | release key | signed by another key | `Err(BadSignature)` | `ForeignKey` |
//! | dev (no key) | unsigned flag | `Ok` | `Unsigned` |
//! | dev (no key) | signed | `Ok` | `ForeignKey`: this build holds no key to check it with |
//!
//! Any other failure (a header that does not match its bytes, a malformed package) is no trust
//! at all: `None`.

/// The outcome of `check_signature`, as far as trust goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigOutcome {
    /// `Ok(())`.
    Accepted,
    /// `Err(HeaderError::Unsigned)`.
    Unsigned,
    /// `Err(HeaderError::BadSignature)`.
    BadSignature,
    /// Any other error.
    Other,
}

/// How far the package can be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// Signed with the key this build carries.
    Signed,
    /// Carries no signature.
    Unsigned,
    /// Signed, but not with a key this build can check (another key, or a dev build without
    /// one).
    ForeignKey,
}

impl Trust {
    /// The name in the web page's JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Signed => "signed",
            Self::Unsigned => "unsigned",
            Self::ForeignKey => "foreign-key",
        }
    }
}

/// The trust of a package: `has_key` is the build's policy (`KeyPolicy::Release`),
/// `flag_unsigned` the package header's `FLAG_UNSIGNED`, `outcome` the signature check's result.
/// `None` when the check failed for a reason that says nothing about the signer, or the inputs
/// contradict each other.
pub const fn trust(has_key: bool, flag_unsigned: bool, outcome: SigOutcome) -> Option<Trust> {
    match (has_key, outcome) {
        (true, SigOutcome::Accepted) if !flag_unsigned => Some(Trust::Signed),
        (true, SigOutcome::Unsigned) if flag_unsigned => Some(Trust::Unsigned),
        (true, SigOutcome::BadSignature) if !flag_unsigned => Some(Trust::ForeignKey),
        (false, SigOutcome::Accepted) if flag_unsigned => Some(Trust::Unsigned),
        (false, SigOutcome::Accepted) => Some(Trust::ForeignKey),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer as _;
    use embermesh::ota_image::{
        FLAG_UNSIGNED, HEADER_LEN, HeaderError, KeyPolicy, OtaHeader, check_signature, text_field,
    };

    fn outcome(r: Result<(), HeaderError>) -> SigOutcome {
        match r {
            Ok(()) => SigOutcome::Accepted,
            Err(HeaderError::Unsigned) => SigOutcome::Unsigned,
            Err(HeaderError::BadSignature) => SigOutcome::BadSignature,
            Err(_) => SigOutcome::Other,
        }
    }

    /// A header signed by the key of `seed`, or unsigned.
    fn package(seed: Option<[u8; 32]>) -> ([u8; HEADER_LEN], OtaHeader) {
        let mut h = OtaHeader {
            flags: if seed.is_none() { FLAG_UNSIGNED } else { 0 },
            board: text_field("lilygo-tdeck").unwrap(),
            role: text_field("companion").unwrap(),
            version: text_field("1.19.0.2").unwrap(),
            image_len: 1000,
            image_sha256: [7; 32],
            signature: [0; 64],
        };
        if let Some(seed) = seed {
            let raw = h.encode();
            h.signature = signing_key(seed)
                .sign(OtaHeader::signed_bytes(&raw))
                .to_bytes();
        }
        (h.encode(), h)
    }

    /// An Ed25519 key, as `cargo xtask sign` uses.
    fn signing_key(seed: [u8; 32]) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&seed)
    }

    fn trust_of(policy: &KeyPolicy, raw: &[u8; HEADER_LEN], h: &OtaHeader) -> Option<Trust> {
        let has_key = matches!(policy, KeyPolicy::Release(_));
        trust(
            has_key,
            h.flags & FLAG_UNSIGNED != 0,
            outcome(check_signature(raw, h, policy)),
        )
    }

    #[test]
    fn maps_every_real_check_result() {
        let ours = [1u8; 32];
        let theirs = [2u8; 32];
        let key = signing_key(ours).verifying_key().to_bytes();
        let release = KeyPolicy::Release(key);
        let dev = KeyPolicy::DevUnsigned;
        let (raw, h) = package(Some(ours));
        assert_eq!(trust_of(&release, &raw, &h), Some(Trust::Signed));
        assert_eq!(trust_of(&dev, &raw, &h), Some(Trust::ForeignKey));
        let (raw, h) = package(Some(theirs));
        assert_eq!(trust_of(&release, &raw, &h), Some(Trust::ForeignKey));
        assert_eq!(trust_of(&dev, &raw, &h), Some(Trust::ForeignKey));
        let (raw, h) = package(None);
        assert_eq!(trust_of(&release, &raw, &h), Some(Trust::Unsigned));
        assert_eq!(trust_of(&dev, &raw, &h), Some(Trust::Unsigned));
    }

    #[test]
    fn a_header_that_is_not_its_bytes_is_a_bad_signature() {
        // `check_signature` refuses a header parsed from other bytes as a bad signature: under a
        // release key that reads as a foreign key, which is still "not ours".
        let key = signing_key([1; 32]).verifying_key().to_bytes();
        let (mut raw, h) = package(Some([1; 32]));
        raw[20] ^= 1;
        assert_eq!(
            trust_of(&KeyPolicy::Release(key), &raw, &h),
            Some(Trust::ForeignKey)
        );
    }

    #[test]
    fn contradictions_and_other_errors_are_no_trust() {
        use SigOutcome::*;
        assert_eq!(trust(true, true, Accepted), None);
        assert_eq!(trust(true, false, Unsigned), None);
        assert_eq!(trust(true, true, BadSignature), None);
        assert_eq!(trust(false, false, Unsigned), None);
        assert_eq!(trust(false, true, BadSignature), None);
        for k in [true, false] {
            for f in [true, false] {
                assert_eq!(trust(k, f, Other), None);
            }
        }
    }

    #[test]
    fn names() {
        assert_eq!(Trust::Signed.as_str(), "signed");
        assert_eq!(Trust::Unsigned.as_str(), "unsigned");
        assert_eq!(Trust::ForeignKey.as_str(), "foreign-key");
    }
}
