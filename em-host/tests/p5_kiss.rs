//! KISS modem scenarios K1 to K5 in the simulator, plus the raw TCP console: a host feeds KISS
//! frames to a booted `KissRole`, and a repeater and a companion on the same simulated air hear
//! what it sends and feed it what they send.

mod p5_support;
mod qa_support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use em_host::medium::NodeId;
use em_host::{NodeSpec, RoleKind, Sim, SimConfig};
use meshcore::advert::ADV_TYPE_CHAT;
use meshcore::consts::*;
use meshcore::crypto::{encrypt_then_mac, sha256_into};
use meshcore::identity::LocalIdentity;
use meshcore::kiss::*;
use p5_support::*;

type Frames = Vec<(u8, Vec<u8>)>;

struct K {
    sim: Sim,
    k: NodeId,
    kpub: [u8; 32],
}

impl K {
    fn new() -> Self {
        let mut sim = Sim::new(SimConfig::default());
        let k = sim
            .add_node(NodeSpec::new("kiss", RoleKind::Kiss).seed(5))
            .expect("kiss");
        let kpub = key(&sim, k);
        Self { sim, k, kpub }
    }

    /// One SetHardware request; the frames it produced.
    fn hw(&mut self, sub: u8, data: &[u8]) -> Frames {
        let mut d = vec![sub];
        d.extend_from_slice(data);
        self.sim
            .kiss_send(self.k, CMD_SETHARDWARE, &d)
            .expect("send");
        self.sim.run_for(20);
        self.sim.kiss_recv(self.k)
    }

    /// The `(code, data)` of a request that produced exactly one reply.
    fn reply(&mut self, sub: u8, data: &[u8]) -> (u8, Vec<u8>) {
        let mut v = self.hw(sub, data);
        assert_eq!(v.len(), 1, "sub {sub:#x}: {v:?}");
        let (ty, mut d) = v.remove(0);
        assert_eq!(ty, CMD_SETHARDWARE);
        let code = d.remove(0);
        (code, d)
    }

    fn err(&mut self, sub: u8, data: &[u8], code: u8) {
        assert_eq!(
            self.reply(sub, data),
            (HW_RESP_ERROR, vec![code]),
            "sub {sub:#x} data {data:02x?}"
        );
    }
}

fn radio_req(freq: u32, bw: u32, sf: u8, cr: u8) -> Vec<u8> {
    [&freq.to_le_bytes()[..], &bw.to_le_bytes(), &[sf, cr]].concat()
}

