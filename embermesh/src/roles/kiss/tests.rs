//! KISS modem tests: the state machine over test doubles, the identity boot, and a replay of the
//! oracle's `kiss_session` vectors (`ember-meshcore/vectors/framing.json`).

use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::string::String;
use std::vec::Vec;
use std::{format, vec};

use meshcore::consts::{CIPHER_MAC_SIZE, MAX_TRANS_UNIT};
use meshcore::crypto::{encrypt_then_mac, sha256_into};
use meshcore::identity::LocalIdentity;
use meshcore::kiss::*;
use meshcore::radio::{Radio, RadioStats, RxMeta, TxOutcome, TxStartError};
use meshcore::rng::{CryptoRng, Rng};
use serde_json::{Value, json};

use super::modem::{MAX_READS_PER_PASS, READ_CHUNK};
use super::*;
use crate::cli::CliCaps;
use crate::link::Console;
use crate::prefs::{BuildDefaults, RadioKind};
use crate::radio_ctl::RadioCtl;
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{FakeBoard, QueueRadio, RecordingRadioCtl, Rig, XorShiftRng};

// ---------------------------------------------------------------------------------------------
// Doubles
// ---------------------------------------------------------------------------------------------

/// A host port: bytes the host sent, bytes the modem wrote, and the room it has.
struct Host {
    input: VecDeque<u8>,
    out: Vec<u8>,
    room: usize,
    /// Writes use up `room` (a real port); the oracle's `availableForWrite()` is constant.
    consume: bool,
}

impl Host {
    fn new() -> Self {
        Self {
            input: VecDeque::new(),
            out: Vec::new(),
            room: 1 << 20,
            consume: true,
        }
    }
}

impl Console for Host {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        for slot in buf.iter_mut() {
            let Some(b) = self.input.pop_front() else {
                break;
            };
            *slot = b;
            n += 1;
        }
        n
    }
    fn write(&mut self, data: &[u8]) {
        assert!(data.len() <= self.room, "wrote more than write_room");
        if self.consume {
            self.room -= data.len();
        }
        self.out.extend_from_slice(data);
    }
    fn write_room(&self) -> usize {
        self.room
    }
}

/// A [`Rng`] that replays fixed bytes, then zeros.
struct SeqRng {
    bytes: Vec<u8>,
    pos: usize,
}

impl Rng for SeqRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for d in dest {
            *d = self.bytes.get(self.pos).copied().unwrap_or(0);
            self.pos += 1;
        }
    }
}

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

fn identity() -> LocalIdentity {
    LocalIdentity::from_seed(&[0x4b; 32])
}

fn frame(ty: u8, data: &[u8]) -> Vec<u8> {
    let mut out = [0u8; KISS_MAX_ENCODED_FRAME_SIZE];
    let n = encode(ty, data, &mut out);
    out[..n].to_vec()
}

fn hw(sub: u8, data: &[u8]) -> Vec<u8> {
    frame(CMD_SETHARDWARE, &[&[sub][..], data].concat())
}

/// Decodes everything the modem wrote into `(type, data)` frames.
fn decode(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut d = KissDecoder::new();
    bytes
        .iter()
        .filter_map(|&b| d.push(b).map(|f| (f.type_byte, f.data.to_vec())))
        .collect()
}

/// A modem over test doubles.
struct Fix<R: Radio> {
    modem: KissModem,
    radio: R,
    host: Host,
    ctl: RecordingRadioCtl,
    board: FakeBoard,
    rng: SeqRng,
    id: LocalIdentity,
    prefs: NodePrefs,
    now: u32,
}

impl<R: Radio> Fix<R> {
    fn with_radio(radio: R) -> Self {
        let mut modem = KissModem::new();
        modem.init_defaults(500.0, RadioKind::Sx126x);
        Self {
            modem,
            radio,
            host: Host::new(),
            ctl: RecordingRadioCtl::default(),
            board: FakeBoard::default(),
            rng: SeqRng {
                bytes: Vec::new(),
                pos: 0,
            },
            id: identity(),
            prefs: NodePrefs::new(&BuildDefaults::default()),
            now: 0,
        }
    }

    fn io(&mut self) -> (&mut KissModem, KissIo<'_, R>) {
        (
            &mut self.modem,
            KissIo {
                radio: &mut self.radio,
                host: &mut self.host,
                ctl: &mut self.ctl,
                board: &mut self.board,
                rng: &mut self.rng,
                id: &self.id,
                prefs: &mut self.prefs,
                now_ms: self.now,
            },
        )
    }

    fn service(&mut self) {
        let (m, mut io) = self.io();
        m.service(&mut io);
    }

    fn send(&mut self, bytes: &[u8]) {
        self.host.input.extend(bytes);
    }

    /// Feeds `bytes`, runs one pass and returns the decoded output.
    fn run(&mut self, bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
        self.send(bytes);
        self.service();
        decode(&core::mem::take(&mut self.host.out))
    }

    /// One SetHardware request and the frames it produced.
    fn ask(&mut self, sub: u8, data: &[u8]) -> Vec<(u8, Vec<u8>)> {
        self.run(&hw(sub, data))
    }

    /// The reply data of a SetHardware request that must have produced exactly one reply.
    fn reply(&mut self, sub: u8, data: &[u8]) -> (u8, Vec<u8>) {
        let mut v = self.ask(sub, data);
        assert_eq!(v.len(), 1, "{v:?}");
        let (ty, mut d) = v.remove(0);
        assert_eq!(ty, CMD_SETHARDWARE);
        let code = d.remove(0);
        (code, d)
    }

    fn expect_err(&mut self, sub: u8, data: &[u8], code: u8) {
        assert_eq!(
            self.reply(sub, data),
            (HW_RESP_ERROR, vec![code]),
            "sub {sub:#x} data {data:02x?}"
        );
    }
}

type QFix = Fix<QueueRadio<8>>;

fn fix() -> QFix {
    Fix::with_radio(QueueRadio::new())
}

// ---------------------------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------------------------

#[test]
fn all_zero_state_is_valid_and_defaults_apply() {
    let m = KissModem::new();
    assert!(!m.host_output_backed_up());
    assert!(!m.is_actually_transmitting());
    let r = KissRole::blank(QueueRadio::<1>::new());
    assert_eq!(r.identity().pub_key, [0; 32]);
}

#[test]
fn ping_and_split_frames() {
    let mut f = fix();
    let req = hw(HW_CMD_PING, &[]);
    assert!(f.run(&req[..2]).is_empty(), "partial frame waits");
    assert_eq!(
        f.run(&req[2..]),
        [(CMD_SETHARDWARE, vec![hw_resp(HW_CMD_PING)])]
    );
}

#[test]
fn escapes_in_both_directions() {
    let mut f = fix();
    // HASH of [FEND, FESC] (escaped on the wire) answers a SHA-256 whose own bytes are escaped
    // where needed.
    let (code, d) = f.reply(HW_CMD_HASH, &[FEND, FESC]);
    assert_eq!(code, hw_resp(HW_CMD_HASH));
    let mut want = [0u8; 32];
    sha256_into(&mut want, &[&[FEND, FESC]]);
    assert_eq!(d, want);
}

#[test]
fn bad_escape_byte_is_dropped() {
    let mut f = fix();
    // FESC followed by 0x42 drops the 0x42; the frame is HASH over [1].
    let wire = [FEND, CMD_SETHARDWARE, HW_CMD_HASH, FESC, 0x42, 1, FEND];
    let v = f.run(&wire);
    let mut want = [0u8; 32];
    sha256_into(&mut want, &[&[1]]);
    assert_eq!(
        v,
        [(
            CMD_SETHARDWARE,
            [&[hw_resp(HW_CMD_HASH)][..], &want].concat()
        )]
    );
}

#[test]
fn oversize_frame_resets_the_decoder_and_recovers() {
    let mut f = fix();
    let mut big = vec![FEND, CMD_SETHARDWARE, HW_CMD_HASH];
    big.extend(std::iter::repeat_n(0x55, KISS_MAX_FRAME_SIZE + 5));
    big.push(FEND);
    assert!(f.run(&big).is_empty());
    // The closing FEND of the oversize frame restarts decoding: the next frame works.
    assert_eq!(f.ask(HW_CMD_PING, &[]).len(), 1);
}

#[test]
fn frame_of_exactly_the_maximum_size_is_accepted() {
    let mut f = fix();
    // 512 bytes with the type byte and the sub-command: 510 bytes of data.
    let v = f.ask(HW_CMD_HASH, &[0x55; KISS_MAX_FRAME_SIZE - 2]);
    assert_eq!(v.len(), 1);
}

#[test]
fn other_ports_return_and_unknown_commands_are_ignored() {
    let mut f = fix();
    assert!(f.run(&frame(0x16, &[HW_CMD_PING])).is_empty(), "port 1");
    assert!(f.run(&frame(CMD_RETURN, &[1])).is_empty());
    assert!(f.run(&frame(0x07, &[1])).is_empty(), "unknown cmd 7");
    assert!(f.run(&[FEND, FEND, FEND]).is_empty());
    assert!(f.run(&[1, 2, 3]).is_empty(), "bytes before a FEND");
}

#[test]
fn csma_parameters_are_one_byte_each_and_short_frames_ignored() {
    let mut f = fix();
    f.run(&frame(CMD_TXDELAY, &[1]));
    f.run(&frame(CMD_PERSISTENCE, &[2]));
    f.run(&frame(CMD_SLOTTIME, &[3]));
    f.run(&frame(CMD_TXTAIL, &[4]));
    f.run(&frame(CMD_FULLDUPLEX, &[1]));
    assert_eq!(f.modem.params(), (1, 2, 3, 4, 1));
    f.run(&frame(CMD_TXDELAY, &[]));
    assert_eq!(
        f.modem.params().0,
        1,
        "an empty parameter frame changes nothing"
    );
    let g = fix();
    assert_eq!(
        g.modem.params(),
        (DEFAULT_TXDELAY, DEFAULT_PERSISTENCE, DEFAULT_SLOTTIME, 0, 0)
    );
}

