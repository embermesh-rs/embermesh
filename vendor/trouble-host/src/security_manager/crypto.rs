#![warn(missing_docs)]
// This file contains code from Blackrock User-Mode Bluetooth LE Library (https://github.com/mxk/burble)

use core::num::NonZeroU128;

use aes::cipher::{BlockCipherEncrypt, KeyInit};
use aes::Aes128;
use bt_hci::param::BdAddr;
use cmac::digest;
#[cfg(not(feature = "security-p256-cortex-m4"))]
use p256::ecdh;
use rand_core::{CryptoRng, RngCore};

use crate::Address;

/// LE Secure Connections Long Term Key.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
#[repr(transparent)]
pub struct LongTermKey(pub u128);

impl LongTermKey {
    /// Creates a Long Term Key from a `u128` value.
    #[inline(always)]
    pub const fn new(k: u128) -> Self {
        Self(k)
    }
    /// Creates a Long Term Key from a `[u8; 16]` value in little endian.
    #[inline(always)]
    pub const fn from_le_bytes(k: [u8; 16]) -> Self {
        Self(u128::from_le_bytes(k))
    }
    /// Creates a Long Term Key from a `[u8; 16]` value in little endian.
    #[inline(always)]
    pub const fn to_le_bytes(self) -> [u8; 16] {
        self.0.to_le_bytes()
    }

    /// Derives a Long Term Key from a 128-bit Encryption Root (ER) and 16-bit
    /// Diversifier (DIV) ([Vol 3] Part H, Section B.2.2).
    ///
    ///   LTK = d1(ER, DIV, 0)
    #[inline]
    pub fn from_encryption_root(er: u128, div: u16) -> Self {
        Self(d1(er, div, 0))
    }
}

impl From<&LongTermKey> for u128 {
    #[inline(always)]
    fn from(k: &LongTermKey) -> Self {
        k.0
    }
}

impl core::fmt::Display for LongTermKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for LongTermKey {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "{:016x}", self.0)
    }
}

/// Identity Resolving Key.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
#[repr(transparent)]
pub struct IdentityResolvingKey(pub NonZeroU128);

impl IdentityResolvingKey {
    /// Creates an Identity Resolving Key from a `u128` value.
    #[inline(always)]
    pub const fn new(k: u128) -> Option<Self> {
        match NonZeroU128::new(k) {
            Some(k) => Some(Self(k)),
            None => None,
        }
    }

    /// Creates an Identity Resolving Key from a `[u8; 16]` value in little endian.
    #[inline(always)]
    pub const fn from_le_bytes(k: [u8; 16]) -> Option<Self> {
        Self::new(u128::from_le_bytes(k))
    }

    /// Derives an Identity Resolving Key from a 128-bit Identity Root (IR)
    /// ([Vol 3] Part H, Section B.2.3).
    ///
    ///   IRK = d1(IR, 1, 0)
    #[inline]
    pub fn from_identity_root(ir: u128) -> Option<Self> {
        Self::new(d1(ir, 1, 0))
    }

    /// Returns the Identity Resolving Key as `[u8; 16]` value in little endian.
    #[inline(always)]
    pub const fn to_le_bytes(self) -> [u8; 16] {
        self.0.get().to_le_bytes()
    }

    /// Generates a resolvable private address using this key.
    ///
    /// The generated address follows the format described in
    /// Bluetooth Core Specification [Vol 3] Part C, Section 10.8.2.
    pub fn generate_resolvable_address<T: RngCore + CryptoRng>(&self, rng: &mut T) -> [u8; 6] {
        // Generate prand (24 bits with top 2 bits set to 0b01 to indicate resolvable private address)
        let mut prand = [0u8; 3];
        rng.fill_bytes(&mut prand);

        // Set the top 2 bits to 0b01 to indicate resolvable private address
        prand[2] &= 0b00111111; // Clear top 2 bits
        prand[2] |= 0b01000000; // Set 2nd bit from top

        // Calculate hash using ah function
        let hash = self.ah(prand);

        // Construct the address: prand || hash
        let mut address = [0u8; 6];
        address[3..6].copy_from_slice(&prand);
        address[0..3].copy_from_slice(&hash);

        address
    }

    /// Resolves a resolvable private address.
    ///
    /// Returns true if the address was generated using this IRK.
    pub fn resolve_address(&self, address: &BdAddr) -> bool {
        // Extract prand (top 24 bits) and hash (bottom 24 bits)
        let mut prand = [0u8; 3];
        prand.copy_from_slice(&address.raw()[3..6]);

        // Verify the address type bits (top 2 bits should be 0b01)
        if (prand[2] & 0b11000000) != 0b01000000 {
            return false; // Not a resolvable private address
        }

        prand.reverse();

        // Calculate local hash
        let mut local_hash = self.ah(prand);
        local_hash.reverse();

        // Compare with the hash in the address
        let mut address_hash = [0u8; 3];
        address_hash.copy_from_slice(&address.raw()[0..3]);
        local_hash == address_hash
    }

    /// Random address hash function `ah` as defined in
    /// Bluetooth Core Specification [Vol 3] Part H, Section 2.2.2.
    /// https://www.bluetooth.com/wp-content/uploads/Files/Specification/HTML/Core-54/out/en/host/security-manager-specification.html#UUID-03b4d5c9-160c-658a-7aa5-d0b2230d38f1
    fn ah(&self, r: [u8; 3]) -> [u8; 3] {
        let mut r_prime = [0u8; 16];
        r_prime[13..].copy_from_slice(&r);

        let cipher = Aes128::new_from_slice(&self.0.get().to_be_bytes()).unwrap();
        cipher.encrypt_block((&mut r_prime).into());
        // Extract least significant 24 bits (3 bytes) as the result
        r_prime[13..16].try_into().unwrap()
    }
}

impl From<&IdentityResolvingKey> for u128 {
    #[inline(always)]
    fn from(k: &IdentityResolvingKey) -> Self {
        k.0.get()
    }
}

impl core::fmt::Display for IdentityResolvingKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for IdentityResolvingKey {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "{:016x}", self.0)
    }
}

/// RFC-4493 AES-CMAC ([Vol 3] Part H, Section 2.2.5).
#[derive(Debug)]
#[repr(transparent)]
pub struct AesCmac(cmac::Cmac<aes::Aes128>);

impl AesCmac {
    /// Creates new AES-CMAC state using key `k`.
    #[inline(always)]
    #[must_use]
    pub(super) fn new(k: &Key) -> Self {
        Self(digest::KeyInit::new(&k.0))
    }

    /// Creates new AES-CMAC state using an all-zero key for GAP database hash
    /// calculation ([Vol 3] Part G, Section 7.3.1).
    #[inline(always)]
    #[must_use]
    pub fn db_hash() -> Self {
        Self::new(&Key::new(0))
    }

    /// Updates CMAC state.
    #[inline(always)]
    pub fn update(&mut self, b: impl AsRef<[u8]>) -> &mut Self {
        digest::Update::update(&mut self.0, b.as_ref());
        self
    }

    /// Computes the final MAC value.
    #[inline(always)]
    #[must_use]
    pub fn finalize(self) -> u128 {
        u128::from_be_bytes(*digest::FixedOutput::finalize_fixed(self.0).as_ref())
    }

    /// Computes the final MAC value for use as a future key and resets the
    /// state.
    #[inline(always)]
    pub(super) fn finalize_key(&mut self) -> Key {
        // Best effort to avoid leaving copies
        let mut k = Key::new(0);
        digest::FixedOutputReset::finalize_into_reset(&mut self.0, &mut k.0);
        k
    }
}

/// LE Secure Connections check value generated by [`MacKey::f6`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
#[repr(transparent)]
pub struct Check(pub u128);

#[derive(Clone, Copy)]
#[repr(transparent)]
pub(super) struct Key(aes::cipher::Key<aes::Aes128>);