#[test]
fn k1_every_hardware_command_and_its_error_paths() {
    big_stack(|| {
        let mut k = K::new();
        k.sim.run_for(100);
        // Identity, version, ping, device name, battery, temperature.
        assert_eq!(
            k.reply(HW_CMD_GET_IDENTITY, &[]),
            (hw_resp(HW_CMD_GET_IDENTITY), k.kpub.to_vec())
        );
        assert_eq!(
            k.reply(HW_CMD_GET_VERSION, &[]),
            (hw_resp(HW_CMD_GET_VERSION), vec![KISS_FIRMWARE_VERSION, 0])
        );
        assert_eq!(k.reply(HW_CMD_PING, &[]), (hw_resp(HW_CMD_PING), vec![]));
        assert_eq!(
            k.reply(HW_CMD_GET_DEVICE_NAME, &[]).1,
            b"Seeed Xiao nRF52840"
        );
        assert_eq!(k.reply(HW_CMD_GET_BATTERY, &[]).1, 4000u16.to_le_bytes());
        k.sim.set_battery_mv(k.k, None).expect("battery");
        assert_eq!(k.reply(HW_CMD_GET_BATTERY, &[]).1, [0, 0]);
        assert_eq!(k.reply(HW_CMD_GET_MCU_TEMP, &[]).1, 250i16.to_le_bytes());
        assert_eq!(
            k.reply(HW_CMD_GET_SENSORS, &[0xFF]),
            (hw_resp(HW_CMD_GET_SENSORS), vec![])
        );
        k.err(HW_CMD_GET_SENSORS, &[], HW_ERR_INVALID_LENGTH);

        // Random: 1..=64 bytes.
        k.err(HW_CMD_GET_RANDOM, &[], HW_ERR_INVALID_LENGTH);
        k.err(HW_CMD_GET_RANDOM, &[0], HW_ERR_INVALID_PARAM);
        k.err(HW_CMD_GET_RANDOM, &[65], HW_ERR_INVALID_PARAM);
        let (c, a) = k.reply(HW_CMD_GET_RANDOM, &[64]);
        let (_, b) = k.reply(HW_CMD_GET_RANDOM, &[64]);
        assert_eq!((c, a.len(), b.len()), (hw_resp(HW_CMD_GET_RANDOM), 64, 64));
        assert_ne!(a, b, "fresh bytes each time");

        // Sign and verify against the modem's own key, and against a tampered message.
        k.err(HW_CMD_SIGN_DATA, &[], HW_ERR_INVALID_LENGTH);
        let (code, sig) = k.reply(HW_CMD_SIGN_DATA, b"message");
        assert_eq!((code, sig.len()), (hw_resp(HW_CMD_SIGN_DATA), 64));
        let kp = k.kpub;
        let verify = |k: &mut K, pubk: &[u8], sig: &[u8], msg: &[u8]| {
            k.reply(HW_CMD_VERIFY_SIGNATURE, &[pubk, sig, msg].concat())
                .1
        };
        assert_eq!(verify(&mut k, &kp, &sig, b"message"), [1]);
        assert_eq!(verify(&mut k, &kp, &sig, b"messagf"), [0]);
        k.err(HW_CMD_VERIFY_SIGNATURE, &[0; 96], HW_ERR_INVALID_LENGTH);

        // Encrypt then decrypt with a host key; a flipped bit fails the MAC.
        let key32 = [0x7d; 32];
        k.err(HW_CMD_ENCRYPT_DATA, &key32, HW_ERR_INVALID_LENGTH);
        let (code, ct) = k.reply(
            HW_CMD_ENCRYPT_DATA,
            &[&key32[..], b"hello kiss \xc0"].concat(),
        );
        assert_eq!(code, hw_resp(HW_CMD_ENCRYPT_DATA));
        let mut want = [0u8; 64];
        let n = encrypt_then_mac(&key32, &mut want, b"hello kiss \xc0");
        assert_eq!(ct, want[..n], "the same cipher as the host's");
        let (code, pt) = k.reply(HW_CMD_DECRYPT_DATA, &[&key32[..], &ct].concat());
        assert_eq!(
            (code, &pt[..12]),
            (hw_resp(HW_CMD_DECRYPT_DATA), &b"hello kiss \xc0"[..])
        );
        let mut bad = ct.clone();
        bad[0] ^= 1;
        k.err(
            HW_CMD_DECRYPT_DATA,
            &[&key32[..], &bad].concat(),
            HW_ERR_MAC_FAILED,
        );
        k.err(
            HW_CMD_DECRYPT_DATA,
            &[&key32[..], &[0; CIPHER_MAC_SIZE]].concat(),
            HW_ERR_INVALID_LENGTH,
        );

        // Key exchange equals the host's ECDH with the modem's key.
        let peer = LocalIdentity::from_seed(&[9; 32]);
        let (code, secret) = k.reply(HW_CMD_KEY_EXCHANGE, &peer.identity().pub_key);
        assert_eq!(code, hw_resp(HW_CMD_KEY_EXCHANGE));
        assert_eq!(
            &secret,
            peer.shared_secret(&k.kpub).expect("ecdh").as_bytes()
        );
        k.err(HW_CMD_KEY_EXCHANGE, &[1; 31], HW_ERR_INVALID_LENGTH);
        let mut small = [0u8; 32];
        small[0] = 1;
        k.err(HW_CMD_KEY_EXCHANGE, &small, HW_ERR_INVALID_PARAM);

        // Hash is SHA-256.
        k.err(HW_CMD_HASH, &[], HW_ERR_INVALID_LENGTH);
        let mut h = [0u8; 32];
        sha256_into(&mut h, &[b"abc"]);
        assert_eq!(k.reply(HW_CMD_HASH, b"abc").1, h);

        // Radio and power.
        let req = radio_req(869_618_000, 62_500, 8, 5);
        assert_eq!(k.reply(HW_CMD_GET_RADIO, &[]).1, [0; 10], "zeros until set");
        assert_eq!(k.reply(HW_CMD_SET_RADIO, &req), (HW_RESP_OK, vec![]));
        assert_eq!(k.reply(HW_CMD_GET_RADIO, &[]).1, req);
        for bad in [
            radio_req(149_000_000, 62_500, 8, 5),
            radio_req(869_618_000, 62_500, 4, 5),
            radio_req(869_618_000, 62_500, 8, 9),
        ] {
            k.err(HW_CMD_SET_RADIO, &bad, HW_ERR_INVALID_PARAM);
        }
        k.err(HW_CMD_SET_RADIO, &[0; 9], HW_ERR_INVALID_LENGTH);
        assert_eq!(k.reply(HW_CMD_SET_TX_POWER, &[22]), (HW_RESP_OK, vec![]));
        assert_eq!(k.reply(HW_CMD_GET_TX_POWER, &[]).1, [22]);
        k.err(HW_CMD_SET_TX_POWER, &[], HW_ERR_INVALID_LENGTH);

        // Channel, airtime, noise floor, stats, RSSI.
        assert_eq!(k.reply(HW_CMD_IS_CHANNEL_BUSY, &[]).1, [0]);
        k.err(HW_CMD_GET_AIRTIME, &[], HW_ERR_INVALID_LENGTH);
        let (_, at) = k.reply(HW_CMD_GET_AIRTIME, &[20]);
        assert!(u32::from_le_bytes(at.try_into().expect("u32")) > 0);
        assert_eq!(k.reply(HW_CMD_GET_NOISE_FLOOR, &[]).1.len(), 2);
        assert_eq!(k.reply(HW_CMD_GET_STATS, &[]).1.len(), 12);
        let r = k.hw(HW_CMD_GET_CURRENT_RSSI, &[]);
        assert_eq!(r.len(), 1, "one answer, a sample or NO_CALLBACK");

        // Signal report toggle; unknown commands; a bare SETHARDWARE is ignored.
        assert_eq!(k.reply(HW_CMD_GET_SIGNAL_REPORT, &[]).1, [1]);
        assert_eq!(
            k.reply(HW_CMD_SET_SIGNAL_REPORT, &[0]),
            (hw_resp(HW_CMD_GET_SIGNAL_REPORT), vec![0])
        );
        assert_eq!(k.reply(HW_CMD_SET_SIGNAL_REPORT, &[7]).1, [1]);
        k.err(HW_CMD_SET_SIGNAL_REPORT, &[], HW_ERR_INVALID_LENGTH);
        // Protocol v2: the simulated radio has no FEM and no boosted gain, so the AGC reset is
        // the only capability; the first code past v2 is unknown.
        assert_eq!(
            k.reply(HW_CMD_GET_CAPABILITIES, &[]),
            (
                hw_resp(HW_CMD_GET_CAPABILITIES),
                HW_CAP_AGC_RESET.to_le_bytes().to_vec()
            )
        );
        assert_eq!(
            k.reply(HW_CMD_SET_AGC_RESET_INTERVAL, &[61, 0]),
            (hw_resp(HW_CMD_GET_AGC_RESET_INTERVAL), vec![60, 0])
        );
        assert_eq!(k.reply(HW_CMD_GET_FEM_STATE, &[]).1, [0, 0]);
        k.err(
            HW_CMD_SET_FEM_STATE,
            &[HW_FEM_RX_GAIN, 0],
            HW_ERR_UNSUPPORTED,
        );
        k.err(HW_CMD_GET_RX_BOOSTED_GAIN, &[], HW_ERR_UNSUPPORTED);
        k.err(0x22, &[], HW_ERR_UNKNOWN_CMD);
        k.err(0x00, &[], HW_ERR_UNKNOWN_CMD);
        k.sim.kiss_send(k.k, CMD_SETHARDWARE, &[]).expect("send");
        k.sim.run_for(50);
        assert!(k.sim.kiss_recv(k.k).is_empty());

        // CSMA parameters, other ports and Return are silently ignored.
        for (ty, d) in [
            (CMD_TXDELAY, 5u8),
            (CMD_PERSISTENCE, 9),
            (CMD_SLOTTIME, 3),
            (CMD_TXTAIL, 0),
            (CMD_FULLDUPLEX, 0),
        ] {
            k.sim.kiss_send(k.k, ty, &[d]).expect("send");
        }
        k.sim
            .kiss_send(k.k, 0x10 | CMD_DATA, b"other port")
            .expect("send");
        k.sim.kiss_send(k.k, CMD_RETURN, &[]).expect("send");
        k.sim.run_for(200);
        assert!(k.sim.kiss_recv(k.k).is_empty());

        // REBOOT: OK first, then the node restarts with the same identity.
        let boots = k.sim.boot_count(k.k);
        assert_eq!(k.reply(HW_CMD_REBOOT, &[]), (HW_RESP_OK, vec![]));
        k.sim.run_for(5_000);
        assert_eq!(k.sim.boot_count(k.k), boots + 1);
        assert_eq!(key(&k.sim, k.k), k.kpub, "same identity after the reboot");
    });
}