// ---------------------------------------------------------------------------------------------
// Hardware commands
// ---------------------------------------------------------------------------------------------

#[test]
fn identity_version_ping_and_device_name() {
    let mut f = fix();
    let id = f.id.identity().pub_key;
    assert_eq!(
        f.reply(HW_CMD_GET_IDENTITY, &[]),
        (hw_resp(HW_CMD_GET_IDENTITY), id.to_vec())
    );
    assert_eq!(
        f.reply(HW_CMD_GET_VERSION, &[]),
        (hw_resp(HW_CMD_GET_VERSION), vec![KISS_FIRMWARE_VERSION, 0])
    );
    assert_eq!(f.reply(HW_CMD_PING, &[]), (hw_resp(HW_CMD_PING), vec![]));
    assert_eq!(
        f.reply(HW_CMD_GET_DEVICE_NAME, &[]),
        (
            hw_resp(HW_CMD_GET_DEVICE_NAME),
            b"Seeed Xiao nRF52840".to_vec()
        )
    );
}

#[test]
fn get_random_bounds_and_source() {
    let mut f = fix();
    f.rng.bytes = (1..=64).collect();
    f.expect_err(HW_CMD_GET_RANDOM, &[], HW_ERR_INVALID_LENGTH);
    f.expect_err(HW_CMD_GET_RANDOM, &[0], HW_ERR_INVALID_PARAM);
    f.expect_err(HW_CMD_GET_RANDOM, &[65], HW_ERR_INVALID_PARAM);
    assert_eq!(
        f.reply(HW_CMD_GET_RANDOM, &[4]),
        (hw_resp(HW_CMD_GET_RANDOM), vec![1, 2, 3, 4])
    );
    let (_, d) = f.reply(HW_CMD_GET_RANDOM, &[64]);
    assert_eq!(d.len(), 64);
}

#[test]
fn sign_refuses_the_reserved_prefix() {
    let mut f = fix();
    for msg in [&b"embermesh-fleet/"[..], b"embermesh-fleet/change 1"] {
        f.expect_err(HW_CMD_SIGN_DATA, msg, HW_ERR_INVALID_PARAM);
    }
    for msg in [
        &b"embermesh-fleet"[..],
        b"xembermesh-fleet/",
        b"EMBERMESH-FLEET/data",
        b"normal data",
    ] {
        let (code, sig) = f.reply(HW_CMD_SIGN_DATA, msg);
        assert_eq!(code, hw_resp(HW_CMD_SIGN_DATA), "{msg:?}");
        assert_eq!(sig, f.id.sign(msg));
    }
}

#[test]
fn sign_and_verify() {
    let mut f = fix();
    f.expect_err(HW_CMD_SIGN_DATA, &[], HW_ERR_INVALID_LENGTH);
    let msg = b"sign me \xc0\xdb";
    let (code, sig) = f.reply(HW_CMD_SIGN_DATA, msg);
    assert_eq!(code, hw_resp(HW_CMD_SIGN_DATA));
    assert_eq!(sig, f.id.sign(msg));

    let key = f.id.identity().pub_key;
    let req = [&key[..], &sig, msg].concat();
    assert_eq!(
        f.reply(HW_CMD_VERIFY_SIGNATURE, &req),
        (hw_resp(HW_CMD_VERIFY_SIGNATURE), vec![1])
    );
    let mut bad = req.clone();
    bad[40] ^= 1;
    assert_eq!(
        f.reply(HW_CMD_VERIFY_SIGNATURE, &bad),
        (hw_resp(HW_CMD_VERIFY_SIGNATURE), vec![0])
    );
    // Not a curve point as the key: false, not an error.
    let mut off = req.clone();
    off[..32].fill(0xFF);
    assert_eq!(
        f.reply(HW_CMD_VERIFY_SIGNATURE, &off),
        (hw_resp(HW_CMD_VERIFY_SIGNATURE), vec![0])
    );
    // Too short: no message byte.
    f.expect_err(HW_CMD_VERIFY_SIGNATURE, &req[..96], HW_ERR_INVALID_LENGTH);
}

#[test]
fn encrypt_and_decrypt() {
    let mut f = fix();
    let key = [0x7d; 32];
    f.expect_err(HW_CMD_ENCRYPT_DATA, &key, HW_ERR_INVALID_LENGTH);
    // At most a packet payload (184 bytes) of plaintext, as ZephCore 1.18.3.
    let (code, _) = f.reply(HW_CMD_ENCRYPT_DATA, &[&key[..], &[7u8; 184][..]].concat());
    assert_eq!(code, hw_resp(HW_CMD_ENCRYPT_DATA));
    f.expect_err(
        HW_CMD_ENCRYPT_DATA,
        &[&key[..], &[7u8; 185][..]].concat(),
        HW_ERR_ENCRYPT_FAILED,
    );
    let (code, ct) = f.reply(
        HW_CMD_ENCRYPT_DATA,
        &[&key[..], b"hello kiss \xc0"].concat(),
    );
    assert_eq!(code, hw_resp(HW_CMD_ENCRYPT_DATA));
    let mut want = [0u8; 64];
    let n = encrypt_then_mac(&key, &mut want, b"hello kiss \xc0");
    assert_eq!(ct, want[..n]);

    let (code, pt) = f.reply(HW_CMD_DECRYPT_DATA, &[&key[..], &ct].concat());
    assert_eq!(code, hw_resp(HW_CMD_DECRYPT_DATA));
    assert_eq!(&pt[..12], b"hello kiss \xc0");
    assert!(pt[12..].iter().all(|&b| b == 0), "zero padding");

    let mut bad = ct.clone();
    bad[0] ^= 1;
    f.expect_err(
        HW_CMD_DECRYPT_DATA,
        &[&key[..], &bad].concat(),
        HW_ERR_MAC_FAILED,
    );
    // MAC plus one byte is the minimum length; a 1-byte ciphertext fails its MAC (and the block
    // size), not the length check.
    f.expect_err(
        HW_CMD_DECRYPT_DATA,
        &[&key[..], &[0u8; CIPHER_MAC_SIZE + 1]].concat(),
        HW_ERR_MAC_FAILED,
    );
    f.expect_err(
        HW_CMD_DECRYPT_DATA,
        &[&key[..], &[0u8; CIPHER_MAC_SIZE]].concat(),
        HW_ERR_INVALID_LENGTH,
    );
}

#[test]
fn key_exchange_matches_local_ecdh() {
    let mut f = fix();
    let peer = LocalIdentity::from_seed(&[9; 32]);
    let (code, secret) = f.reply(HW_CMD_KEY_EXCHANGE, &peer.identity().pub_key);
    assert_eq!(code, hw_resp(HW_CMD_KEY_EXCHANGE));
    let want = f.id.shared_secret(&peer.identity().pub_key).unwrap();
    assert_eq!(secret, want.as_bytes());
    // The peer derives the same secret.
    assert_eq!(
        peer.shared_secret(&f.id.identity().pub_key)
            .unwrap()
            .as_bytes(),
        want.as_bytes()
    );
    f.expect_err(HW_CMD_KEY_EXCHANGE, &[1; 31], HW_ERR_INVALID_LENGTH);
    // y = 1 is a small-order point: refused rather than answering a known secret.
    let mut small = [0u8; 32];
    small[0] = 1;
    f.expect_err(HW_CMD_KEY_EXCHANGE, &small, HW_ERR_INVALID_PARAM);
}

#[test]
fn hash_is_sha256() {
    let mut f = fix();
    f.expect_err(HW_CMD_HASH, &[], HW_ERR_INVALID_LENGTH);
    let (_, h) = f.reply(HW_CMD_HASH, b"abc");
    let mut want = [0u8; 32];
    sha256_into(&mut want, &[b"abc"]);
    assert_eq!(h, want);
}

fn radio_req(freq: u32, bw: u32, sf: u8, cr: u8) -> Vec<u8> {
    [&freq.to_le_bytes()[..], &bw.to_le_bytes(), &[sf, cr]].concat()
}

#[test]
fn set_get_radio_and_tx_power() {
    let mut f = fix();
    assert_eq!(
        f.reply(HW_CMD_GET_RADIO, &[]),
        (hw_resp(HW_CMD_GET_RADIO), vec![0; 10]),
        "zeros until set"
    );
    assert_eq!(
        f.reply(HW_CMD_GET_TX_POWER, &[]),
        (hw_resp(HW_CMD_GET_TX_POWER), vec![0])
    );

    let req = radio_req(869_618_000, 62_500, 8, 5);
    assert_eq!(f.reply(HW_CMD_SET_RADIO, &req), (HW_RESP_OK, vec![]));
    assert_eq!(
        f.reply(HW_CMD_GET_RADIO, &[]),
        (hw_resp(HW_CMD_GET_RADIO), req)
    );
    let cfg = f.ctl.modem_cfg.expect("radio configured");
    assert_eq!(
        (cfg.freq_mhz, cfg.bw_khz, cfg.sf, cfg.cr),
        (869_618_000_f32 / 1e6, 62.5, 8, 5)
    );
    assert_eq!(
        (f.prefs.freq, f.prefs.bw, f.prefs.sf, f.prefs.cr),
        (cfg.freq_mhz, 62.5, 8, 5)
    );

    assert_eq!(f.reply(HW_CMD_SET_TX_POWER, &[22]), (HW_RESP_OK, vec![]));
    assert_eq!(f.ctl.tx_dbm, Some(22));
    assert_eq!(f.prefs.tx_power_dbm, 22);
    // Clamped to 30 for the radio, the raw byte is what GET_TX_POWER reports.
    assert_eq!(f.reply(HW_CMD_SET_TX_POWER, &[200]), (HW_RESP_OK, vec![]));
    assert_eq!(f.prefs.tx_power_dbm, 30);
    assert_eq!(
        f.reply(HW_CMD_GET_TX_POWER, &[]),
        (hw_resp(HW_CMD_GET_TX_POWER), vec![200])
    );
    f.expect_err(HW_CMD_SET_TX_POWER, &[], HW_ERR_INVALID_LENGTH);
}