impl Key {
    /// Overwrites the key bytes with zeros (`Key` is `Copy`, so it cannot wipe itself on drop).
    #[cfg(any(feature = "security-p256-cortex-m4", feature = "security-rustcrypto"))]
    fn wipe(&mut self) {
        zeroize::Zeroize::zeroize(self.0.as_mut_slice());
    }

    /// Creates a key from a `u128` value.
    #[inline(always)]
    pub fn new(k: u128) -> Self {
        Self(k.to_be_bytes().into())
    }
}

impl From<&Key> for u128 {
    #[inline(always)]
    fn from(k: &Key) -> Self {
        Self::from_be_bytes(k.0.into())
    }
}

/// Concatenated `AuthReq`, OOB data flag, and IO capability parameters used by
/// [`MacKey::f6`] function ([Vol 3] Part H, Section 2.2.8).
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct IoCap(pub(crate) [u8; 3]);

impl IoCap {
    /// Creates new `IoCap` parameter.
    #[inline(always)]
    pub fn new(auth_req: u8, oob_data: bool, io_cap: u8) -> Self {
        Self([auth_req, u8::from(oob_data), io_cap])
    }
}

/// 128-bit key used to compute LE Secure Connections check value
/// ([Vol 3] Part H, Section 2.2.8).
#[derive(Clone, Copy)]
#[must_use]
#[repr(transparent)]
pub struct MacKey(Key);

impl core::fmt::Debug for MacKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("MacKey").field(&"***").finish()
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for MacKey {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "MacKey(***)");
    }
}

/// Clears the dead stack the CMAC and AES code of f4, f5, f6 and g2 leaves behind: the CMAC
/// subkeys K1 and K2 and the block state are stack locals of `cmac` 0.8 (its `CmacCore` holds
/// only the cipher and the running state, so `zeroize` on drop does not reach them). Only with
/// the cortex-m4 backend, whose `wipe_stack_below` is a no-op off the chip.
#[inline(always)]
fn wipe_cmac_stack() {
    #[cfg(feature = "security-p256-cortex-m4")]
    p256_cortex_m4::wipe_stack_below();
}

impl MacKey {
    /// Generates LE Secure Connections check value
    /// ([Vol 3] Part H, Section 2.2.8).
    #[inline]
    pub fn f6(&self, n1: Nonce, n2: Nonce, r: u128, io_cap: IoCap, a1: Address, a2: Address) -> Check {
        let mut m = AesCmac::new(&self.0);
        m.update(n1.0.to_be_bytes())
            .update(n2.0.to_be_bytes())
            .update(r.to_be_bytes())
            .update(io_cap.0)
            .update(a1.to_bytes())
            .update(a2.to_bytes());
        let check = Check(m.finalize());
        wipe_cmac_stack();
        check
    }
}

/// 128-bit random nonce value ([Vol 3] Part H, Section 2.3.5.6).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[repr(transparent)]
pub struct Nonce(pub u128);

impl Nonce {
    /// Generates a new non-zero random nonce value from the OS CSPRNG.
    ///
    /// # Panics
    ///
    /// Panics if the OS CSPRNG is broken.
    #[allow(clippy::new_without_default)]
    #[inline]
    pub fn new<T: RngCore>(rng: &mut T) -> Self {
        let mut b = [0; core::mem::size_of::<u128>()];
        rng.fill_bytes(b.as_mut_slice());
        let n = u128::from_ne_bytes(b);
        assert_ne!(n, 0);
        Self(n)
    }

    /// Generates LE Secure Connections confirm value
    /// ([Vol 3] Part H, Section 2.2.6).
    #[inline]
    pub fn f4(&self, u: &PublicKeyX, v: &PublicKeyX, z: u8) -> Confirm {
        let mut m = AesCmac::new(&Key::new(self.0));
        m.update(u.as_be_bytes()).update(v.as_be_bytes()).update([z]);
        let confirm = Confirm(m.finalize());
        wipe_cmac_stack();
        confirm
    }

    /// Generates LE Secure Connections numeric comparison value
    /// ([Vol 3] Part H, Section 2.2.9).
    #[inline]
    pub fn g2(&self, pkax: &PublicKeyX, pkbx: &PublicKeyX, nb: &Self) -> NumCompare {
        let mut m = AesCmac::new(&Key::new(self.0));
        m.update(pkax.as_be_bytes())
            .update(pkbx.as_be_bytes())
            .update(nb.0.to_be_bytes());
        #[allow(clippy::cast_possible_truncation)]
        let value = NumCompare(m.finalize() as u32 % 1_000_000);
        wipe_cmac_stack();
        value
    }
}

/// LE Secure Connections confirm value generated by [`Nonce::f4`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
#[repr(transparent)]
pub struct Confirm(pub u128);

/// 6-digit LE Secure Connections numeric comparison value generated by
/// [`Nonce::g2`].
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
#[repr(transparent)]
pub struct NumCompare(pub u32);

/// P-256 elliptic curve secret key. The scalar is wiped when the key drops.
#[cfg(not(feature = "security-p256-cortex-m4"))]
#[derive(Clone)]
#[must_use]
#[repr(transparent)]
pub struct SecretKey(p256::NonZeroScalar);

#[cfg(not(feature = "security-p256-cortex-m4"))]
impl Drop for SecretKey {
    fn drop(&mut self) {
        // `NonZeroScalar::zeroize` overwrites the scalar with volatile writes (and leaves 1, to
        // keep the type's non-zero invariant).
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

#[cfg(not(feature = "security-p256-cortex-m4"))]
impl zeroize::ZeroizeOnDrop for SecretKey {}

/// P-256 elliptic curve secret key.
#[cfg(feature = "security-p256-cortex-m4")]
#[derive(Clone)]
#[must_use]
#[repr(transparent)]
pub struct SecretKey(p256_cortex_m4::SecretKey);

impl core::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("SecretKey").field(&"***").finish()
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for SecretKey {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "SecretKey(***)");
    }
}

#[cfg(feature = "security-p256-cortex-m4")]
impl SecretKey {
    /// Generates a new random secret key.
    #[allow(clippy::new_without_default)]
    pub fn new<T: RngCore + CryptoRng>(rng: &mut T) -> Self {
        Self(p256_cortex_m4::SecretKey::random(rng))
    }

    /// Computes the associated public key.
    pub fn public_key(&self) -> PublicKey {
        let pk = self.0.public_key();
        PublicKey {
            x: PublicKeyX(Coord(pk.x())),
            y: Coord(pk.y()),
        }
    }

    /// Computes a shared secret from the local secret key and remote public
    /// key. Returns [`None`] if the public key is either invalid or derived
    /// from the same secret key ([Vol 3] Part H, Section 2.3.5.6.1).
    ///
    /// `local_pk` must be the public key of `self`; passing it in avoids an
    /// expensive scalar multiplication to recompute it.
    #[must_use]
    pub fn dh_key(&self, pk: PublicKey, local_pk: &PublicKey) -> Option<DHKey> {
        if pk.is_debug() {
            return None; // TODO: Compile-time option for debug-only mode
        }
        // CVE-2020-26558 (Core spec errata, Vol 3 Part H 2.3.5.6.1): refuse a peer key whose X
        // equals the local X. That covers the local key and its negation (same X, y -> p - y),
        // which gives a predictable DHKey; the whole-key comparison missed the negation.
        if pk.x == local_pk.x {
            return None;
        }

        let mut bytes = zeroize::Zeroizing::new([0u8; 64]);
        bytes[..32].copy_from_slice(pk.x.as_be_bytes());
        bytes[32..].copy_from_slice(&pk.y.0);
        // from_untagged_bytes validates that the point is on the curve
        let rpk = p256_cortex_m4::PublicKey::from_untagged_bytes(&bytes[..]).ok()?;
        // `agree` fails if the C code rejects the point; the shared secret is wiped on drop.
        dh_from_agree(self.0.agree(&rpk))
    }
}

