//! Every `blank()` role must be all-zero bytes so firmware can place it in `.bss`, and its size is reported.
//!
//! The check reads the bytes of a `static` initialised by the `const fn blank`. Reading bytes of
//! a value needs `unsafe`, which the libraries forbid; it is confined to this test file.
//! Padding bytes of a static are emitted as zero by the compiler, so they read as zero here.
//! Run `cargo test -p em-host --test blank_zero -- --nocapture` to see the sizes.

use em_app::bridge::{EspNowPort, Rs232Port};
use embermesh::bridge::Bridge;
use embermesh::role::Driver;
use embermesh::roles::companion::CompanionRole;
use embermesh::roles::observer::ObserverRole;
use embermesh::roles::repeater::RepeaterRole;
use embermesh::uplink::addon::{NoUplink, Profile, UplinkAddon};
use embermesh::uplink::{
    BrokerCfg, LinkState, Reconnect, SlotState, TopicKind, UplinkCommon, UplinkNews, UplinkPort,
};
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

/// A zero-sized uplink port, as `StaticUplink` is in the firmware.
struct ZstPort;

impl UplinkPort for ZstPort {
    fn configure(&mut self, _: &UplinkCommon, _: &[BrokerCfg], _: Reconnect) {}
    fn set_ca(&mut self, _: &[u8]) {}
    fn publish(&mut self, _: u8, _: TopicKind, _: &[u8]) -> bool {
        true
    }
    fn post_token(&mut self, _: usize, _: Option<&[u8]>) {}
    fn link(&self) -> LinkState {
        LinkState::default()
    }
    fn slot_state(&self, _: usize) -> SlotState {
        SlotState::Disabled
    }
    fn take_news(&mut self) -> UplinkNews {
        UplinkNews::default()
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
/// The `*-uplink` repeater of the ESP32-S3 images: the same role with the uplink add-on.
static REPEATER_UPLINK: Holder<Driver<RepeaterRole<ZstRadio, UplinkAddon<ZstPort>>>> =
    Holder(Driver::new(RepeaterRole::with_uplink(
        ZstRadio,
        UplinkAddon::blank(ZstPort, Profile::Node),
    )));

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

#[test]
fn repeater_with_uplink_blank_is_all_zero() {
    let bad = nonzero_offsets(&REPEATER_UPLINK);
    println!(
        "size_of RepeaterRole<ZstRadio, UplinkAddon<ZstPort>> = {} bytes; Driver = {} bytes",
        size_of::<RepeaterRole<ZstRadio, UplinkAddon<ZstPort>>>(),
        size_of::<Driver<RepeaterRole<ZstRadio, UplinkAddon<ZstPort>>>>()
    );
    assert!(
        bad.is_empty(),
        "repeater-uplink blank has {} non-zero bytes, first offsets {:?}",
        bad.len(),
        &bad[..bad.len().min(16)]
    );
}

/// The `repeater-bridge-*` images: the repeater with a bridge over the firmware's zero-sized
/// ports.
static REPEATER_RS232: Holder<Driver<RepeaterRole<ZstRadio, NoUplink, Bridge<Rs232Port>>>> = Holder(
    Driver::new(RepeaterRole::with_bridge(ZstRadio, Bridge::new(Rs232Port))),
);
static REPEATER_ESPNOW: Holder<Driver<RepeaterRole<ZstRadio, NoUplink, Bridge<EspNowPort>>>> =
    Holder(Driver::new(RepeaterRole::with_bridge(
        ZstRadio,
        Bridge::new(EspNowPort),
    )));

#[test]
fn repeater_with_bridge_blank_is_all_zero() {
    println!(
        "size_of RepeaterRole<ZstRadio, NoUplink, Bridge<Rs232Port>> = {} bytes (+{} for the bridge)",
        size_of::<RepeaterRole<ZstRadio, NoUplink, Bridge<Rs232Port>>>(),
        size_of::<RepeaterRole<ZstRadio, NoUplink, Bridge<Rs232Port>>>()
            - size_of::<RepeaterRole<ZstRadio>>()
    );
    for (name, bad) in [
        ("rs232", nonzero_offsets(&REPEATER_RS232)),
        ("espnow", nonzero_offsets(&REPEATER_ESPNOW)),
    ] {
        assert!(
            bad.is_empty(),
            "repeater-bridge-{name} blank has {} non-zero bytes, first offsets {:?}",
            bad.len(),
            &bad[..bad.len().min(16)]
        );
    }
}

static OBSERVER: Holder<Driver<ObserverRole<ZstRadio, ZstPort>>> =
    Holder(Driver::new(ObserverRole::blank(ZstRadio, ZstPort)));

#[test]
fn observer_blank_is_all_zero() {
    let bad = nonzero_offsets(&OBSERVER);
    println!(
        "size_of ObserverRole<ZstRadio, ZstPort> = {} bytes",
        size_of::<ObserverRole<ZstRadio, ZstPort>>()
    );
    assert!(
        bad.is_empty(),
        "observer blank has {} non-zero bytes, first offsets {:?}",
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