#[test]
fn set_radio_rejects_out_of_range_and_short_requests() {
    let mut f = fix();
    f.expect_err(HW_CMD_SET_RADIO, &[0; 9], HW_ERR_INVALID_LENGTH);
    let bad = [
        radio_req(149_000_000, 62_500, 8, 5),
        radio_req(2_501_000_000, 62_500, 8, 5),
        radio_req(869_618_000, 6_999, 8, 5),
        radio_req(869_618_000, 500_001, 8, 5),
        radio_req(869_618_000, 62_500, 4, 5),
        radio_req(869_618_000, 62_500, 13, 5),
        radio_req(869_618_000, 62_500, 8, 4),
        radio_req(869_618_000, 62_500, 8, 9),
        // In range but no LoRa bandwidth, and a wide one an SX126x does not have.
        radio_req(869_618_000, 100_000, 8, 5),
        radio_req(869_618_000, 42_000, 8, 5),
        radio_req(869_618_000, 203_000, 8, 5),
    ];
    for r in &bad {
        f.expect_err(HW_CMD_SET_RADIO, r, HW_ERR_INVALID_PARAM);
    }
    assert_eq!(f.ctl.modem_sets, 0, "nothing reached the radio");
    // Frequencies an SX126x lacks.
    for hz in [961_000_000, 1_000_000_000, 2_400_000_000] {
        f.expect_err(
            HW_CMD_SET_RADIO,
            &radio_req(hz, 62_500, 8, 5),
            HW_ERR_INVALID_PARAM,
        );
    }
    assert_eq!(f.ctl.modem_sets, 0, "nothing reached the radio");
    // The edges are accepted.
    for r in [
        radio_req(150_000_000, 7_000, 5, 5),
        radio_req(960_000_000, 500_000, 12, 8),
    ] {
        assert_eq!(f.reply(HW_CMD_SET_RADIO, &r), (HW_RESP_OK, vec![]));
    }
    // The wide bandwidths need an LR2021, not only a wider limit.
    f.modem.init_defaults(1000.0, RadioKind::Sx126x);
    f.expect_err(
        HW_CMD_SET_RADIO,
        &radio_req(2_400_000_000, 812_500, 8, 5),
        HW_ERR_INVALID_PARAM,
    );
    // A 1000 kHz bandwidth needs the LR2021 build limit.
    f.modem.init_defaults(1000.0, RadioKind::Lr2021);
    f.expect_err(
        HW_CMD_SET_RADIO,
        &radio_req(1_000_000_000, 62_500, 8, 5),
        HW_ERR_INVALID_PARAM,
    );
    assert_eq!(
        f.reply(HW_CMD_SET_RADIO, &radio_req(2_400_000_000, 812_500, 8, 5))
            .0,
        HW_RESP_OK
    );
}

/// A bandwidth the radio does not have (7.8 kHz on an LR1110) is refused before anything is
/// stored or sent to the radio, so transmit does not open on the previous setting.
#[test]
fn set_radio_refuses_a_bandwidth_the_radio_does_not_have() {
    let mut f = fix();
    f.modem.init_defaults(500.0, RadioKind::Lr1110);
    let gate = f.ctl.gate;
    let prefs = (f.prefs.freq, f.prefs.bw);
    f.expect_err(
        HW_CMD_SET_RADIO,
        &radio_req(869_618_000, 7_812, 8, 5),
        HW_ERR_INVALID_PARAM,
    );
    assert_eq!(f.ctl.modem_sets, 0);
    assert_eq!(f.ctl.gate, gate);
    assert_eq!((f.prefs.freq, f.prefs.bw), prefs);
    // The next one up is taken.
    assert_eq!(
        f.reply(HW_CMD_SET_RADIO, &radio_req(869_618_000, 10_417, 8, 5)),
        (HW_RESP_OK, vec![])
    );
}

#[test]
fn rssi_is_the_last_sample_or_no_callback() {
    let mut f = fix();
    f.expect_err(HW_CMD_GET_CURRENT_RSSI, &[], HW_ERR_NO_CALLBACK);
    // RecordingRadioCtl has no sample; use a ctl that has one.
    struct Rssi(Option<i16>);
    impl RadioCtl for Rssi {
        fn set_modem(&mut self, _: crate::effects::ModemConfig) {}
        fn set_tx_power(&mut self, _: i8) {}
        fn modem(&self) -> Option<(crate::effects::ModemConfig, i8)> {
            None
        }
        fn current_rssi(&mut self) -> Option<i16> {
            self.0
        }
    }
    for (sample, byte) in [(-97, 0x9f), (-300, 0x80), (40, 40), (0, 0)] {
        let mut ctl = Rssi(Some(sample));
        let mut host = Host::new();
        host.input.extend(hw(HW_CMD_GET_CURRENT_RSSI, &[]));
        let mut board = FakeBoard::default();
        let mut rng = SeqRng {
            bytes: vec![],
            pos: 0,
        };
        let mut prefs = NodePrefs::new(&BuildDefaults::default());
        let mut radio = QueueRadio::<1>::new();
        let id = identity();
        let mut m = KissModem::new();
        m.init_defaults(500.0, RadioKind::Sx126x);
        let mut io = KissIo {
            radio: &mut radio,
            host: &mut host,
            ctl: &mut ctl,
            board: &mut board,
            rng: &mut rng,
            id: &id,
            prefs: &mut prefs,
            now_ms: 0,
        };
        m.service(&mut io);
        assert_eq!(
            decode(&host.out),
            [(
                CMD_SETHARDWARE,
                vec![hw_resp(HW_CMD_GET_CURRENT_RSSI), byte]
            )]
        );
    }
}

#[test]
fn channel_busy_airtime_noise_floor_stats() {
    let mut f = fix();
    assert_eq!(
        f.reply(HW_CMD_IS_CHANNEL_BUSY, &[]),
        (hw_resp(HW_CMD_IS_CHANNEL_BUSY), vec![0])
    );
    f.expect_err(HW_CMD_GET_AIRTIME, &[], HW_ERR_INVALID_LENGTH);
    assert_eq!(
        f.reply(HW_CMD_GET_AIRTIME, &[20]),
        (hw_resp(HW_CMD_GET_AIRTIME), 50u32.to_le_bytes().to_vec())
    );
    assert_eq!(
        f.reply(HW_CMD_GET_NOISE_FLOOR, &[]),
        (hw_resp(HW_CMD_GET_NOISE_FLOOR), vec![0, 0])
    );
    assert_eq!(
        f.reply(HW_CMD_GET_STATS, &[]),
        (hw_resp(HW_CMD_GET_STATS), vec![0; 12])
    );
}

#[test]
fn battery_temperature_and_sensors() {
    let mut f = fix();
    f.board.battery_mv = Some(3987);
    assert_eq!(
        f.reply(HW_CMD_GET_BATTERY, &[]),
        (hw_resp(HW_CMD_GET_BATTERY), 3987u16.to_le_bytes().to_vec())
    );
    f.board.battery_mv = None;
    assert_eq!(
        f.reply(HW_CMD_GET_BATTERY, &[]),
        (hw_resp(HW_CMD_GET_BATTERY), vec![0, 0])
    );

    f.board.temperature_c = Some(23.45);
    assert_eq!(
        f.reply(HW_CMD_GET_MCU_TEMP, &[]),
        (hw_resp(HW_CMD_GET_MCU_TEMP), 234i16.to_le_bytes().to_vec())
    );
    f.board.temperature_c = Some(-5.55);
    assert_eq!(
        f.reply(HW_CMD_GET_MCU_TEMP, &[]),
        (
            hw_resp(HW_CMD_GET_MCU_TEMP),
            (-55i16).to_le_bytes().to_vec()
        )
    );
    f.board.temperature_c = Some(f32::NAN);
    f.expect_err(HW_CMD_GET_MCU_TEMP, &[], HW_ERR_NO_CALLBACK);
    f.board.temperature_c = None;
    f.expect_err(HW_CMD_GET_MCU_TEMP, &[], HW_ERR_NO_CALLBACK);

    f.expect_err(HW_CMD_GET_SENSORS, &[], HW_ERR_INVALID_LENGTH);
    assert_eq!(
        f.reply(HW_CMD_GET_SENSORS, &[0xFF]),
        (hw_resp(HW_CMD_GET_SENSORS), vec![])
    );
}