/// Turns the result of `agree` into a `DHKey`: `Err` (the C code rejected the point) is `None`.
/// The shared secret is wiped on drop.
#[cfg(feature = "security-p256-cortex-m4")]
fn dh_from_agree(shared: p256_cortex_m4::Result<p256_cortex_m4::SharedSecret>) -> Option<DHKey> {
    let shared = shared.ok()?;
    // Written straight into the `DHKey` that is returned (no intermediate copy of the secret).
    let mut dh = DHKey([0u8; 32]);
    dh.0.copy_from_slice(shared.as_bytes());
    Some(dh)
}

#[cfg(not(feature = "security-p256-cortex-m4"))]
impl SecretKey {
    /// Generates a new random secret key.
    #[allow(clippy::new_without_default)]
    #[inline(never)]
    pub fn new<T: RngCore + CryptoRng>(rng: &mut T) -> Self {
        use p256::elliptic_curve::Generate;
        Self(p256::NonZeroScalar::generate_from_rng(&mut Rng06(rng)))
    }

    /// Computes the associated public key.
    #[inline(never)]
    pub fn public_key(&self) -> PublicKey {
        use p256::elliptic_curve::sec1::Coordinates::Uncompressed;
        use p256::elliptic_curve::sec1::ToSec1Point;
        let p = p256::PublicKey::from_secret_scalar(&self.0).to_sec1_point(false);
        match p.coordinates() {
            Uncompressed { x, y } => PublicKey {
                x: PublicKeyX(Coord(*x.as_ref())),
                y: Coord(*y.as_ref()),
            },
            _ => unreachable!("invalid secret key"),
        }
    }

    /// Computes a shared secret from the local secret key and remote public
    /// key. Returns [`None`] if the public key is either invalid or derived
    /// from the same secret key ([Vol 3] Part H, Section 2.3.5.6.1).
    ///
    /// `local_pk` must be the public key of `self`; passing it in avoids an
    /// expensive scalar multiplication to recompute it.
    #[must_use]
    #[inline(never)]
    pub fn dh_key(&self, pk: PublicKey, local_pk: &PublicKey) -> Option<DHKey> {
        use p256::elliptic_curve::sec1::FromSec1Point;
        if pk.is_debug() {
            return None; // TODO: Compile-time option for debug-only mode
        }
        // CVE-2020-26558 (Core spec errata, Vol 3 Part H 2.3.5.6.1): refuse a peer key whose X
        // equals the local X. That covers the local key and its negation (same X, y -> p - y);
        // the whole-key comparison missed the negation. Same rule as the cortex-m4 backend.
        if pk.x == local_pk.x {
            return None;
        }

        let (x, y) = (&pk.x.0 .0.into(), &pk.y.0.into());
        let rep = p256::Sec1Point::from_affine_coordinates(x, y, false);
        // Constant-time ops not required:
        // https://github.com/RustCrypto/traits/issues/1227
        // `from_sec1_point` checks that the point is on the curve and not the identity.
        let rpk: Option<p256::PublicKey> = p256::PublicKey::from_sec1_point(&rep).into_option();
        rpk.map(|rpk| DHKey(ecdh::diffie_hellman(&self.0, rpk.as_affine())))
    }
}

/// Presents a `rand_core` 0.6 generator (the one the security manager seeds and passes around) as
/// the `rand_core` 0.10 generator that RustCrypto `p256` 0.14 asks for. Every call forwards to the
/// wrapped generator unchanged; nothing is buffered, so no random bytes outlive the call.
#[cfg(not(feature = "security-p256-cortex-m4"))]
struct Rng06<'a, T: RngCore + CryptoRng>(&'a mut T);

#[cfg(not(feature = "security-p256-cortex-m4"))]
impl<T: RngCore + CryptoRng> p256::elliptic_curve::rand_core::TryRng for Rng06<'_, T> {
    type Error = core::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(self.0.next_u32())
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(self.0.next_u64())
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        self.0.fill_bytes(dst);
        Ok(())
    }
}

// The wrapped generator is a `CryptoRng` (the bound on `Rng06`), so the adapter is one too.
#[cfg(not(feature = "security-p256-cortex-m4"))]
impl<T: RngCore + CryptoRng> p256::elliptic_curve::rand_core::TryCryptoRng for Rng06<'_, T> {}

/// Entry points for the on-target P-256 self-test (vendored patch, feature `selftest`): they go
/// through the same `SecretKey::dh_key` that the pairing code calls.
#[cfg(feature = "selftest")]
pub mod selftest {
    use rand_core::SeedableRng;

    use super::{Coord, PublicKey, PublicKeyX, SecretKey};

    /// Outcome of [`dh`].
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Dh {
        /// The secret key is not in 1..=n-1 (not reachable from pairing, which generates keys).
        BadSecret,
        /// `dh_key` returned `None`: invalid point, debug key, or the local public key.
        Rejected,
        /// The big-endian x-coordinate of the shared point.
        Shared([u8; 32]),
    }

    /// `SecretKey::dh_key` with secret `sk_be` against the peer point (`x`, `y` big-endian).
    pub fn dh(sk_be: &[u8; 32], x: &[u8; 32], y: &[u8; 32]) -> Dh {
        let Ok(k) = p256_cortex_m4::SecretKey::from_bytes(sk_be) else {
            return Dh::BadSecret;
        };
        let sk = SecretKey(k);
        let local = sk.public_key();
        let peer = PublicKey {
            x: PublicKeyX(Coord(*x)),
            y: Coord(*y),
        };
        match sk.dh_key(peer, &local) {
            None => Dh::Rejected,
            Some(d) => Dh::Shared(d.secret_bytes()),
        }
    }

    /// The generic SEC1 decode plus `agree` of the P-256 backend (compressed and other encodings
    /// the 64-byte LESC wire format cannot carry). Not used by pairing.
    pub fn sec1_dh(sk_be: &[u8; 32], peer: &[u8]) -> Dh {
        let Ok(sk) = p256_cortex_m4::SecretKey::from_bytes(sk_be) else {
            return Dh::BadSecret;
        };
        let Ok(pk) = p256_cortex_m4::PublicKey::from_sec1_bytes(peer) else {
            return Dh::Rejected;
        };
        match sk.agree(&pk) {
            Ok(s) => Dh::Shared(*s.as_bytes()),
            Err(_) => Dh::Rejected,
        }
    }