/// The host's SET_RADIO with `m`. A KISS node does not transmit until it has had one ("no preset
/// = no transmit"); the reply is consumed.
fn configure_radio(sim: &mut Sim, k: NodeId, m: embermesh::effects::ModemConfig) {
    let req = radio_req(
        (m.freq_mhz * 1e6).round() as u32,
        (m.bw_khz * 1e3).round() as u32,
        m.sf,
        m.cr,
    );
    let mut d = vec![HW_CMD_SET_RADIO];
    d.extend_from_slice(&req);
    sim.kiss_send(k, CMD_SETHARDWARE, &d).expect("send");
    sim.run_for(20);
    assert_eq!(
        sim.kiss_recv(k),
        [(CMD_SETHARDWARE, vec![HW_RESP_OK])],
        "SET_RADIO accepted"
    );
}

/// A kiss node, a repeater and a companion that all hear each other on one modem.
fn world() -> (qa_support::Net, NodeId, NodeId, NodeId) {
    let mut net = qa_support::Net::new(3);
    let k = net.add("kiss", RoleKind::Kiss, 5);
    let r = net.add("rep", RoleKind::Repeater, 6);
    let c = net.add("comp", RoleKind::Companion, 7);
    for (a, b) in [(k, r), (k, c), (r, c)] {
        net.link(a, b, qa_support::good());
    }
    // The modem runs the repeater's saved preset (a retune behind a role's back would close its
    // transmit gate); the companion has the same default.
    let (modem, _) = net.sim.medium().borrow().modem_of(r).expect("modem");
    assert_eq!(
        net.sim.medium().borrow().modem_of(c).expect("modem").0,
        modem
    );
    configure_radio(&mut net.sim, k, modem);
    net.connect(c);
    (net, k, r, c)
}