#[test]
fn signal_report_toggle_and_unknown_command() {
    let mut f = fix();
    assert_eq!(
        f.reply(HW_CMD_GET_SIGNAL_REPORT, &[]),
        (hw_resp(HW_CMD_GET_SIGNAL_REPORT), vec![1])
    );
    assert_eq!(
        f.reply(HW_CMD_SET_SIGNAL_REPORT, &[0]),
        (hw_resp(HW_CMD_GET_SIGNAL_REPORT), vec![0])
    );
    assert_eq!(
        f.reply(HW_CMD_GET_SIGNAL_REPORT, &[]),
        (hw_resp(HW_CMD_GET_SIGNAL_REPORT), vec![0])
    );
    assert_eq!(
        f.reply(HW_CMD_SET_SIGNAL_REPORT, &[7]),
        (hw_resp(HW_CMD_GET_SIGNAL_REPORT), vec![1])
    );
    f.expect_err(HW_CMD_SET_SIGNAL_REPORT, &[], HW_ERR_INVALID_LENGTH);
    // 0x1B..=0x21 are protocol v2; the first code past them is unknown.
    f.expect_err(0x22, &[], HW_ERR_UNKNOWN_CMD);
    f.expect_err(0x00, &[], HW_ERR_UNKNOWN_CMD);
    f.expect_err(0xFF, &[1, 2], HW_ERR_UNKNOWN_CMD);
    // A SetHardware frame with no sub-command is ignored.
    assert!(f.run(&frame(CMD_SETHARDWARE, &[])).is_empty());
}

#[test]
fn reboot_replies_ok_then_flags() {
    let mut f = fix();
    assert!(!f.modem.take_reboot());
    assert_eq!(f.reply(HW_CMD_REBOOT, &[]), (HW_RESP_OK, vec![]));
    assert!(f.modem.take_reboot());
    assert!(!f.modem.take_reboot(), "taking clears it");
}

// ---------------------------------------------------------------------------------------------
// Radio RX and TX
// ---------------------------------------------------------------------------------------------

#[test]
fn rx_is_data_then_meta_unless_signal_report_is_off() {
    let mut f = fix();
    let pkt = [1, FEND, FESC, 9];
    {
        let (m, mut io) = f.io();
        m.on_packet_received(-12, -90, &pkt, &mut io);
    }
    let out = decode(&core::mem::take(&mut f.host.out));
    assert_eq!(
        out,
        [
            (CMD_DATA, pkt.to_vec()),
            (
                CMD_SETHARDWARE,
                vec![
                    HW_RESP_RX_META,
                    (-12i8).cast_unsigned(),
                    (-90i8).cast_unsigned()
                ]
            ),
        ]
    );
    f.ask(HW_CMD_SET_SIGNAL_REPORT, &[0]);
    {
        let (m, mut io) = f.io();
        m.on_packet_received(4, -40, &[7], &mut io);
    }
    assert_eq!(
        decode(&core::mem::take(&mut f.host.out)),
        [(CMD_DATA, vec![7])]
    );
}

#[test]
fn backpressure_defers_output_and_sends_one_busy_error() {
    let mut f = fix();
    f.host.room = 0;
    for _ in 0..3 {
        f.send(&hw(HW_CMD_PING, &[]));
    }
    f.service();
    assert!(f.host.out.is_empty());
    assert!(f.modem.host_output_backed_up());
    f.host.room = 1 << 20;
    f.service();
    let out = decode(&core::mem::take(&mut f.host.out));
    let ping = (CMD_SETHARDWARE, vec![hw_resp(HW_CMD_PING)]);
    // Two queued pings, the third was dropped and became one TX_BUSY error.
    assert_eq!(
        out,
        [
            ping.clone(),
            ping,
            (CMD_SETHARDWARE, vec![HW_RESP_ERROR, HW_ERR_TX_BUSY])
        ]
    );
    assert!(!f.modem.host_output_backed_up());
}

#[test]
fn host_input_is_held_while_the_output_queue_is_full() {
    let mut f = fix();
    f.host.room = 0;
    // Far more than one read chunk: 40 pings of 4 bytes each.
    let ping = hw(HW_CMD_PING, &[]);
    for _ in 0..40 {
        f.send(&ping);
    }
    let total = f.host.input.len();
    f.service();
    // The first chunk is decoded (two replies queued, the rest of it answered with one busy
    // error); then reading stops: the remaining input waits in the port.
    assert!(f.modem.host_output_backed_up());
    assert_eq!(total - f.host.input.len(), READ_CHUNK);
    f.service();
    assert_eq!(total - f.host.input.len(), READ_CHUNK, "still held");
    // Draining the output lets input flow again, and nothing more is lost.
    f.host.room = 1 << 20;
    for _ in 0..200 {
        f.service();
    }
    assert!(f.host.input.is_empty());
    let out = decode(&core::mem::take(&mut f.host.out));
    assert!(out.len() > 20, "{} replies", out.len());
}

#[test]
fn one_pass_reads_a_bounded_amount() {
    let mut f = fix();
    f.send(&vec![FEND; READ_CHUNK * 40]);
    f.service();
    assert_eq!(
        f.host.input.len(),
        READ_CHUNK * (40 - MAX_READS_PER_PASS),
        "a pass reads at most MAX_READS_PER_PASS chunks"
    );
    assert!(f.modem.input_may_remain());
    // The role asks for another pass at once.
    f.service();
    f.service();
    assert!(f.host.input.is_empty());
    assert!(!f.modem.input_may_remain());
    f.service();
    assert!(!f.modem.input_may_remain());
}

#[test]
fn partial_room_writes_a_frame_in_chunks() {
    let mut f = fix();
    f.host.room = 2;
    f.send(&hw(HW_CMD_PING, &[]));
    f.service();
    assert_eq!(f.host.out.len(), 2);
    assert!(f.modem.host_output_backed_up());
    for _ in 0..3 {
        f.host.room = 1;
        f.service();
    }
    assert_eq!(f.host.out.len(), 4);
    assert!(!f.modem.host_output_backed_up());
    assert_eq!(
        decode(&f.host.out),
        [(CMD_SETHARDWARE, vec![hw_resp(HW_CMD_PING)])]
    );
}

#[test]
fn flushed_secret_frames_are_wiped() {
    let mut f = fix();
    f.reply(HW_CMD_SIGN_DATA, b"x");
    assert!(f.modem.output_is_wiped());
}

fn tx_log<const N: usize>(f: &Fix<QueueRadio<N>>) -> Vec<Vec<u8>> {
    f.radio.tx_log.iter().map(|r| r.to_vec()).collect()
}

/// Runs passes every 10 ms until `limit`, returning the decoded output.
fn run_until(f: &mut QFix, limit: u32) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    while f.now < limit {
        f.service();
        out.extend(decode(&core::mem::take(&mut f.host.out)));
        f.now += 10;
    }
    out
}

#[test]
fn data_is_sent_after_csma_and_tx_done_is_reported() {
    let mut f = fix();
    let pkt: Vec<u8> = (0..=254u8).collect();
    f.send(&frame(CMD_DATA, &pkt));
    // Persistence 63: any random byte up to 63 wins the slot immediately.
    f.rng.bytes = vec![0];
    let out = run_until(&mut f, 800);
    assert_eq!(tx_log(&f), [pkt]);
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1])]);
    assert!(!f.modem.is_actually_transmitting());
    // Idle again: the next frame is accepted.
    f.send(&frame(CMD_DATA, &[1]));
    f.rng.bytes = vec![0; 8];
    let out = run_until(&mut f, 1700);
    assert_eq!(tx_log(&f).len(), 2);
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1])]);
}

/// "No preset = no transmit": a refused start (closed gate) ends in TX_DONE(0) at once, with no
/// CSMA retries and no later send of the dropped frame.
#[test]
fn a_blocked_frame_is_tx_done_zero_at_once_and_never_retried() {
    let mut f = fix();
    f.radio.blocked = true;
    f.rng.bytes = vec![0; 8];
    f.send(&frame(CMD_DATA, &[1, 2, 3]));
    let out = run_until(&mut f, 800);
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 0])]);
    assert_eq!(f.radio.blocked_count, 1, "one attempt, no retries");
    assert!(tx_log(&f).is_empty());
    // The gate opening later does not send the dropped frame.
    f.radio.blocked = false;
    let out = run_until(&mut f, 3000);
    assert!(out.is_empty());
    assert!(tx_log(&f).is_empty());
    // The modem is free for the next frame.
    f.send(&frame(CMD_DATA, &[9]));
    let out = run_until(&mut f, 4500);
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1])]);
    assert_eq!(tx_log(&f), [vec![9]]);
}

/// SET_RADIO is the KISS preset: it opens the gate at once (it is applied live); a refused
/// request does not, and SET_TX_POWER alone does not.
#[test]
fn set_radio_opens_the_transmit_gate() {
    use crate::tx_guard::TxGate;
    let mut f = fix();
    assert_eq!(f.ctl.gate, TxGate::Unconfigured);
    f.expect_err(HW_CMD_SET_RADIO, &[0; 9], HW_ERR_INVALID_LENGTH);
    f.expect_err(
        HW_CMD_SET_RADIO,
        &radio_req(2_400_000_000, 812_500, 8, 5),
        HW_ERR_INVALID_PARAM,
    );
    f.reply(HW_CMD_SET_TX_POWER, &[10]);
    assert_eq!(f.ctl.gate, TxGate::Unconfigured);
    assert_eq!(
        f.reply(HW_CMD_SET_RADIO, &radio_req(910_525_000, 62_500, 7, 5)),
        (HW_RESP_OK, vec![])
    );
    assert_eq!(f.ctl.gate, TxGate::Open);
}

#[test]
fn second_data_frame_while_pending_is_tx_busy_and_oversize_is_dropped() {
    let mut f = fix();
    assert!(
        f.run(&frame(CMD_DATA, &[0; 256])).is_empty(),
        "oversize alone is ignored"
    );
    assert!(f.run(&frame(CMD_DATA, &[])).is_empty(), "empty is ignored");
    assert!(f.run(&frame(CMD_DATA, &[1])).is_empty());
    assert_eq!(
        f.run(&frame(CMD_DATA, &[2])),
        [(CMD_SETHARDWARE, vec![HW_RESP_ERROR, HW_ERR_TX_BUSY])]
    );
    assert_eq!(
        f.run(&frame(CMD_DATA, &[0; 256])),
        [(CMD_SETHARDWARE, vec![HW_RESP_ERROR, HW_ERR_TX_BUSY])],
        "oversize while pending is busy too"
    );
}