    /// Known-answer tests of the LESC functions on the cortex-m4 build (Core spec Vol 3 Part H
    /// Appendix D sample data: f4 D.2, f5 D.3, f6 D.4, g2 D.5), the little-endian wire decoding of
    /// `PublicKey::from_bytes`, and the `agree` error mapping. Returns `(name, passed)` pairs.
    pub fn lesc_kat() -> [(&'static str, bool); 8] {
        use bt_hci::param::{AddrKind, BdAddr};

        use super::{Address, DHKey, IoCap, Key, MacKey, Nonce, NumCompare};

        let be = |hi: u128, lo: u128| {
            let mut b = [0u8; 32];
            b[..16].copy_from_slice(&hi.to_be_bytes());
            b[16..].copy_from_slice(&lo.to_be_bytes());
            b
        };
        let u = PublicKeyX(Coord(be(0x20b003d2_f297be2c_5e2c83a7_e9f9a5b9, 0xeff49111_acf4fddb_cc030148_0e359de6)));
        let v = PublicKeyX(Coord(be(0x55188b3d_32f6bb9a_900afcfb_eed4e72a, 0x59cb9ac2_f19d7cfb_6b4fdd49_f47fc5fd)));
        let n1 = Nonce(0xd5cb8454_d177733e_ffffb2ec_712baeab);
        let n2 = Nonce(0xa6e8e7cc_25a75f6e_216583f7_ff3dc4cf);
        let a1 = Address::new(AddrKind::PUBLIC, BdAddr::new([0xce, 0xbf, 0x37, 0x37, 0x12, 0x56]));
        let a2 = Address::new(AddrKind::PUBLIC, BdAddr::new([0xc1, 0xcf, 0x2d, 0x70, 0x13, 0xa7]));

        let f4 = n1.f4(&u, &v, 0).0 == 0xf2c916f1_07a9bd1c_f1eda1be_a974872d;
        let g2 = n1.g2(&u, &v, &n2) == NumCompare(0x2f9ed5ba % 1_000_000);
        let f6 = MacKey(Key::new(0x2965f176_a1084a02_fd3f6a20_ce636e20))
            .f6(n1, n2, 0x12a3343b_b453bb54_08da42d2_0c2d0fc8, IoCap([0x01, 0x01, 0x02]), a1, a2)
            .0
            == 0xe3c47398_9cd0e8c5_d26c0b09_da958f61;
        let w = DHKey(be(0xec0234a3_57c8ad05_341010a6_0a397d9b, 0x99796b13_b4f866f1_868d34f3_73bfa698));
        let (mk, ltk) = w.f5(n1, n2, a1, a2);
        let f5 = ltk.0 == 0x69867911_69d7cd23_980522b5_94750a38 && u128::from(&mk.0) == 0x2965f176_a1084a02_fd3f6a20_ce636e20;

        // `PublicKey::from_bytes` takes the wire form (x then y, little-endian each). The peer
        // key below is the Core spec Vol 3 Part H D.2 sample key B; if the byte order were wrong,
        // it would not be on the curve and `dh_key` (against the key of secret 1) would be None.
        let wire: [u8; 64] = [
            0x0d, 0x80, 0x33, 0x93, 0xad, 0x1f, 0x7e, 0x9a, 0x30, 0xc9, 0x6e, 0x01, 0x78, 0xf3, 0x43, 0x14, 0xa0, 0x57,
            0xae, 0xa5, 0xa8, 0xee, 0x75, 0x51, 0x3f, 0xaa, 0xb1, 0x80, 0x75, 0xc7, 0x14, 0x50, 0x73, 0x9a, 0x98, 0x95,
            0x36, 0x2e, 0xe6, 0x81, 0x5f, 0xbf, 0x16, 0xa2, 0x8c, 0xf6, 0x9d, 0xdc, 0x1f, 0xb8, 0x84, 0x8c, 0x7d, 0x37,
            0x36, 0xe4, 0x36, 0x3c, 0xb3, 0xe8, 0xfe, 0x4a, 0x73, 0xc6,
        ];
        let peer = PublicKey::from_bytes(&wire);
        let mut rx = [0u8; 32];
        rx.copy_from_slice(&wire[..32]);
        rx.reverse();
        let mut ry = [0u8; 32];
        ry.copy_from_slice(&wire[32..]);
        ry.reverse();
        let from_bytes_order = peer.x.as_be_bytes() == &rx && peer.y.0 == ry;
        let mut one = [0u8; 32];
        one[31] = 1;
        let from_bytes_dh = p256_cortex_m4::SecretKey::from_bytes(&one).is_ok_and(|k| {
            let sk = SecretKey(k);
            let local = sk.public_key();
            sk.dh_key(peer, &local).is_some()
        });

        // `agree` failing (the C code returns false) must give `None`; a good result gives `Some`.
        let agree_err = super::dh_from_agree(Err(p256_cortex_m4::Error)).is_none();
        let sk = p256_cortex_m4::SecretKey::from_bytes(&one).ok();
        let agree_ok = sk.is_some_and(|k| {
            let g = p256_cortex_m4::PublicKey::from_sec1_bytes(&[
                0x02, 0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5, 0x63, 0xa4, 0x40, 0xf2,
                0x77, 0x03, 0x7d, 0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4, 0xa1, 0x39, 0x45, 0xd8, 0x98, 0xc2, 0x96,
            ]);
            g.is_ok_and(|g| super::dh_from_agree(k.agree(&g)).is_some())
        });

        [
            ("kat f4", f4),
            ("kat f5", f5),
            ("kat f6", f6),
            ("kat g2", g2),
            ("PublicKey::from_bytes LE->BE", from_bytes_order),
            ("from_bytes point decodes + dh", from_bytes_dh),
            ("agree Err -> None", agree_err),
            ("agree Ok -> Some", agree_ok),
        ]
    }

    /// The public key `SecretKey::public_key` derives from `sk_be`, as `x || y` big-endian.
    pub fn public_key(sk_be: &[u8; 32]) -> Option<[u8; 64]> {
        let sk = SecretKey(p256_cortex_m4::SecretKey::from_bytes(sk_be).ok()?);
        let pk = sk.public_key();
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(pk.x.as_be_bytes());
        out[32..].copy_from_slice(&pk.y.0);
        Some(out)
    }

    /// One key generation only (`SecretKey::new`, the security manager's keygen: random scalar,
    /// then the generic base-point multiplication), seeded as the manager seeds its RNG. For the
    /// stack measurement of the keygen alone; true when the public key is not the point at 0.
    pub fn keygen(seed: [u8; 32]) -> bool {
        let mut rng = rand_chacha::ChaCha12Rng::from_seed(seed);
        let a = SecretKey::new(&mut rng);
        a.public_key().x.as_be_bytes() != &[0u8; 32]
    }

    /// Two key generations (seeded the way the security manager seeds its RNG), both public
    /// keys, and both `dh_key` directions; true when the two shared secrets are equal.
    pub fn keygen_dh(seed: [u8; 32]) -> bool {
        let mut rng = rand_chacha::ChaCha12Rng::from_seed(seed);
        let a = SecretKey::new(&mut rng);
        let b = SecretKey::new(&mut rng);
        let (pa, pb) = (a.public_key(), b.public_key());
        match (a.dh_key(pb, &pa), b.dh_key(pa, &pb)) {
            (Some(x), Some(y)) => x.secret_bytes() == y.secret_bytes(),
            _ => false,
        }
    }
}

/// P-256 elliptic curve public key ([Vol 3] Part H, Section 3.5.6).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
pub struct PublicKey {
    pub x: PublicKeyX,
    pub y: Coord,
}

impl PublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut x = [0u8; 32];
        let mut y = [0u8; 32];

        x.copy_from_slice(&bytes[..32]);
        y.copy_from_slice(&bytes[32..]);

        x.reverse();
        y.reverse();

        Self {
            x: PublicKeyX(Coord(x)),
            y: Coord(y),
        }
    }

    /// Returns the public key X coordinate.
    #[inline(always)]
    pub const fn x(&self) -> &PublicKeyX {
        &self.x
    }

    /// Returns whether `self` is the debug public key
    /// ([Vol 3] Part H, Section 2.3.5.6.1).
    #[allow(clippy::unreadable_literal)]
    #[allow(clippy::unusual_byte_groupings)]
    fn is_debug(&self) -> bool {
        let (x, y) = (&self.x.0 .0, &self.y.0);
        x[..16] == u128::to_be_bytes(0x20b003d2_f297be2c_5e2c83a7_e9f9a5b9)
            && x[16..] == u128::to_be_bytes(0xeff49111_acf4fddb_cc030148_0e359de6)
            && y[..16] == u128::to_be_bytes(0xdc809c49_652aeb6d_63329abf_5a52155c)
            && y[16..] == u128::to_be_bytes(0x766345c2_8fed3024_741c8ed0_1589d28b)
    }
}

/// 256-bit elliptic curve coordinate in big-endian byte order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[repr(transparent)]
pub struct Coord([u8; 256 / u8::BITS as usize]);