#[test]
fn k2_a_host_built_signed_advert_sent_by_data_is_heard_and_added() {
    big_stack(|| {
        let (mut net, k, r, c) = world();
        let host = LocalIdentity::from_seed(&[0x33; 32]);
        let advert = signed_advert_typed(&host, ROUTE_TYPE_FLOOD, ADV_TYPE_CHAT, b"host");
        net.sim.kiss_send(k, CMD_DATA, &advert).expect("send");
        net.run(15_000);
        // TX_DONE(1) reached the host, after the CSMA wait.
        let frames = net.sim.kiss_recv(k);
        assert!(
            frames.contains(&(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1])),
            "{} frames",
            frames.len()
        );
        // The bytes went out unchanged.
        let air = net.sim.air_log();
        let from_kiss: Vec<_> = air.iter().filter(|f| f.src == k).collect();
        assert_eq!(from_kiss.len(), 1);
        assert_eq!(from_kiss[0].bytes, advert);
        // The companion added the contact: a push carries the host's key.
        let hk = host.identity().pub_key;
        let told = net.inbox[c]
            .iter()
            .any(|f| matches!(f.first(), Some(0x80 | 0x8A)) && f.windows(32).any(|w| w == hk));
        assert!(told, "the companion app was told about the new contact");
        // The repeater heard it and passed it on (it is a flood, so it repeats it).
        let repeated = air.iter().any(|f| {
            f.src == r
                && ptype(&f.bytes) == PAYLOAD_TYPE_ADVERT
                && f.bytes.len() >= advert.len()
                && f.bytes.windows(32).any(|w| w == hk)
        });
        assert!(repeated, "the repeater re-sent the advert");
        // A second DATA frame right after is a fresh transmission.
        let advert2 = signed_advert_typed(&host, ROUTE_TYPE_FLOOD, ADV_TYPE_CHAT, b"host2");
        net.sim.kiss_send(k, CMD_DATA, &advert2).expect("send");
        net.run(15_000);
        assert_eq!(net.sim.air_log().iter().filter(|f| f.src == k).count(), 2);
    });
}