#[test]
fn a_busy_channel_delays_tx_until_the_wait_bound() {
    struct Busy(QueueRadio<4>);
    impl Radio for Busy {
        fn recv_raw(&mut self, b: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
            self.0.recv_raw(b)
        }
        fn est_airtime_ms(&self, l: usize) -> u32 {
            self.0.est_airtime_ms(l)
        }
        fn packet_score(&self, s: f32, l: usize) -> f32 {
            self.0.packet_score(s, l)
        }
        fn start_send_raw(&mut self, f: &[u8]) -> Result<(), TxStartError> {
            self.0.start_send_raw(f)
        }
        fn take_send_outcome(&mut self) -> Option<TxOutcome> {
            self.0.take_send_outcome()
        }
        fn is_tx_active(&self) -> bool {
            self.0.is_tx_active()
        }
        fn on_send_finished(&mut self) {}
        fn is_in_recv_mode(&self) -> bool {
            true
        }
        fn is_receiving(&mut self) -> bool {
            true
        }
    }
    let mut f = Fix::with_radio(Busy(QueueRadio::new()));
    f.send(&frame(CMD_DATA, &[5]));
    // Receiving the whole time: forced to DELAY after airtime(255) * 3 / 2 = 75 ms, then
    // TXDELAY (500 ms).
    let mut started_at = None;
    while f.now < 1000 {
        f.service();
        if started_at.is_none() && !f.radio.0.tx_log.is_empty() {
            started_at = Some(f.now);
        }
        f.now += 5;
    }
    let t = started_at.expect("sent despite a busy channel");
    assert!((575..=590).contains(&t), "started at {t}");
}

#[test]
fn lbt_refusal_retries_until_the_bound_then_reports_failure() {
    let mut f = fix();
    f.radio.lbt_refuse = 1000;
    f.send(&frame(CMD_DATA, &[5]));
    f.rng.bytes = vec![0; 64];
    let out = run_until(&mut f, 3000);
    assert!(tx_log(&f).is_empty());
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 0])]);
    assert!(!f.modem.host_output_backed_up());
}

#[test]
fn lbt_refusal_then_success_goes_out_on_a_later_try() {
    let mut f = fix();
    f.radio.lbt_refuse = 1;
    // A short TXDELAY keeps the refusal inside the 75 ms wait-clear bound.
    f.send(&frame(CMD_TXDELAY, &[1]));
    f.send(&frame(CMD_DATA, &[5]));
    f.rng.bytes = vec![0; 64];
    let out = run_until(&mut f, 3000);
    assert_eq!(tx_log(&f), [vec![5]]);
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1])]);
}

#[test]
fn start_errors_count_as_refusals() {
    struct Dead;
    impl Radio for Dead {
        fn recv_raw(&mut self, _: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
            None
        }
        fn est_airtime_ms(&self, _: usize) -> u32 {
            20
        }
        fn packet_score(&self, _: f32, _: usize) -> f32 {
            0.0
        }
        fn start_send_raw(&mut self, _: &[u8]) -> Result<(), TxStartError> {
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
            true
        }
        fn is_receiving(&mut self) -> bool {
            false
        }
    }
    let mut f = Fix::with_radio(Dead);
    f.send(&frame(CMD_DATA, &[5]));
    f.rng.bytes = vec![0; 64];
    let mut out = Vec::new();
    while f.now < 3000 {
        f.service();
        out.extend(decode(&core::mem::take(&mut f.host.out)));
        f.now += 10;
    }
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 0])]);
}

#[test]
fn ms_until_next_tx_follows_the_state() {
    let mut f = fix();
    assert_eq!(
        f.modem.ms_until_next_tx(0, &f.radio),
        None,
        "idle, nothing pending"
    );
    f.send(&frame(CMD_DATA, &[5]));
    // Decoded and moved to WAIT_CLEAR within the pass: the next check is one slot away.
    f.service();
    assert_eq!(f.modem.ms_until_next_tx(0, &f.radio), Some(100));
    assert_eq!(f.modem.ms_until_next_tx(30, &f.radio), Some(70));
    // Backed up with nothing to send: wait for the host.
    assert!(!f.modem.host_output_backed_up());
}

// ---------------------------------------------------------------------------------------------
// The role
// ---------------------------------------------------------------------------------------------

type Store = RamStorage<12, 6144>;

fn cfg() -> BootCfg {
    BootCfg {
        firmware_version: "t",
        build_date: "t",
        manufacturer: "Seeed Xiao nRF52840",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        build_epoch: 0,
        adv_blob_slots: 20,
    }
}

fn boot(
    store: &mut Store,
    seed: u64,
) -> (
    Box<KissRole<QueueRadio<8>>>,
    Rig,
    Result<BootReport, StoreError>,
) {
    let mut role = Box::new(KissRole::blank(QueueRadio::new()));
    let mut rig = Rig::new();
    let r = {
        let mut sys = rig.sys();
        block_on(role.boot_in_place(store, &cfg(), &mut sys, &mut TestCrypto(XorShiftRng(seed))))
    };
    (role, rig, r)
}

#[test]
fn first_boot_generates_and_saves_its_own_identity() {
    let mut store = Store::new();
    let (role, rig, rep) = boot(&mut store, 1);
    let rep = rep.unwrap();
    assert_eq!(rep.identity, IdentitySource::Generated);
    assert_eq!(rep.prefs.source, PrefsSource::Defaults);
    let on_flash = store
        .get("/kiss/_main.id")
        .expect("identity saved under /kiss");
    assert_eq!(on_flash.len(), 96);
    assert_eq!(on_flash[..32], role.identity().pub_key);
    assert!(
        store.get("/repeater/_main.id").is_none(),
        "never the server identity"
    );
    assert_eq!(
        store.get("/repeater/prefs.json"),
        None,
        "prefs are RAM-only"
    );
    assert!(!matches!(role.identity().pub_key[0], 0 | 0xFF));
    // The radio was configured from the defaults.
    assert!(rig.radio.modem_cfg.is_some());
}

#[test]
fn boot_applies_ram_cad_prefs_and_continuous_rx_and_never_persists_them() {
    let mut store = Store::new();
    let (role, rig, rep) = boot(&mut store, 1);
    rep.unwrap();
    let want = crate::radio_ctl::CadPrefs::from(&NodePrefs::new(&BuildDefaults::default()));
    assert_eq!(rig.radio.cad_applied.as_slice(), [want]);
    assert!(want.auto && want.probe_interval_s == 15 && want.busycap_pct == 15);
    assert_eq!(
        rig.radio.dc_wanted,
        Some(false),
        "KISS listens continuously"
    );
    // No prefs file, and no save asked for by the read-back.
    assert_eq!(store.get("/repeater/prefs.json"), None);
    assert_eq!(store.get("/kiss/prefs.json"), None);
    drop(role);
}

#[test]
fn second_boot_loads_the_same_identity() {
    let mut store = Store::new();
    let (a, _, _) = boot(&mut store, 1);
    let (b, _, rep) = boot(&mut store, 99);
    assert_eq!(rep.unwrap().identity, IdentitySource::Loaded);
    assert_eq!(a.identity(), b.identity());
}

#[test]
fn a_server_identity_is_not_adopted() {
    let mut store = Store::new();
    let server = LocalIdentity::from_seed(&[3; 32]);
    store
        .put("/repeater/_main.id", &server.to_storage()[..])
        .unwrap();
    let (role, _, rep) = boot(&mut store, 5);
    assert_eq!(rep.unwrap().identity, IdentitySource::Generated);
    assert_ne!(role.identity(), server.identity());
    assert!(
        store
            .get("/repeater/_main.id")
            .is_some_and(|d| d[..32] == server.identity().pub_key)
    );
}

#[test]
fn damaged_identity_is_parked_and_replaced() {
    let mut store = Store::new();
    store.put("/kiss/_main.id", &[7u8; 10]).unwrap();
    let (role, _, rep) = boot(&mut store, 5);
    assert_eq!(
        rep.unwrap().identity,
        IdentitySource::ReplacedIncoherent { parked: true }
    );
    assert_eq!(store.get("/kiss/_main.id.bad"), Some(&[7u8; 10][..]));
    assert_eq!(
        store.get("/kiss/_main.id").unwrap()[..32],
        role.identity().pub_key
    );
}

#[test]
fn save_failure_runs_on_a_ram_identity_and_retries_once() {
    let mut store = Store::new();
    store.fail_writes = 1;
    let (mut role, mut rig, rep) = boot(&mut store, 1);
    assert_eq!(rep.unwrap().identity, IdentitySource::Generated);
    assert!(store.get("/kiss/_main.id").is_none());
    // The role asks the platform once for an IDENTITY save.
    let fx = role.on_event(MeshEvent::TIMER, &mut rig.sys());
    assert_eq!(fx.save, SaveMask::IDENTITY);
    let fx = role.on_event(MeshEvent::TIMER, &mut rig.sys());
    assert_eq!(fx.save, SaveMask::NONE);
    // The retry writes the identity the modem is running on.
    block_on(role.save(SaveMask::IDENTITY, &mut store)).unwrap();
    assert_eq!(
        store.get("/kiss/_main.id").unwrap()[..32],
        role.identity().pub_key
    );
    // Done: a later IDENTITY save writes nothing.
    let writes = store.writes;
    block_on(role.save(SaveMask::IDENTITY, &mut store)).unwrap();
    assert_eq!(store.writes, writes);
}