impl Coord {
    /// Returns the coordinate in big-endian byte order.
    #[inline(always)]
    pub(super) const fn as_be_bytes(&self) -> &[u8; core::mem::size_of::<Self>()] {
        &self.0
    }
}

/// P-256 elliptic curve public key affine X coordinate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
#[repr(transparent)]
pub struct PublicKeyX(Coord);

impl PublicKeyX {
    /// Creates the coordinate from a big-endian encoded byte array.
    #[cfg(test)]
    #[inline]
    pub(super) const fn from_be_bytes(x: [u8; core::mem::size_of::<Self>()]) -> Self {
        Self(Coord(x))
    }

    /// Returns the coordinate in big-endian byte order.
    #[inline(always)]
    pub(super) const fn as_be_bytes(&self) -> &[u8; core::mem::size_of::<Self>()] {
        &self.0 .0
    }
}

/// P-256 elliptic curve shared secret ([Vol 3] Part H, Section 2.3.5.6.1).
#[cfg(not(feature = "security-p256-cortex-m4"))]
#[must_use]
#[repr(transparent)]
pub struct DHKey(ecdh::SharedSecret);

/// P-256 elliptic curve shared secret ([Vol 3] Part H, Section 2.3.5.6.1).
#[cfg(feature = "security-p256-cortex-m4")]
#[derive(Clone, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
#[must_use]
#[repr(transparent)]
pub struct DHKey([u8; 32]);

#[cfg(not(feature = "security-p256-cortex-m4"))]
impl Clone for DHKey {
    fn clone(&self) -> Self {
        Self(ecdh::SharedSecret::from(*self.0.raw_secret_bytes()))
    }
}

impl core::fmt::Debug for DHKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("DHKey").field(&"***").finish()
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for DHKey {
    fn format(&self, fmt: defmt::Formatter) {
        defmt::write!(fmt, "DHKey(***)");
    }
}

impl DHKey {
    /// Big-endian x-coordinate of the shared secret.
    #[cfg(feature = "selftest")]
    fn secret_bytes(&self) -> [u8; 32] {
        self.0
    }

    /// Generates LE Secure Connections `MacKey` and `LTK`
    /// ([Vol 3] Part H, Section 2.2.7).
    #[inline]
    pub fn f5(&self, n1: Nonce, n2: Nonce, a1: Address, a2: Address) -> (MacKey, LongTermKey) {
        let n1 = n1.0.to_be_bytes();
        let n2 = n2.0.to_be_bytes();
        let half = |m: &mut AesCmac, counter: u8| {
            m.update([counter])
                .update(b"btle")
                .update(n1)
                .update(n2)
                .update(a1.to_bytes())
                .update(a2.to_bytes())
                .update(256_u16.to_be_bytes())
                .finalize_key()
        };
        let mut m = AesCmac::new(&Key::new(0x6C88_8391_AAF5_A538_6037_0BDB_5A60_83BE));
        // The cortex-m4 `DHKey` is a plain array: MAC it in place, no copy.
        #[cfg(feature = "security-p256-cortex-m4")]
        m.update(&self.0);
        // RustCrypto: MAC the shared secret where it lives, no copy either.
        #[cfg(not(feature = "security-p256-cortex-m4"))]
        m.update(self.0.raw_secret_bytes().as_slice());
        // T is a key derived from the DHKey: wipe it once the second CMAC has taken it.
        let mut t = m.finalize_key();
        let mut m = AesCmac::new(&t);
        #[cfg(any(feature = "security-p256-cortex-m4", feature = "security-rustcrypto"))]
        t.wipe();
        #[cfg(not(any(feature = "security-p256-cortex-m4", feature = "security-rustcrypto")))]
        let _ = &mut t;
        let keys = (MacKey(half(&mut m, 0)), LongTermKey(u128::from(&half(&mut m, 1))));
        wipe_cmac_stack();
        keys
    }
}

#[cfg(feature = "legacy-pairing")]
#[allow(clippy::too_many_arguments)]
/// Confirm value generation function `c1` for LE Legacy Pairing
/// ([Vol 3] Part H, Section 2.2.3).
///
/// Uses two rounds of AES-128 with XOR combining:
///   c1(k, r, preq, pres, iat, ia, rat, ra) = e(k, e(k, r XOR p1) XOR p2)
/// where:
///   p1 = pres || preq || rat || iat
///   p2 = padding || ia || ra
///
/// - `preq`/`pres`: 7 bytes each in wire order (command code at index 0)
/// - `iat`/`rat`: address type (0=public, 1=random)
/// - `ia`/`ra`: 6-byte address in MSO order (reversed from BdAddr raw)
pub(super) fn c1(
    k: u128,
    r: u128,
    preq: &[u8; 7],
    pres: &[u8; 7],
    iat: u8,
    ia: &[u8; 6],
    rat: u8,
    ra: &[u8; 6],
) -> u128 {
    // p1 = pres || preq || rat || iat (MSO to LSO, 16 bytes)
    // preq/pres are treated as LE integers in the concatenation, so the wire-order
    // bytes must be reversed to place the most significant byte at the MSO position.
    let mut pres_rev = *pres;
    pres_rev.reverse();
    let mut preq_rev = *preq;
    preq_rev.reverse();

    let mut p1 = [0u8; 16];
    p1[0..7].copy_from_slice(&pres_rev);
    p1[7..14].copy_from_slice(&preq_rev);
    p1[14] = rat;
    p1[15] = iat;

    // p2 = padding(4) || ia(6) || ra(6) (MSO to LSO)
    let mut p2 = [0u8; 16];
    p2[4..10].copy_from_slice(ia);
    p2[10..16].copy_from_slice(ra);

    let cipher = Aes128::new_from_slice(&k.to_be_bytes()).unwrap();

    // e(k, r XOR p1)
    let r_bytes = r.to_be_bytes();
    let mut block = [0u8; 16];
    for i in 0..16 {
        block[i] = r_bytes[i] ^ p1[i];
    }
    cipher.encrypt_block((&mut block).into());

    // e(k, result XOR p2)
    for i in 0..16 {
        block[i] ^= p2[i];
    }
    cipher.encrypt_block((&mut block).into());

    u128::from_be_bytes(block)
}

#[cfg(feature = "legacy-pairing")]
/// Short Term Key (STK) generation function `s1` for LE Legacy Pairing
/// ([Vol 3] Part H, Section 2.2.4).
///
///   s1(k, r1, r2) = e(k, r1' || r2')
/// where r1' and r2' are the least significant 64 bits of r1 and r2.
pub(super) fn s1(k: u128, r1: u128, r2: u128) -> u128 {
    let r1_bytes = r1.to_be_bytes();
    let r2_bytes = r2.to_be_bytes();

    // r1' = r1[63:0] = least significant 8 bytes (bytes [8..16] in big-endian)
    // r2' = r2[63:0] = least significant 8 bytes
    let mut r_prime = [0u8; 16];
    r_prime[0..8].copy_from_slice(&r1_bytes[8..16]);
    r_prime[8..16].copy_from_slice(&r2_bytes[8..16]);

    let cipher = Aes128::new_from_slice(&k.to_be_bytes()).unwrap();
    cipher.encrypt_block((&mut r_prime).into());

    u128::from_be_bytes(r_prime)
}

/// Diversifying function `d1` ([Vol 3] Part H, Section B.2.1).
///
///   d1(k, d, r) = e(k, d')
/// where d' = padding(96) || r || d, with the least significant octet of `d`
/// becoming the least significant octet of `d'`.
pub(super) fn d1(k: u128, d: u16, r: u16) -> u128 {
    let mut d_prime = [0u8; 16];
    d_prime[12..14].copy_from_slice(&r.to_be_bytes());
    d_prime[14..16].copy_from_slice(&d.to_be_bytes());

    let cipher = Aes128::new_from_slice(&k.to_be_bytes()).unwrap();
    cipher.encrypt_block((&mut d_prime).into());

    u128::from_be_bytes(d_prime)
}