#[test]
fn k3_rx_of_companion_traffic_is_data_then_meta_with_report_on_and_data_only_when_off() {
    big_stack(|| {
        let (mut net, k, _r, c) = world();
        net.sim.run_for(100);
        // Report on (default): the on-air frame, then [snr*4][rssi].
        net.advert(c, true);
        net.run(15_000);
        let sent: Vec<_> = net
            .sim
            .air_log()
            .into_iter()
            .filter(|f| f.src == c)
            .collect();
        assert!(!sent.is_empty());
        let frames = net.sim.kiss_recv(k);
        assert_eq!(frames[0], (CMD_DATA, sent[0].bytes.clone()));
        // Link: snr 8 dB (x4), rssi -80 dBm.
        assert_eq!(
            frames[1],
            (
                CMD_SETHARDWARE,
                vec![HW_RESP_RX_META, 32, (-80i8).cast_unsigned()]
            )
        );
        let first_round = frames.iter().filter(|f| f.0 == CMD_DATA).count();
        assert!(first_round >= 1);

        // Report off: DATA only.
        net.sim
            .kiss_send(k, CMD_SETHARDWARE, &[HW_CMD_SET_SIGNAL_REPORT, 0])
            .expect("send");
        net.sim.run_for(50);
        net.sim.kiss_recv(k);
        net.advert(c, true);
        net.run(15_000);
        let frames = net.sim.kiss_recv(k);
        assert!(frames.iter().any(|f| f.0 == CMD_DATA));
        assert!(
            frames.iter().all(|f| f.0 == CMD_DATA),
            "no RX_META: {} frames",
            frames.len()
        );
    });
}

#[test]
fn k4_backpressure_defers_output_holds_input_and_loses_no_rx() {
    big_stack(|| {
        let (mut net, k, _r, c) = world();
        net.sim.run_for(100);
        // The host stops reading: two pings fill the two-frame queue and the third is held back
        // (input is not decoded while the output queue is full; ZephCore dropped it with a busy
        // error).
        net.sim.set_console_stall(k, true);
        for _ in 0..3 {
            net.sim
                .kiss_send(k, CMD_SETHARDWARE, &[HW_CMD_PING])
                .expect("send");
        }
        // Traffic arrives meanwhile; it stays in the radio, not in the modem.
        net.advert(c, true);
        net.run(15_000);
        assert!(
            net.sim.kiss_recv(k).is_empty(),
            "nothing reaches a host that does not read"
        );
        // The host reads again: the queued replies, the held ping's reply, then the held RX.
        net.sim.set_console_stall(k, false);
        net.sim.run_for(500);
        let frames = net.sim.kiss_recv(k);
        let ping = (CMD_SETHARDWARE, vec![hw_resp(HW_CMD_PING)]);
        assert_eq!(&frames[..3], &[ping.clone(), ping.clone(), ping]);
        let sent = net
            .sim
            .air_log()
            .into_iter()
            .find(|f| f.src == c)
            .expect("the companion's advert");
        assert_eq!(frames[3], (CMD_DATA, sent.bytes), "no RX lost");
        assert_eq!(frames[4].1[0], HW_RESP_RX_META);
        // A second DATA frame while one is pending is TX_BUSY; the first still goes out.
        let a = vec![0xAB; 30];
        net.sim.kiss_send(k, CMD_DATA, &a).expect("send");
        net.sim.kiss_send(k, CMD_DATA, &[1]).expect("send");
        net.sim.run_for(50);
        assert_eq!(
            net.sim.kiss_recv(k),
            [(CMD_SETHARDWARE, vec![HW_RESP_ERROR, HW_ERR_TX_BUSY])]
        );
    });
}