#[test]
fn failed_retry_is_reported() {
    let mut store = Store::new();
    store.fail_writes = 2;
    let (mut role, _, _) = boot(&mut store, 1);
    let e = block_on(role.save(SaveMask::IDENTITY, &mut store)).unwrap_err();
    assert_eq!(e.failed, SaveMask::IDENTITY);
    assert_eq!(e.error, StoreError::Io);
}

#[test]
fn unreadable_volume_uses_a_ram_identity_and_never_overwrites() {
    let mut store = Store::new();
    let (a, _, _) = boot(&mut store, 1);
    let before = store.get("/kiss/_main.id").unwrap().to_vec();
    store.fail_reads = true;
    let (mut b, mut rig, rep) = boot(&mut store, 2);
    assert_eq!(rep.unwrap().identity, IdentitySource::Generated);
    assert_ne!(a.identity(), b.identity());
    store.fail_reads = false;
    assert_eq!(store.get("/kiss/_main.id").unwrap(), before);
    let fx = b.on_event(MeshEvent::TIMER, &mut rig.sys());
    assert_eq!(fx.save, SaveMask::NONE);
    block_on(b.save(SaveMask::IDENTITY, &mut store)).unwrap();
    assert_eq!(store.get("/kiss/_main.id").unwrap(), before);
}

#[test]
fn a_stuck_random_source_fails_the_boot() {
    struct Stuck;
    impl Rng for Stuck {
        fn fill_bytes(&mut self, d: &mut [u8]) {
            d.fill(0);
        }
    }
    impl CryptoRng for Stuck {}
    let mut store = Store::new();
    let mut role = Box::new(KissRole::blank(QueueRadio::<1>::new()));
    let mut rig = Rig::new();
    let r = block_on(role.boot_in_place(&mut store, &cfg(), &mut rig.sys(), &mut Stuck));
    // An all-zero seed gives a usable key or not; either way the boot must not panic.
    assert!(r.is_ok() || r == Err(StoreError::Io));
}

#[test]
fn the_role_serves_the_host_and_forwards_radio_rx() {
    let mut store = Store::new();
    let (mut role, mut rig, _) = boot(&mut store, 1);
    rig.console.push_input(&hw(HW_CMD_GET_IDENTITY, &[]));
    assert!(role.radio.push_rx(&[9, 8, 7], -20, -85));
    let fx = role.on_event(MeshEvent::LINK_RX | MeshEvent::LORA_RX, &mut rig.sys());
    assert_eq!(fx.reboot, None);
    let out = decode(&rig.console.output);
    assert_eq!(
        out,
        [
            (
                CMD_SETHARDWARE,
                [
                    &[hw_resp(HW_CMD_GET_IDENTITY)][..],
                    &role.identity().pub_key
                ]
                .concat()
            ),
            (CMD_DATA, vec![9, 8, 7]),
            (
                CMD_SETHARDWARE,
                vec![
                    HW_RESP_RX_META,
                    (-20i8).cast_unsigned(),
                    (-85i8).cast_unsigned()
                ]
            ),
        ]
    );
}

#[test]
fn reboot_request_becomes_an_effect_after_the_ok() {
    let mut store = Store::new();
    let (mut role, mut rig, _) = boot(&mut store, 1);
    rig.console.push_input(&hw(HW_CMD_REBOOT, &[]));
    let fx = role.on_event(MeshEvent::LINK_RX, &mut rig.sys());
    assert_eq!(fx.reboot, Some(RebootKind::Normal));
    assert_eq!(
        decode(&rig.console.output),
        [(CMD_SETHARDWARE, vec![HW_RESP_OK])]
    );
}

#[test]
fn rx_stays_in_the_radio_while_output_is_backed_up() {
    let mut store = Store::new();
    let (mut role, mut rig, _) = boot(&mut store, 1);
    // A console that never has room.
    struct Full;
    impl Console for Full {
        fn read(&mut self, _: &mut [u8]) -> usize {
            0
        }
        fn write(&mut self, _: &[u8]) {}
        fn write_room(&self) -> usize {
            0
        }
    }
    for i in 0..5 {
        assert!(role.radio.push_rx(&[i], 0, -80));
    }
    let mut full = Full;
    let mut sys = rig.sys();
    sys.console = &mut full;
    role.on_event(MeshEvent::LORA_RX, &mut sys);
    // Two frames were queued (DATA plus RX_META take two slots); the rest wait in the radio.
    assert!(role.modem().host_output_backed_up());
    assert_eq!(role.radio.rx.len(), 4);
    assert_eq!(role.next_deadline(0), Some(10), "polls while backed up");
}

#[test]
fn next_deadline_when_idle_is_the_agc_reset() {
    let mut store = Store::new();
    let (mut role, mut rig, _) = boot(&mut store, 1);
    // Before the first pass the reset is not armed yet: the role wakes to arm it.
    assert_eq!(role.next_deadline(123), Some(123));
    rig.clock.set(1000);
    role.on_event(MeshEvent::TIMER, &mut rig.sys());
    assert_eq!(role.next_deadline(1000), Some(1000 + 32_000));
    assert_eq!(role.next_deadline(20_000), Some(33_000));
    // An interval of 0 turns it off: nothing is left to wake for.
    rig.console
        .push_input(&hw(HW_CMD_SET_AGC_RESET_INTERVAL, &[0, 0]));
    role.on_event(MeshEvent::LINK_RX, &mut rig.sys());
    assert_eq!(role.next_deadline(1000), None);
}

// ---------------------------------------------------------------------------------------------
// kiss_session vector replay
// ---------------------------------------------------------------------------------------------

type Log = Rc<RefCell<Vec<Value>>>;

/// The oracle's `ScriptRadio` (`oracle/src/script_radio.hpp`) behind [`Radio`].
struct ScriptRadio {
    now: Rc<Cell<u32>>,
    log: Log,
    air_base: u32,
    air_per_byte: u32,
    busy: bool,
    refuse: i64,
    fail_next: i64,
    tx_active: bool,
    tx_latched: bool,
    tx_failing: bool,
    tx_end: u32,
}

impl ScriptRadio {
    fn event(&self, ev: &str, bytes: &[u8]) {
        self.log
            .borrow_mut()
            .push(json!({"bytes": hex(bytes), "ev": ev, "t": self.now.get()}));
    }

    /// `isr()`: runs at the start of every millisecond.
    fn isr(&mut self) {
        if self.tx_active && (self.now.get().wrapping_sub(self.tx_end) as i32) >= 0 {
            self.tx_active = false;
            if !self.tx_failing {
                self.tx_latched = true;
            }
        }
    }
}

impl Radio for ScriptRadio {
    fn recv_raw(&mut self, _buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        None
    }
    fn est_airtime_ms(&self, len: usize) -> u32 {
        self.air_base + self.air_per_byte * len as u32
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        0.0
    }
    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        if self.refuse > 0 {
            self.refuse -= 1;
            self.event("tx_refused", frame);
            return Err(TxStartError::Busy);
        }
        self.event("tx", frame);
        self.tx_active = true;
        self.tx_latched = false;
        self.tx_failing = self.fail_next > 0;
        if self.fail_next > 0 {
            self.fail_next -= 1;
        }
        self.tx_end = self.now.get() + self.est_airtime_ms(frame.len());
        Ok(())
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        if self.tx_latched {
            self.tx_latched = false;
            return Some(TxOutcome::Sent { airtime_ms: 0 });
        }
        None
    }
    fn is_tx_active(&self) -> bool {
        self.tx_active
    }
    fn on_send_finished(&mut self) {
        self.tx_active = false;
        self.tx_latched = false;
    }
    fn is_in_recv_mode(&self) -> bool {
        !self.tx_active
    }
    fn is_receiving(&mut self) -> bool {
        self.busy
    }
    fn stats(&self) -> RadioStats {
        RadioStats {
            recv: 0x0102_0304,
            sent: 0x0506_0708,
            recv_errors: 0x090A_0B0C,
        }
    }
}

/// The oracle's callbacks: they log, and the RSSI is -97.5 (truncated to the i16 dBm sample).
struct ScriptCtl {
    now: Rc<Cell<u32>>,
    log: Log,
}

impl RadioCtl for ScriptCtl {
    fn set_modem(&mut self, cfg: crate::effects::ModemConfig) {
        self.log.borrow_mut().push(json!({
            "bw_bits": cfg.bw_khz.to_bits(), "cr": cfg.cr, "ev": "set_radio",
            "freq_bits": cfg.freq_mhz.to_bits(), "sf": cfg.sf, "t": self.now.get(),
        }));
    }
    fn set_tx_power(&mut self, dbm: i8) {
        self.log
            .borrow_mut()
            .push(json!({"dbm": dbm, "ev": "set_tx_power", "t": self.now.get()}));
    }
    fn modem(&self) -> Option<(crate::effects::ModemConfig, i8)> {
        None
    }
    fn current_rssi(&mut self) -> Option<i16> {
        Some(-97)
    }
}