/// Combines `hi` and `lo` values into a big-endian byte array.
#[allow(clippy::redundant_pub_crate)]
#[cfg(test)]
pub(super) fn u256<T: From<[u8; 32]>>(hi: u128, lo: u128) -> T {
    let mut b = [0; 32];
    b[..16].copy_from_slice(&hi.to_be_bytes());
    b[16..].copy_from_slice(&lo.to_be_bytes());
    T::from(b)
}

/// The P-256 ECDH table of the nRF self-test image (Wycheproof plus hand-made cases, generated and
/// cross-checked by `fw-nrf/tools/p256-vectors`), read from the embermesh tree (vendored patch).
#[cfg(all(test, not(feature = "security-p256-cortex-m4")))]
#[path = "../../../../fw-nrf/src/bin/p256_selftest/vectors.rs"]
#[allow(dead_code, clippy::all)]
mod p256_vectors;

#[allow(clippy::unreadable_literal)]
#[allow(clippy::unusual_byte_groupings)]
#[cfg(test)]
mod tests {
    use rand_core::OsRng;

    use super::*;
    extern crate std;
    use bt_hci::param::{AddrKind, BdAddr};

    #[test]
    fn sizes() {
        assert_eq!(core::mem::size_of::<Coord>(), 32);
        assert_eq!(core::mem::size_of::<PublicKey>(), 64);
        assert_eq!(core::mem::size_of::<SecretKey>(), 32);
        assert_eq!(core::mem::size_of::<DHKey>(), 32);
    }

    /// Debug mode key ([Vol 3] Part H, Section 2.3.5.6.1).
    #[test]
    fn debug_key() {
        let sk = secret_key(
            0x3f49f6d4_a3c55f38_74c9b3e3_d2103f50,
            0x4aff607b_eb40b799_5899b8a6_cd3c1abd,
        );
        let pk = PublicKey {
            x: PublicKeyX(Coord(u256(
                0x20b003d2_f297be2c_5e2c83a7_e9f9a5b9,
                0xeff49111_acf4fddb_cc030148_0e359de6,
            ))),
            y: Coord(u256(
                0xdc809c49_652aeb6d_63329abf_5a52155c,
                0x766345c2_8fed3024_741c8ed0_1589d28b,
            )),
        };
        assert_eq!(sk.public_key(), pk);
        assert!(pk.is_debug());
    }

    /// P-256 data set 1 ([Vol 2] Part G, Section 7.1.2.1).
    #[test]
    fn p256_1() {
        let (ska, skb) = (
            secret_key(
                0x3f49f6d4_a3c55f38_74c9b3e3_d2103f50,
                0x4aff607b_eb40b799_5899b8a6_cd3c1abd,
            ),
            secret_key(
                0x55188b3d_32f6bb9a_900afcfb_eed4e72a,
                0x59cb9ac2_f19d7cfb_6b4fdd49_f47fc5fd,
            ),
        );
        let (pka, pkb) = (
            PublicKey {
                x: PublicKeyX(Coord(u256(
                    0x20b003d2_f297be2c_5e2c83a7_e9f9a5b9,
                    0xeff49111_acf4fddb_cc030148_0e359de6,
                ))),
                y: Coord(u256(
                    0xdc809c49_652aeb6d_63329abf_5a52155c,
                    0x766345c2_8fed3024_741c8ed0_1589d28b,
                )),
            },
            PublicKey {
                x: PublicKeyX(Coord(u256(
                    0x1ea1f0f0_1faf1d96_09592284_f19e4c00,
                    0x47b58afd_8615a69f_559077b2_2faaa190,
                ))),
                y: Coord(u256(
                    0x4c55f33e_429dad37_7356703a_9ab85160,
                    0x472d1130_e28e3676_5f89aff9_15b1214a,
                )),
            },
        );
        let dh_key = shared_secret(
            0xec0234a3_57c8ad05_341010a6_0a397d9b,
            0x99796b13_b4f866f1_868d34f3_73bfa698,
        );
        assert_eq!(ska.public_key(), pka);
        assert_eq!(skb.public_key(), pkb);
        assert_eq!(
            ska.dh_key(pkb, &pka).unwrap().0.raw_secret_bytes(),
            dh_key.0.raw_secret_bytes()
        );

        assert!(!pkb.is_debug());
        assert!(skb.dh_key(pkb, &pkb).is_none());
    }

    /// P-256 data set 2 ([Vol 2] Part G, Section 7.1.2.2).
    #[test]
    fn p256_2() {
        let (ska, skb) = (
            secret_key(
                0x06a51669_3c9aa31a_6084545d_0c5db641,
                0xb48572b9_7203ddff_b7ac73f7_d0457663,
            ),
            secret_key(
                0x529aa067_0d72cd64_97502ed4_73502b03,
                0x7e8803b5_c60829a5_a3caa219_505530ba,
            ),
        );
        let (pka, pkb) = (
            PublicKey {
                x: PublicKeyX(Coord(u256(
                    0x2c31a47b_5779809e_f44cb5ea_af5c3e43,
                    0xd5f8faad_4a8794cb_987e9b03_745c78dd,
                ))),
                y: Coord(u256(
                    0x91951218_3898dfbe_cd52e240_8e43871f,
                    0xd0211091_17bd3ed4_eaf84377_43715d4f,
                )),
            },
            PublicKey {
                x: PublicKeyX(Coord(u256(
                    0xf465e43f_f23d3f1b_9dc7dfc0_4da87581,
                    0x84dbc966_204796ec_cf0d6cf5_e16500cc,
                ))),
                y: Coord(u256(
                    0x0201d048_bcbbd899_eeefc424_164e33c2,
                    0x01c2b010_ca6b4d43_a8a155ca_d8ecb279,
                )),
            },
        );
        let dh_key = shared_secret(
            0xab85843a_2f6d883f_62e5684b_38e30733,
            0x5fe6e194_5ecd1960_4105c6f2_3221eb69,
        );
        assert_eq!(ska.public_key(), pka);
        assert_eq!(skb.public_key(), pkb);
        assert_eq!(
            ska.dh_key(pkb, &pka).unwrap().0.raw_secret_bytes(),
            dh_key.0.raw_secret_bytes()
        );
    }

    /// Key generation function ([Vol 3] Part H, Section D.3).
    #[test]
    fn dh_key_f5() {
        let w = shared_secret(
            0xec0234a3_57c8ad05_341010a6_0a397d9b,
            0x99796b13_b4f866f1_868d34f3_73bfa698,
        );
        let n1 = Nonce(0xd5cb8454_d177733e_ffffb2ec_712baeab);
        let n2 = Nonce(0xa6e8e7cc_25a75f6e_216583f7_ff3dc4cf);
        let a1 = Address::new(AddrKind::PUBLIC, BdAddr::new([0xce, 0xbf, 0x37, 0x37, 0x12, 0x56]));
        let a2 = Address::new(AddrKind::PUBLIC, BdAddr::new([0xc1, 0xcf, 0x2d, 0x70, 0x13, 0xa7]));
        let (mk, ltk) = w.f5(n1, n2, a1, a2);
        assert_eq!(ltk.0, 0x69867911_69d7cd23_980522b5_94750a38);
        assert_eq!(u128::from(&mk.0), 0x2965f176_a1084a02_fd3f6a20_ce636e20);
    }

    #[inline]
    fn secret_key(hi: u128, lo: u128) -> SecretKey {
        SecretKey(p256::NonZeroScalar::from_repr(u256(hi, lo)).unwrap())
    }

    #[inline]
    fn shared_secret(hi: u128, lo: u128) -> DHKey {
        DHKey(ecdh::SharedSecret::from(u256::<p256::FieldBytes>(hi, lo)))
    }