#[test]
fn k5_listen_before_talk_refusals_end_in_tx_done_zero() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let k = sim
            .add_node(NodeSpec::new("kiss", RoleKind::Kiss).seed(5))
            .expect("kiss");
        configure_radio(&mut sim, k, em_host::medium::default_modem());
        // A jammer that never listens first keeps the channel busy with full-size frames.
        let jam = Pc::new(&mut sim, "jam", 77, &[k]);
        sim.probe(jam.node).expect("probe").listen_first = false;
        for _ in 0..12 {
            jam.send(&mut sim, &[0x5A; 255]);
        }
        sim.run_for(100);
        sim.kiss_send(k, CMD_DATA, &[1, 2, 3]).expect("send");
        let mut result = None;
        sim.run_until(60_000, |s| {
            for f in s.kiss_recv(k) {
                if f == (CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 0]) {
                    result = Some(s.now_ms());
                }
            }
            result.is_some()
        });
        assert!(result.is_some(), "TX_DONE(0) after the retries ran out");
        assert!(
            sim.air_log().iter().all(|f| f.src != k),
            "nothing of the modem's went on air"
        );
        // The modem is free again: a frame sent once the channel is quiet goes out.
        sim.run_for(60_000);
        sim.kiss_recv(k);
        sim.kiss_send(k, CMD_DATA, &[9, 9]).expect("send");
        sim.run_for(10_000);
        let out = sim.kiss_recv(k);
        assert!(
            out.contains(&(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 1])),
            "{out:?}"
        );
        assert!(
            sim.air_log()
                .iter()
                .any(|f| f.src == k && f.bytes == [9, 9])
        );
    });
}

#[test]
fn the_raw_tcp_console_carries_kiss_both_ways() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let k = sim
            .add_node(NodeSpec::new("kiss", RoleKind::Kiss).seed(5).kiss(0))
            .expect("kiss");
        let addr = sim.kiss_addr(k).expect("raw TCP console");
        assert!(addr.ip().is_loopback(), "loopback by default");
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_millis(20)))
            .expect("timeout");
        s.set_nodelay(true).expect("nodelay");
        // PING over the socket, answered over the socket.
        let mut out = [0u8; 16];
        let n = encode(CMD_SETHARDWARE, &[HW_CMD_PING], &mut out);
        s.write_all(&out[..n]).expect("write");
        let mut dec = KissDecoder::new();
        let mut got = Vec::new();
        let end = Instant::now() + Duration::from_secs(5);
        while got.is_empty() && Instant::now() < end {
            sim.run_for(10);
            let mut buf = [0u8; 64];
            if let Ok(n) = s.read(&mut buf) {
                for &b in &buf[..n] {
                    if let Some(f) = dec.push(b) {
                        got.push((f.type_byte, f.data.to_vec()));
                    }
                }
            }
        }
        assert_eq!(got, [(CMD_SETHARDWARE, vec![hw_resp(HW_CMD_PING)])]);
        // A frame split over two writes is reassembled.
        let n = encode(CMD_SETHARDWARE, &[HW_CMD_GET_VERSION], &mut out);
        s.write_all(&out[..3]).expect("write");
        sim.run_for(10);
        s.write_all(&out[3..n]).expect("write");
        got.clear();
        let end = Instant::now() + Duration::from_secs(5);
        while got.is_empty() && Instant::now() < end {
            sim.run_for(10);
            let mut buf = [0u8; 64];
            if let Ok(n) = s.read(&mut buf) {
                for &b in &buf[..n] {
                    if let Some(f) = dec.push(b) {
                        got.push((f.type_byte, f.data.to_vec()));
                    }
                }
            }
        }
        assert_eq!(
            got,
            [(
                CMD_SETHARDWARE,
                vec![hw_resp(HW_CMD_GET_VERSION), KISS_FIRMWARE_VERSION, 0]
            )]
        );
        // kiss=PORT on a node that is not a KISS modem is refused.
        let bad = sim.add_node(NodeSpec::new("rep", RoleKind::Repeater).seed(6).kiss(0));
        assert!(bad.is_err());
    });
}