fn hex(b: &[u8]) -> String {
    use core::fmt::Write as _;
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

fn unhex(v: &Value) -> Vec<u8> {
    let s = v.as_str().expect("hex string");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

/// Replays one case and returns the actual `out` events.
fn replay(input: &Value) -> Vec<Value> {
    let now = Rc::new(Cell::new(0u32));
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let u = |k: &str| input[k].as_u64().unwrap_or_else(|| panic!("{k}"));
    let radio = ScriptRadio {
        now: now.clone(),
        log: log.clone(),
        air_base: u("airtime_base_ms") as u32,
        air_per_byte: u("airtime_per_byte_ms") as u32,
        busy: false,
        refuse: 0,
        fail_next: 0,
        tx_active: false,
        tx_latched: false,
        tx_failing: false,
        tx_end: 0,
    };
    let mut f = Fix::with_radio(radio);
    f.ctl = RecordingRadioCtl::default();
    let mut ctl = ScriptCtl {
        now: now.clone(),
        log: log.clone(),
    };
    f.board.manufacturer = "mcx-oracle";
    f.board.battery_mv = Some(u("battery_mv") as u16);
    f.board.temperature_c = input["mcu_temp_c"].as_f64().map(|t| t as f32);
    f.host.room = u("write_cap") as usize;
    f.host.consume = false;
    f.rng.bytes = unhex(&input["rng"]);
    let mut prv = unhex(&input["self_prv"]);
    prv.extend(unhex(&input["self_pub"]));
    f.id = LocalIdentity::import(&prv).expect("self identity");
    f.modem.init_defaults(500.0, RadioKind::Sx126x);

    let flush_serial = |f: &mut Fix<ScriptRadio>, log: &Log, t: u32| {
        if !f.host.out.is_empty() {
            let bytes = core::mem::take(&mut f.host.out);
            log.borrow_mut()
                .push(json!({"bytes": hex(&bytes), "ev": "serial", "t": t}));
        }
    };
    let events = input["events"].as_array().expect("events");
    for t in 0..=u("t_end") as u32 {
        now.set(t);
        f.now = t;
        f.radio.isr();
        for e in events.iter().filter(|e| e["t"] == t) {
            match e["ev"].as_str().expect("ev") {
                "in" => f.host.input.extend(unhex(&e["bytes"])),
                "rx" => {
                    let snr = e["snr"].as_i64().unwrap() as i8;
                    let rssi = e["rssi"].as_i64().unwrap() as i8;
                    let pkt = unhex(&e["bytes"]);
                    let radio = &mut f.radio;
                    let mut io = KissIo {
                        radio,
                        host: &mut f.host,
                        ctl: &mut ctl,
                        board: &mut f.board,
                        rng: &mut f.rng,
                        id: &f.id,
                        prefs: &mut f.prefs,
                        now_ms: t,
                    };
                    f.modem.on_packet_received(snr, rssi, &pkt, &mut io);
                    flush_serial(&mut f, &log, t);
                }
                "busy" => f.radio.busy = e["value"].as_i64().unwrap() != 0,
                "refuse" => f.radio.refuse = e["value"].as_i64().unwrap(),
                "fail_next" => f.radio.fail_next = e["value"].as_i64().unwrap(),
                "write_cap" => f.host.room = e["value"].as_u64().unwrap() as usize,
                other => panic!("unknown event {other}"),
            }
        }
        {
            let mut io = KissIo {
                radio: &mut f.radio,
                host: &mut f.host,
                ctl: &mut ctl,
                board: &mut f.board,
                rng: &mut f.rng,
                id: &f.id,
                prefs: &mut f.prefs,
                now_ms: t,
            };
            f.modem.service(&mut io);
        }
        if f.modem.take_reboot() {
            log.borrow_mut().push(json!({"ev": "reboot", "t": t}));
        }
        flush_serial(&mut f, &log, t);
    }
    log.take()
}

#[test]
fn kiss_session_vectors() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../ember-meshcore/vectors/framing.json"
    );
    let text = std::fs::read_to_string(path).expect("vectors/framing.json");
    let doc: Value = serde_json::from_str(&text).expect("valid JSON");
    let (mut ran, mut skipped) = (0, Vec::new());
    for case in doc["cases"].as_array().expect("cases") {
        if case["kind"] != "kiss_session" && !case["id"].as_str().unwrap_or("").contains("/kiss/") {
            continue;
        }
        let id = case["id"].as_str().expect("id");
        // `@upstream` variants are the upstream modem's behaviour (no SET_RADIO range check, no
        // LBT retry): ZephCore is the reference. A modem without callbacks is a C++ build option.
        if id.ends_with("@upstream") {
            skipped.push(format!("{id}: upstream-only behaviour"));
            continue;
        }
        if case["input"]["callbacks"] == false {
            skipped.push(format!("{id}: no callbacks registered (C++ build option)"));
            continue;
        }
        let got = replay(&case["input"]);
        let mut want = case["expect"]["out"]
            .as_array()
            .expect("expect.out")
            .clone();
        if id.ends_with("07-key-exchange") {
            // Allowed difference: the vector's peer key is random bytes, not a curve point. orlp
            // answers a secret nobody can reproduce; meshcore's `shared_secret` refuses, and the
            // modem answers INVALID_PARAM.
            want[0]["bytes"] = json!(hex(&hw(HW_RESP_ERROR, &[HW_ERR_INVALID_PARAM])));
        }
        assert_eq!(got, want, "{id}");
        ran += 1;
    }
    std::println!("kiss_session: {ran} replayed, skipped: {skipped:#?}");
    assert!(ran >= 24, "only {ran} sessions replayed");
}

// ---------------------------------------------------------------------------------------------
// Protocol version 2 (MeshCore 1.19 `KissModem`)
// ---------------------------------------------------------------------------------------------

#[test]
fn v2_version_and_capabilities() {
    let mut f = fix();
    assert_eq!(
        f.reply(HW_CMD_GET_VERSION, &[]),
        (hw_resp(HW_CMD_GET_VERSION), vec![KISS_PROTOCOL_V2, 0])
    );
    // A radio with neither FEM nor boosted gain: the AGC reset only.
    assert_eq!(
        f.reply(HW_CMD_GET_CAPABILITIES, &[]),
        (hw_resp(HW_CMD_GET_CAPABILITIES), vec![1, 0, 0, 0])
    );
    // Extra bytes are ignored, as upstream.
    assert_eq!(f.reply(HW_CMD_GET_CAPABILITIES, &[9, 9]).1, [1, 0, 0, 0]);
    f.ctl.supports_boost = true;
    f.ctl.fem_caps = HW_FEM_RX_GAIN;
    assert_eq!(f.reply(HW_CMD_GET_CAPABILITIES, &[]).1, [0x0B, 0, 0, 0]);
    f.ctl.fem_caps = HW_FEM_RX_GAIN | HW_FEM_TX_GAIN;
    assert_eq!(f.reply(HW_CMD_GET_CAPABILITIES, &[]).1, [0x0F, 0, 0, 0]);
    // 0x9C, 0x9E and 0xA0 are never sent: each Set answers with its Get response.
    for sub in [0x1C, 0x1E, 0x20] {
        assert_ne!(f.ask(sub, &[0, 0])[0].1[0], hw_resp(sub), "{sub:#x}");
    }
}

#[test]
fn v2_agc_reset_interval_rounds_caps_and_resets_the_radio() {
    let mut f = fix();
    let get = |f: &mut QFix| f.reply(HW_CMD_GET_AGC_RESET_INTERVAL, &[]);
    assert_eq!(
        get(&mut f),
        (hw_resp(HW_CMD_GET_AGC_RESET_INTERVAL), vec![32, 0])
    );
    for (ask, got) in [(31u16, 28u16), (4, 4), (3, 0), (1020, 1020), (0, 0), (8, 8)] {
        assert_eq!(
            f.reply(HW_CMD_SET_AGC_RESET_INTERVAL, &ask.to_le_bytes()),
            (
                hw_resp(HW_CMD_GET_AGC_RESET_INTERVAL),
                got.to_le_bytes().to_vec()
            ),
            "{ask}"
        );
    }
    f.expect_err(
        HW_CMD_SET_AGC_RESET_INTERVAL,
        &1021u16.to_le_bytes(),
        HW_ERR_INVALID_PARAM,
    );
    f.expect_err(HW_CMD_SET_AGC_RESET_INTERVAL, &[8], HW_ERR_INVALID_LENGTH);
    f.expect_err(HW_CMD_SET_AGC_RESET_INTERVAL, &[], HW_ERR_INVALID_LENGTH);
    assert_eq!(get(&mut f).1, [8, 0], "a refused set changes nothing");
    assert_eq!(f.modem.agc_reset_interval_secs(), 8);

    // Set at t=0 with 8 s: the reset comes at 8 s, then every 8 s.
    assert_eq!(f.ctl.agc_resets, 0);
    f.now = 7_990;
    f.service();
    assert_eq!(f.ctl.agc_resets, 0);
    assert_eq!(f.modem.ms_until_agc_reset(f.now), Some(10));
    f.now = 8_000;
    f.service();
    assert_eq!(f.ctl.agc_resets, 1);
    assert_eq!(f.modem.ms_until_agc_reset(f.now), Some(8_000));
    f.now = 16_000;
    f.service();
    assert_eq!(f.ctl.agc_resets, 2);
    // Held back while a frame waits for transmission, then done once it is idle again.
    f.rng.bytes = vec![0; 8];
    f.send(&frame(CMD_DATA, &[1, 2, 3]));
    f.now = 24_000;
    f.service();
    assert_eq!(f.ctl.agc_resets, 2, "not while transmitting");
    assert_eq!(f.modem.ms_until_agc_reset(f.now), None);
    let out = run_until(&mut f, 25_000);
    assert_eq!(out, [(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1])]);
    assert_eq!(f.ctl.agc_resets, 3, "right after the transmission");
    // 0 turns it off.
    f.reply(HW_CMD_SET_AGC_RESET_INTERVAL, &[0, 0]);
    f.now = 100_000;
    f.service();
    assert_eq!(f.ctl.agc_resets, 3);
    assert_eq!(f.modem.ms_until_agc_reset(f.now), None);
}