    /// The local key and its negation (same X, y -> p - y) are refused as the peer key
    /// (CVE-2020-26558); a point off the curve is refused too.
    #[test]
    fn dh_key_refuses_reflected_negated_and_invalid() {
        use p256::elliptic_curve::sec1::{Coordinates, FromSec1Point, ToSec1Point};
        let ska = secret_key(
            0x3f49f6d4_a3c55f38_74c9b3e3_d2103f50,
            0x4aff607b_eb40b799_5899b8a6_cd3c1abd,
        );
        let skb = secret_key(
            0x55188b3d_32f6bb9a_900afcfb_eed4e72a,
            0x59cb9ac2_f19d7cfb_6b4fdd49_f47fc5fd,
        );
        let (pka, pkb) = (ska.public_key(), skb.public_key());
        assert!(ska.dh_key(pkb, &pka).is_some());
        assert!(skb.dh_key(pkb, &pkb).is_none());

        let enc = p256::Sec1Point::from_affine_coordinates(&pkb.x.0 .0.into(), &pkb.y.0.into(), false);
        let point = p256::AffinePoint::from_sec1_point(&enc).unwrap();
        let neg = (-point).to_sec1_point(false);
        let Coordinates::Uncompressed { x, y } = neg.coordinates() else {
            panic!("uncompressed point expected");
        };
        let negated = PublicKey {
            x: PublicKeyX(Coord(*x.as_ref())),
            y: Coord(*y.as_ref()),
        };
        assert_eq!(negated.x, pkb.x);
        assert_ne!(negated.y, pkb.y);
        assert!(skb.dh_key(negated, &pkb).is_none());
        // The negated key of another party is a valid peer key.
        assert!(ska.dh_key(negated, &pka).is_some());

        let mut off_curve = pkb;
        off_curve.y.0[31] ^= 1;
        assert!(ska.dh_key(off_curve, &pka).is_none());
    }

    /// The `rand_core` 0.6 -> 0.10 adapter forwards the wrapped generator's output unchanged, so
    /// a seeded key generation is reproducible and matches a scalar built from the same draw.
    #[test]
    fn keygen_through_adapter_is_deterministic() {
        use p256::elliptic_curve::rand_core::Rng;
        use rand_core::SeedableRng;
        let seed = [7u8; 32];

        let mut a = rand_chacha::ChaCha12Rng::from_seed(seed);
        let mut b = rand_chacha::ChaCha12Rng::from_seed(seed);
        let mut buf = [0u8; 40];
        Rng06(&mut a).fill_bytes(&mut buf);
        let mut expect = [0u8; 40];
        b.fill_bytes(&mut expect);
        assert_eq!(buf, expect);
        assert_eq!(Rng06(&mut a).next_u32(), b.next_u32());
        assert_eq!(Rng06(&mut a).next_u64(), b.next_u64());

        let k1 = SecretKey::new(&mut rand_chacha::ChaCha12Rng::from_seed(seed));
        let k2 = SecretKey::new(&mut rand_chacha::ChaCha12Rng::from_seed(seed));
        assert_eq!(k1.public_key(), k2.public_key());
        let k3 = SecretKey::new(&mut rand_chacha::ChaCha12Rng::from_seed([8u8; 32]));
        assert_ne!(k1.public_key(), k3.public_key());
    }

    /// Every case of the self-test table through the RustCrypto `SecretKey::dh_key`, the way the
    /// on-target self-test drives the cortex-m4 one: 65-byte peers as `04 || x || y`, anything
    /// else refused. The LESC path must refuse `ValidButBleRejects` (peer X equal to the local X,
    /// or the debug key) and every invalid point, and match the expected secret otherwise.
    #[test]
    fn p256_vectors_through_dh_key() {
        use super::p256_vectors::{Kind, CASES};
        let mut failed = std::vec::Vec::new();
        let mut rejects = 0;
        for c in CASES.iter() {
            let sk = Option::<p256::NonZeroScalar>::from(p256::NonZeroScalar::from_repr(c.sk.into()))
                .map(SecretKey)
                .expect("table secrets are in 1..n-1");
            let local = sk.public_key();
            let out = if c.peer.len() == 65 {
                let mut x = [0u8; 32];
                let mut y = [0u8; 32];
                x.copy_from_slice(&c.peer[1..33]);
                y.copy_from_slice(&c.peer[33..65]);
                let peer = PublicKey {
                    x: PublicKeyX(Coord(x)),
                    y: Coord(y),
                };
                sk.dh_key(peer, &local)
                    .map(|d| <[u8; 32]>::from(*d.0.raw_secret_bytes()))
            } else {
                None
            };
            let ok = match (c.kind, out) {
                (Kind::Valid, Some(s)) => s == c.shared,
                (Kind::ValidButBleRejects, None) => {
                    rejects += 1;
                    true
                }
                (Kind::Invalid, None) => true,
                (Kind::Either, None) => true,
                (Kind::Either, Some(s)) => s == c.shared,
                _ => false,
            };
            if !ok {
                failed.push(c.name);
            }
        }
        assert!(failed.is_empty(), "cases failed: {failed:?}");
        assert!(rejects > 0, "the table has LESC-refused cases");
    }

    #[test]
    fn testtest() {
        let skb = SecretKey::new(&mut OsRng::default());
        let pkb = skb.public_key();

        let ska = SecretKey::new(&mut OsRng::default());
        let pka = ska.public_key();

        let _dh_key = skb.dh_key(pka, &pkb).unwrap();
    }

    #[test]
    fn testtest2() {
        let bytes = [
            0x1eu8, 0x3b, 0x26, 0x40, 0x0e, 0xba, 0x72, 0x51, 0x81, 0xf9, 0x3d, 0x16, 0xb3, 0xc4, 0x11, 0x55, 0x3f,
            0xa8, 0x88, 0x47, 0x08, 0x1c, 0x4a, 0x42, 0x88, 0xbb, 0x68, 0x1d, 0x93, 0xe5, 0xab, 0xb3, 0x72, 0xfa, 0x93,
            0xb4, 0xa0, 0xfe, 0x3f, 0x83, 0x9c, 0x85, 0x5b, 0x5f, 0xb6, 0x30, 0x09, 0x85, 0x47, 0xfd, 0xa8, 0xfa, 0x11,
            0x71, 0xe4, 0x95, 0x17, 0x71, 0x98, 0x82, 0x8f, 0xf8, 0x79, 0x94,
        ];

        let skb = SecretKey::new(&mut OsRng::default());
        let pkb = skb.public_key();

        let pka = PublicKey::from_bytes(&bytes);

        let _dh_key = skb.dh_key(pka, &pkb).unwrap();
    }

    #[test]
    fn nonce() {
        // No fair dice rolls for us!
        assert_ne!(Nonce::new(&mut OsRng::default()), Nonce::new(&mut OsRng::default()));
    }

    /// Confirm value generation function ([Vol 3] Part H, Section D.2).
    #[test]
    fn nonce_f4() {
        let u = PublicKeyX::from_be_bytes(u256(
            0x20b003d2_f297be2c_5e2c83a7_e9f9a5b9,
            0xeff49111_acf4fddb_cc030148_0e359de6,
        ));
        let v = PublicKeyX::from_be_bytes(u256(
            0x55188b3d_32f6bb9a_900afcfb_eed4e72a,
            0x59cb9ac2_f19d7cfb_6b4fdd49_f47fc5fd,
        ));
        let x = Nonce(0xd5cb8454_d177733e_ffffb2ec_712baeab);
        assert_eq!(x.f4(&u, &v, 0).0, 0xf2c916f1_07a9bd1c_f1eda1be_a974872d);
    }

