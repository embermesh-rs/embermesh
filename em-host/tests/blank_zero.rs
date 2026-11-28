//! Every `blank()` role must be all-zero bytes so firmware can place it in `.bss` (P4-DESIGN
//! section 3, the zero rules), and its size is reported.
//!
//! The check reads the bytes of a `static` initialised by the `const fn blank`. Reading bytes of
//! a value needs `unsafe`, which the libraries forbid; it is confined to this test file.
//! Padding bytes of a static are emitted as zero by the compiler, so they read as zero here.
//! Run `cargo test -p em-host --test blank_zero -- --nocapture` to see the sizes.

use embermesh::role::Driver;
use embermesh::roles::companion::CompanionRole;
use embermesh::roles::repeater::RepeaterRole;
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::{Radio, RxMeta, TxOutcome, TxStartError};

/// A zero-sized radio, as `PortRadio` is in the firmware.
struct ZstRadio;

impl Radio for ZstRadio {
    fn recv_raw(&mut self, _buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        None
    }
    fn est_airtime_ms(&self, _len: usize) -> u32 {
        0
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        0.0
    }
    fn start_send_raw(&mut self, _frame: &[u8]) -> Result<(), TxStartError> {
        Err(TxStartError::NotReady)
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        None
    }
    fn is_tx_active(&self) -> bool {
        false
    }
    fn on_send_finished(&mut self) {}
    fn is_in_recv_mode(&self) -> bool {
        false
    }
    fn is_receiving(&mut self) -> bool {
        false
    }
}

/// Lets a static hold a role that is not `Sync`; nothing ever mutates or shares it.
struct Holder<T>(T);

// SAFETY: the statics below are only read, as raw bytes, by one test each; no `&T` is shared.
unsafe impl<T> Sync for Holder<T> {}

static COMPANION: Holder<Driver<CompanionRole<ZstRadio>>> =
    Holder(Driver::new(CompanionRole::blank(ZstRadio)));
static REPEATER: Holder<Driver<RepeaterRole<ZstRadio>>> =
    Holder(Driver::new(RepeaterRole::blank(ZstRadio)));

/// Offsets of the non-zero bytes of `*v`.
fn nonzero_offsets<T>(v: &'static Holder<T>) -> Vec<usize> {
    let p = (&raw const v.0).cast::<u8>();
    (0..size_of::<T>())
        // SAFETY: `p..p+size_of::<T>()` is inside the static `v`, which lives for 'static. Padding
        // bytes of a static are zero in the emitted image, so no uninitialised byte is observed.
        .filter(|&i| unsafe { p.add(i).read_volatile() } != 0)
        .collect()
}

#[test]
fn companion_blank_is_all_zero() {
    let bad = nonzero_offsets(&COMPANION);
    println!(
        "size_of CompanionRole<ZstRadio> = {} bytes; Driver<CompanionRole<ZstRadio>> = {} bytes",
        size_of::<CompanionRole<ZstRadio>>(),
        size_of::<Driver<CompanionRole<ZstRadio>>>()
    );
    assert!(
        bad.is_empty(),
        "companion blank has {} non-zero bytes, first offsets {:?}",
        bad.len(),
        &bad[..bad.len().min(16)]
    );
}

#[test]
fn repeater_blank_is_all_zero() {
    let bad = nonzero_offsets(&REPEATER);
    println!(
        "size_of RepeaterRole<ZstRadio> = {} bytes; Driver<RepeaterRole<ZstRadio>> = {} bytes",
        size_of::<RepeaterRole<ZstRadio>>(),
        size_of::<Driver<RepeaterRole<ZstRadio>>>()
    );
    assert!(
        bad.is_empty(),
        "repeater blank has {} non-zero bytes, first offsets {:?}",
        bad.len(),
        &bad[..bad.len().min(16)]
    );
}

static NOT_ZERO: Holder<(u32, u8)> = Holder((1, 0));

/// The detector itself works: it sees the one set byte.
#[test]
fn detector_sees_a_non_zero_byte() {
    assert_eq!(nonzero_offsets(&NOT_ZERO).len(), 1);
}