#[test]
fn v2_the_agc_reset_is_armed_one_interval_after_power_on() {
    let mut f = fix();
    f.now = 5_000;
    f.service();
    assert_eq!(f.modem.ms_until_agc_reset(f.now), Some(32_000));
    f.now = 36_999;
    f.service();
    assert_eq!(f.ctl.agc_resets, 0);
    f.now = 37_000;
    f.service();
    assert_eq!(f.ctl.agc_resets, 1);
}

#[test]
fn v2_boosted_gain_is_unsupported_without_the_radio_feature() {
    let mut f = fix();
    f.expect_err(HW_CMD_GET_RX_BOOSTED_GAIN, &[], HW_ERR_UNSUPPORTED);
    f.expect_err(HW_CMD_SET_RX_BOOSTED_GAIN, &[1], HW_ERR_UNSUPPORTED);
    f.expect_err(HW_CMD_SET_RX_BOOSTED_GAIN, &[], HW_ERR_INVALID_LENGTH);
    assert!(!f.ctl.boosted);
}

#[test]
fn v2_boosted_gain_set_and_get() {
    let mut f = fix();
    f.ctl.supports_boost = true;
    f.prefs.rx_boost = 1;
    assert_eq!(
        f.reply(HW_CMD_GET_RX_BOOSTED_GAIN, &[]),
        (hw_resp(HW_CMD_GET_RX_BOOSTED_GAIN), vec![1])
    );
    assert_eq!(
        f.reply(HW_CMD_SET_RX_BOOSTED_GAIN, &[0]),
        (hw_resp(HW_CMD_GET_RX_BOOSTED_GAIN), vec![0])
    );
    assert!(!f.ctl.boosted);
    assert_eq!(f.prefs.rx_boost, 0);
    assert_eq!(f.reply(HW_CMD_GET_RX_BOOSTED_GAIN, &[]).1, [0]);
    // Any non-zero byte enables.
    assert_eq!(f.reply(HW_CMD_SET_RX_BOOSTED_GAIN, &[0x40]).1, [1]);
    assert!(f.ctl.boosted);
    // Not while a frame is on the air.
    f.rng.bytes = vec![0; 8];
    f.send(&frame(CMD_DATA, &[7; 20]));
    while !f.modem.is_actually_transmitting() {
        f.service();
        f.now += 10;
    }
    f.expect_err(HW_CMD_SET_RX_BOOSTED_GAIN, &[0], HW_ERR_TX_BUSY);
    assert!(f.ctl.boosted, "unchanged");
    // A Get is fine meanwhile (the same pass ends the transmission).
    assert_eq!(
        f.ask(HW_CMD_GET_RX_BOOSTED_GAIN, &[]),
        [
            (
                CMD_SETHARDWARE,
                vec![hw_resp(HW_CMD_GET_RX_BOOSTED_GAIN), 1]
            ),
            (CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1]),
        ]
    );
}

#[test]
fn v2_boosted_gain_waits_for_backed_up_host_output() {
    let mut f = fix();
    f.ctl.supports_boost = true;
    // Signal report off, so a received packet is one frame and the input is still read.
    f.reply(HW_CMD_SET_SIGNAL_REPORT, &[0]);
    // No room at the host: a received packet is waiting in the output queue.
    f.host.room = 0;
    {
        let (m, mut io) = f.io();
        m.on_packet_received(4, -60, &[1, 2, 3], &mut io);
    }
    assert!(f.modem.host_output_backed_up());
    f.send(&hw(HW_CMD_SET_RX_BOOSTED_GAIN, &[1]));
    f.service();
    assert!(!f.ctl.boosted, "nothing changed");
    f.host.room = 1 << 20;
    f.service();
    let out = decode(&core::mem::take(&mut f.host.out));
    assert_eq!(
        out.last().unwrap(),
        &(CMD_SETHARDWARE, vec![HW_RESP_ERROR, HW_ERR_TX_BUSY])
    );
}

#[test]
fn v2_fem_without_a_fem_reports_nothing_and_refuses_changes() {
    let mut f = fix();
    assert_eq!(
        f.reply(HW_CMD_GET_FEM_STATE, &[]),
        (hw_resp(HW_CMD_GET_FEM_STATE), vec![0, 0])
    );
    f.expect_err(
        HW_CMD_SET_FEM_STATE,
        &[HW_FEM_RX_GAIN, HW_FEM_RX_GAIN],
        HW_ERR_UNSUPPORTED,
    );
    f.expect_err(
        HW_CMD_SET_FEM_STATE,
        &[HW_FEM_TX_GAIN, 0],
        HW_ERR_UNSUPPORTED,
    );
    // Nothing to apply: the state.
    assert_eq!(f.reply(HW_CMD_SET_FEM_STATE, &[0, 3]).1, [0, 0]);
    f.expect_err(HW_CMD_SET_FEM_STATE, &[1], HW_ERR_INVALID_LENGTH);
    f.expect_err(HW_CMD_SET_FEM_STATE, &[], HW_ERR_INVALID_LENGTH);
    assert!(f.ctl.fem_sets.is_empty());
}

#[test]
fn v2_fem_set_is_all_or_nothing_and_replies_with_the_state_read_back() {
    let mut f = fix();
    f.ctl.fem_caps = HW_FEM_RX_GAIN;
    assert_eq!(
        f.reply(HW_CMD_SET_FEM_STATE, &[HW_FEM_RX_GAIN, HW_FEM_RX_GAIN]),
        (
            hw_resp(HW_CMD_GET_FEM_STATE),
            vec![HW_FEM_RX_GAIN, HW_FEM_RX_GAIN]
        )
    );
    assert_eq!(f.ctl.fem_sets.as_slice(), [(HW_FEM_RX_GAIN, true)]);
    // The TX gain cannot be switched: the whole request is refused, the RX gain too.
    f.expect_err(
        HW_CMD_SET_FEM_STATE,
        &[HW_FEM_RX_GAIN | HW_FEM_TX_GAIN, 0],
        HW_ERR_UNSUPPORTED,
    );
    assert_eq!(f.ctl.fem_sets.len(), 1);
    assert_eq!(
        f.reply(HW_CMD_GET_FEM_STATE, &[]).1,
        [HW_FEM_RX_GAIN, HW_FEM_RX_GAIN]
    );
    // A value bit outside the apply mask is left alone.
    f.ctl.fem_caps = HW_FEM_RX_GAIN | HW_FEM_TX_GAIN;
    assert_eq!(
        f.reply(HW_CMD_SET_FEM_STATE, &[HW_FEM_TX_GAIN, HW_FEM_TX_GAIN])
            .1,
        [3, 3]
    );
    assert_eq!(
        f.reply(HW_CMD_SET_FEM_STATE, &[HW_FEM_RX_GAIN, 0]).1,
        [3, HW_FEM_TX_GAIN]
    );
}

#[test]
fn v2_fem_requests_wait_behind_a_transmission_in_order() {
    let mut f = fix();
    f.ctl.fem_caps = HW_FEM_RX_GAIN;
    f.rng.bytes = vec![0; 8];
    f.send(&frame(CMD_DATA, &[7; 20]));
    while !f.modem.is_actually_transmitting() {
        f.service();
        f.now += 10;
    }
    assert!(decode(&core::mem::take(&mut f.host.out)).is_empty());
    // A Set, a Get and a short Set wait; a fifth request finds the queue full at once.
    f.send(&hw(HW_CMD_SET_FEM_STATE, &[HW_FEM_RX_GAIN, HW_FEM_RX_GAIN]));
    f.send(&hw(HW_CMD_GET_FEM_STATE, &[]));
    f.send(&hw(HW_CMD_SET_FEM_STATE, &[1]));
    f.send(&hw(HW_CMD_GET_FEM_STATE, &[]));
    f.send(&hw(HW_CMD_GET_FEM_STATE, &[]));
    f.service();
    assert_eq!(
        decode(&core::mem::take(&mut f.host.out)),
        [(CMD_SETHARDWARE, vec![HW_RESP_ERROR, HW_ERR_TX_BUSY])],
        "only the overflow is answered during the transmission"
    );
    assert!(f.ctl.fem_sets.is_empty(), "no FEM change on the air");
    let until = f.now + 2_000;
    let out = run_until(&mut f, until);
    let rx = vec![
        hw_resp(HW_CMD_GET_FEM_STATE),
        HW_FEM_RX_GAIN,
        HW_FEM_RX_GAIN,
    ];
    assert_eq!(
        out,
        [
            (CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1]),
            (CMD_SETHARDWARE, rx.clone()),
            (CMD_SETHARDWARE, rx.clone()),
            (CMD_SETHARDWARE, vec![HW_RESP_ERROR, HW_ERR_INVALID_LENGTH]),
            (CMD_SETHARDWARE, rx),
        ]
    );
    assert_eq!(f.ctl.fem_sets.as_slice(), [(HW_FEM_RX_GAIN, true)]);
}

#[test]
fn v2_fem_changes_over_kiss_are_not_saved_to_the_prefs() {
    // ZephCore kiss_modem_protocol.md: changes made over KISS are not saved.
    let mut f = fix();
    f.ctl.fem_caps = HW_FEM_RX_GAIN;
    f.ctl.fem_values = HW_FEM_RX_GAIN;
    let before = f.prefs.fem_rxgain;
    assert_eq!(
        f.reply(HW_CMD_SET_FEM_STATE, &[HW_FEM_RX_GAIN, 0]).1,
        [HW_FEM_RX_GAIN, 0]
    );
    assert_eq!(f.ctl.fem_sets.as_slice(), [(HW_FEM_RX_GAIN, false)]);
    assert_eq!(f.prefs.fem_rxgain, before);
    // The capability bit follows the board's FEM; RX gain only.
    assert_eq!(
        f.reply(HW_CMD_GET_CAPABILITIES, &[]).1[0] & 0x06,
        0x02,
        "FEM RX gain only"
    );
}