    /// Numeric comparison generation function ([Vol 3] Part H, Section D.5).
    #[allow(clippy::unreadable_literal)]
    #[test]
    fn nonce_g2() {
        let u = PublicKeyX::from_be_bytes(u256(
            0x20b003d2_f297be2c_5e2c83a7_e9f9a5b9,
            0xeff49111_acf4fddb_cc030148_0e359de6,
        ));
        let v = PublicKeyX::from_be_bytes(u256(
            0x55188b3d_32f6bb9a_900afcfb_eed4e72a,
            0x59cb9ac2_f19d7cfb_6b4fdd49_f47fc5fd,
        ));
        let x = Nonce(0xd5cb8454_d177733e_ffffb2ec_712baeab);
        let y = Nonce(0xa6e8e7cc_25a75f6e_216583f7_ff3dc4cf);
        assert_eq!(x.g2(&u, &v, &y), NumCompare(0x2f9ed5ba % 1_000_000));
    }

    /// Check value generation function ([Vol 3] Part H, Section D.4).
    #[test]
    fn mac_key_f6() {
        let k = MacKey(Key::new(0x2965f176_a1084a02_fd3f6a20_ce636e20));
        let n1 = Nonce(0xd5cb8454_d177733e_ffffb2ec_712baeab);
        let n2 = Nonce(0xa6e8e7cc_25a75f6e_216583f7_ff3dc4cf);
        let r = 0x12a3343b_b453bb54_08da42d2_0c2d0fc8;
        let io_cap = IoCap([0x01, 0x01, 0x02]);
        let a1 = Address::new(AddrKind::PUBLIC, BdAddr::new([0xce, 0xbf, 0x37, 0x37, 0x12, 0x56]));
        let a2 = Address::new(AddrKind::PUBLIC, BdAddr::new([0xc1, 0xcf, 0x2d, 0x70, 0x13, 0xa7]));
        let c = k.f6(n1, n2, r, io_cap, a1, a2);
        assert_eq!(c.0, 0xe3c47398_9cd0e8c5_d26c0b09_da958f61);
    }

    #[test]
    fn nonce_f4_test() {
        let ra = [
            0x11u8, 0x3a, 0x7a, 0x69, 0x11, 0xcd, 0x44, 0x15, 0x52, 0xf7, 0x47, 0xe8, 0x26, 0x67, 0x72, 0xca,
        ];

        let rb = [
            0xa5u8, 0x9e, 0x9a, 0x32, 0xc0, 0x97, 0x1c, 0xf7, 0x72, 0x1c, 0x29, 0xa7, 0x8c, 0x1e, 0xfd, 0x18,
        ];

        let pkb = [
            0xd, 0x80, 0x33, 0x93, 0xad, 0x1f, 0x7e, 0x9a, 0x30, 0xc9, 0x6e, 0x1, 0x78, 0xf3, 0x43, 0x14, 0xa0, 0x57,
            0xae, 0xa5, 0xa8, 0xee, 0x75, 0x51, 0x3f, 0xaa, 0xb1, 0x80, 0x75, 0xc7, 0x14, 0x50, 0x73, 0x9a, 0x98, 0x95,
            0x36, 0x2e, 0xe6, 0x81, 0x5f, 0xbf, 0x16, 0xa2, 0x8c, 0xf6, 0x9d, 0xdc, 0x1f, 0xb8, 0x84, 0x8c, 0x7d, 0x37,
            0x36, 0xe4, 0x36, 0x3c, 0xb3, 0xe8, 0xfe, 0x4a, 0x73, 0xc6,
        ];

        let pka = [
            0x97, 0x20, 0x0f, 0xfe, 0xf0, 0xec, 0xdd, 0x11, 0xda, 0xa8, 0xa8, 0x07, 0x3e, 0xd7, 0xc6, 0xf2, 0x68, 0x5d,
            0xc2, 0x58, 0x71, 0x1e, 0x34, 0x4f, 0xa1, 0xc4, 0x44, 0xa9, 0x7c, 0x71, 0xee, 0x54, 0x0d, 0xad, 0xb7, 0x69,
            0x89, 0x9d, 0x4f, 0x83, 0x37, 0xcd, 0x43, 0xd3, 0x9f, 0x05, 0x13, 0x99, 0x6f, 0xbc, 0x1a, 0x89, 0xed, 0xb4,
            0x7f, 0x80, 0x98, 0xcf, 0xad, 0x7c, 0x4c, 0x57, 0xbf, 0xe1,
        ];

        let mut pkb_x = [0u8; 32];
        pkb_x.copy_from_slice(&pkb[..32]);
        pkb_x.reverse();
        let mut pka_x = [0u8; 32];
        pka_x.copy_from_slice(&pka[..32]);
        pka_x.reverse();

        let pkbx = PublicKeyX::from_be_bytes(pkb_x);
        let pkax = PublicKeyX::from_be_bytes(pka_x);
        extern crate std;

        let x = Nonce(u128::from_le_bytes(ra));
        let y = Nonce(u128::from_le_bytes(rb));

        assert_eq!(x.g2(&pkax, &pkbx, &y).0, 991180);
    }

    #[test]
    pub fn irk_test() {
        let irk = IdentityResolvingKey::new(0xec0234a3_57c8ad05_341010a6_0a397d9b).unwrap();
        let prand = [0x70, 0x81, 0x94];

        let hash = irk.ah(prand);
        assert_eq!(hash, [0x0d, 0xfb, 0xaa]);
    }

    #[test]
    pub fn rpa_test() {
        let irk = IdentityResolvingKey::new(0x8b3958c158ed64467bd27bc90d3cf54d).unwrap();
        let address = BdAddr::new([0x92, 0xF2, 0x8F, 0x84, 0x72, 0x4F]);
        let re = irk.resolve_address(&address);
        assert_eq!(re, true);
    }

    /// LE Legacy Pairing c1 test vector ([Vol 3] Part H, Appendix D.1).
    /// preq/pres in wire order (command code at index 0).
    #[cfg(feature = "legacy-pairing")]
    #[allow(clippy::unreadable_literal)]
    #[test]
    fn legacy_c1() {
        let k: u128 = 0;
        let r: u128 = 0x5783D52156AD6F0E6388274EC6702EE0;
        // Wire order: [Code, IO, OOB, Auth, MaxKey, InitDist, RespDist]
        let preq: [u8; 7] = [0x01, 0x01, 0x00, 0x00, 0x10, 0x07, 0x07];
        let pres: [u8; 7] = [0x02, 0x03, 0x00, 0x00, 0x08, 0x00, 0x05];
        let iat: u8 = 0x01;
        let rat: u8 = 0x00;
        let ia: [u8; 6] = [0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6];
        let ra: [u8; 6] = [0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6];

        let result = c1(k, r, &preq, &pres, iat, &ia, rat, &ra);
        assert_eq!(result, 0x1E1E3FEF878988EAD2A74DC5BEF13B86);
    }

    /// LE Legacy Pairing s1 test vector ([Vol 3] Part H, Appendix D.2).
    #[cfg(feature = "legacy-pairing")]
    #[allow(clippy::unreadable_literal)]
    #[test]
    fn legacy_s1() {
        let k: u128 = 0;
        let r1: u128 = 0x000F0E0D0C0B0A091122334455667788;
        let r2: u128 = 0x010203040506070899AABBCCDDEEFF00;

        let result = s1(k, r1, r2);
        assert_eq!(result, 0x9a1fe1f0e8b0f49b5b4216ae796da062);
    }

    /// Diversifying function d1 ([Vol 3] Part H, Section B.2.1).
    /// Spec example: d=0x1234, r=0xABCD => d' = 0x000000000000000000000000ABCD1234.
    #[allow(clippy::unreadable_literal)]
    #[test]
    fn diversify_d1() {
        let k: u128 = 0x000102030405060708090a0b0c0d0e0f;
        let d: u16 = 0x1234;
        let r: u16 = 0xABCD;
        assert_eq!(d1(k, d, r), 0xb66854fa3dd35aadf83a6c59e22b52fd);
    }
}
