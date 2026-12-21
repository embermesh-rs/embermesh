//! The medium: airtime, half-duplex, collisions, loss, listen-before-talk, determinism.

mod common;

use common::*;
use em_host::SimConfig;
use em_host::medium::Fate;
use embermesh::effects::ModemConfig;
use meshcore::radio::TxOutcome;

/// A bare `SimRadio` starts with the transmit gate closed, like the real radio; these tests are
/// about the medium, not the guard.
fn open_gate(r: &em_host::SimRadio) {
    use embermesh::radio_ctl::RadioCtl;
    r.ctl().set_tx_gate(embermesh::tx_guard::TxGate::Open);
}

#[test]
fn airtime_and_delivery_at_tx_end() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link(a, b, good()).unwrap();
    sim.probe_send(a, &frame(7, 20)).unwrap();
    let air = airtime(20);
    assert!(air > 50, "SF8/62.5k airtime is long: {air}");

    sim.run_for(air - 1);
    assert!(sim.probe(b).unwrap().take_heard().is_empty());
    assert!(sim.probe(a).unwrap().take_outcomes().is_empty());

    sim.run_for(1);
    let heard = sim.probe(b).unwrap().take_heard();
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0].at_ms, air as u32);
    assert_eq!(heard[0].bytes, frame(7, 20));
    assert_eq!(heard[0].meta.rssi_dbm, -80);
    assert_eq!(heard[0].meta.snr_q4, 32);
    let out = sim.probe(a).unwrap().take_outcomes();
    assert_eq!(out.len(), 1);
    assert_eq!(
        out[0].1,
        TxOutcome::Sent {
            airtime_ms: air as u32
        }
    );

    let log = sim.air_log();
    assert_eq!(log.len(), 1);
    assert_eq!((log[0].start_ms, log[0].end_ms), (0, air));
    assert_eq!(fates(&log, 0), vec![(b, Fate::Delivered)]);
}

#[test]
fn only_identical_modem_params_are_heard() {
    for tweak in 0..4 {
        let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        sim.link(a, b, good()).unwrap();
        let mut m = em_host::medium::default_modem();
        match tweak {
            0 => m.freq_mhz += 0.1,
            1 => m.bw_khz = 125.0,
            2 => m.sf = 9,
            _ => m.cr = 5,
        }
        sim.set_modem(b, m).unwrap();
        sim.probe_send(a, &frame(1, 10)).unwrap();
        sim.run_for(5000);
        assert!(
            sim.probe(b).unwrap().take_heard().is_empty(),
            "tweak {tweak}"
        );
        assert!(sim.air_log()[0].heard.is_empty());
        // The sender still completes.
        assert_eq!(sim.probe(a).unwrap().take_outcomes().len(), 1);
    }
}

#[test]
fn modem_change_applies_to_both_ends() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link(a, b, good()).unwrap();
    let m = ModemConfig {
        freq_mhz: 910.525,
        bw_khz: 250.0,
        sf: 10,
        cr: 5,
    };
    sim.set_modem(a, m).unwrap();
    sim.set_modem(b, m).unwrap();
    sim.probe_send(a, &frame(1, 10)).unwrap();
    sim.run_for(5000);
    assert_eq!(sim.probe(b).unwrap().take_heard().len(), 1);
}

#[test]
fn half_duplex_node_hears_nothing_while_sending() {
    // b -> c, a -> b only: a cannot hear b, so it starts sending while b is on air.
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b", "c"]);
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    sim.link_oneway(a, b, good()).unwrap();
    sim.link_oneway(b, c, good()).unwrap();
    sim.probe_send(b, &frame(2, 30)).unwrap();
    sim.run_for(1);
    sim.probe_send(a, &frame(1, 30)).unwrap();
    sim.run_for(5000);
    assert!(sim.probe(b).unwrap().take_heard().is_empty());
    assert_eq!(sim.probe(c).unwrap().take_heard().len(), 1);
    let log = sim.air_log();
    assert_eq!(log.len(), 2);
    assert_eq!(fates(&log, 0), vec![(c, Fate::Delivered)]);
    assert_eq!(fates(&log, 1), vec![(b, Fate::HalfDuplex)]);
}

#[test]
fn radio_is_not_receiving_while_it_transmits() {
    use meshcore::radio::Radio;
    let clock = em_host::SimClock::new(0);
    let medium = em_host::Medium::new_ref(clock.clone(), 1);
    let mut ra = em_host::SimRadio::attach(&medium);
    let mut rb = em_host::SimRadio::attach(&medium);
    open_gate(&ra);
    open_gate(&rb);
    let (a, b) = (ra.id(), rb.id());
    medium.borrow_mut().set_link(a, b, good());
    medium.borrow_mut().set_link(b, a, good());
    assert!(!rb.is_receiving());
    ra.start_send_raw(&[1; 10]).unwrap();
    assert!(ra.is_tx_active() && !ra.is_in_recv_mode());
    assert!(rb.is_receiving(), "audible frame on air");
    assert!(!ra.is_receiving(), "a transmitter is not receiving");
    // A second start while transmitting is refused.
    assert_eq!(
        ra.start_send_raw(&[2]),
        Err(meshcore::radio::TxStartError::Busy)
    );
    clock.advance_to(airtime(10));
    medium.borrow_mut().finish_due();
    assert!(!rb.is_receiving());
    assert!(!ra.is_tx_active());
    assert_eq!(
        ra.take_send_outcome(),
        Some(TxOutcome::Sent {
            airtime_ms: airtime(10) as u32
        })
    );
    assert_eq!(ra.take_send_outcome(), None, "one-shot");
    let mut buf = [0u8; 255];
    assert_eq!(rb.recv_raw(&mut buf).map(|m| m.len), Some(10));
    assert_eq!(rb.recv_raw(&mut buf), None);
    // Oversize and empty frames.
    assert_eq!(
        ra.start_send_raw(&[0; 256]),
        Err(meshcore::radio::TxStartError::TooLong)
    );
    ra.start_send_raw(&[]).unwrap();
    assert_eq!(ra.take_send_outcome(), Some(TxOutcome::Failed));
}

#[test]
fn inaudible_frames_do_not_make_the_channel_busy() {
    use meshcore::radio::Radio;
    let clock = em_host::SimClock::new(0);
    let medium = em_host::Medium::new_ref(clock, 1);
    let mut ra = em_host::SimRadio::attach(&medium);
    let mut rb = em_host::SimRadio::attach(&medium);
    open_gate(&ra);
    open_gate(&rb);
    medium.borrow_mut().set_link(ra.id(), rb.id(), good());
    // b -> a does not exist: a sending does not block b hearing... and b's send is not refused.
    rb.start_send_raw(&[1; 10]).unwrap();
    ra.start_send_raw(&[2; 10]).unwrap();
    assert!(ra.is_tx_active());
    assert_eq!(ra.take_send_outcome(), None);
    assert!(!ra.is_receiving());
}

#[test]
fn lbt_refusal_when_the_channel_is_busy() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link(a, b, good()).unwrap();
    sim.probe(b).unwrap().listen_first = false;
    sim.probe_send(a, &frame(1, 40)).unwrap();
    sim.run_for(1);
    sim.probe_send(b, &frame(2, 10)).unwrap();
    sim.run_for(1);
    let out = sim.probe(b).unwrap().take_outcomes();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].1, TxOutcome::LbtRefused);
    assert_eq!(sim.air_log().len(), 1, "nothing went on air");
    sim.run_for(10_000);
    // The probe retries until the channel is free; b's frame goes out after a's ends.
    let log = sim.air_log();
    assert_eq!(log.len(), 2);
    assert_eq!(log[1].src, b);
    assert!(log[1].start_ms >= log[0].end_ms);
    // a heard b only after a finished sending: a was transmitting, so no overlap issue.
    assert_eq!(fates(&log, 1), vec![(a, Fate::Delivered)]);
}

#[test]
fn listening_probe_defers_instead_of_being_refused() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link(a, b, good()).unwrap();
    sim.probe_send(a, &frame(1, 40)).unwrap();
    sim.run_for(1);
    sim.probe_send(b, &frame(2, 10)).unwrap();
    sim.run_for(10_000);
    assert!(
        sim.probe(b)
            .unwrap()
            .take_outcomes()
            .iter()
            .all(|o| matches!(o.1, TxOutcome::Sent { .. }))
    );
    let log = sim.air_log();
    assert_eq!(log.len(), 2);
    assert!(log[1].start_ms >= log[0].end_ms);
}

#[test]
fn hidden_nodes_collide_and_capture_follows_6_db() {
    // (rssi of a at b, rssi of c at b, expected fates of a's and c's frames at b)
    let cases = [
        (-80, -80, Fate::Collided, Fate::Collided),
        (-80, -85, Fate::Collided, Fate::Collided),
        (-80, -86, Fate::Delivered, Fate::Collided),
        (-90, -80, Fate::Collided, Fate::Delivered),
    ];
    for (ra, rc, fa, fc) in cases {
        let (mut sim, ids) = probes(SimConfig::default(), &["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        sim.link(a, b, with_rssi(ra)).unwrap();
        sim.link(c, b, with_rssi(rc)).unwrap();
        sim.probe_send(a, &frame(1, 30)).unwrap();
        sim.probe_send(c, &frame(2, 30)).unwrap();
        sim.run_for(10_000);
        let log = sim.air_log();
        assert_eq!(log.len(), 2, "hidden nodes both transmit");
        assert_eq!(fates(&log, 0), vec![(b, fa)], "case {ra}/{rc}");
        assert_eq!(fates(&log, 1), vec![(b, fc)], "case {ra}/{rc}");
        let heard = sim.probe(b).unwrap().take_heard();
        let want = usize::from(fa == Fate::Delivered) + usize::from(fc == Fate::Delivered);
        assert_eq!(heard.len(), want);
    }
}

#[test]
fn collisions_can_be_switched_off() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b", "c"]);
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    sim.link(a, b, good()).unwrap();
    sim.link(c, b, good()).unwrap();
    sim.medium().borrow_mut().collisions = false;
    sim.probe_send(a, &frame(1, 30)).unwrap();
    sim.probe_send(c, &frame(2, 30)).unwrap();
    sim.run_for(10_000);
    assert_eq!(sim.probe(b).unwrap().take_heard().len(), 2);
}

#[test]
fn non_overlapping_frames_do_not_collide() {
    let (mut sim, ids) = probes(SimConfig::default(), &["a", "b", "c"]);
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    sim.link(a, b, good()).unwrap();
    sim.link(c, b, good()).unwrap();
    sim.probe_send(a, &frame(1, 10)).unwrap();
    sim.run_for(airtime(10));
    sim.probe_send(c, &frame(2, 10)).unwrap();
    sim.run_for(5000);
    assert_eq!(sim.probe(b).unwrap().take_heard().len(), 2);
}

fn loss_run(loss: f32, seed: u64, frames: usize) -> usize {
    let cfg = SimConfig {
        seed,
        ..SimConfig::default()
    };
    let (mut sim, ids) = probes(cfg, &["a", "b"]);
    let (a, b) = (ids[0], ids[1]);
    sim.link_oneway(a, b, em_host::LinkParams { loss, ..good() })
        .unwrap();
    for i in 0..frames {
        sim.probe_send(a, &frame(i as u8, 5)).unwrap();
    }
    sim.run_for(frames as u64 * (airtime(5) + 5) + 1000);
    assert_eq!(sim.air_log().len(), frames);
    sim.probe(b).unwrap().take_heard().len()
}

#[test]
fn bernoulli_loss() {
    assert_eq!(loss_run(0.0, 1, 50), 50);
    assert_eq!(loss_run(1.0, 1, 50), 0);
    let n = loss_run(0.5, 1, 400);
    assert!((140..=260).contains(&n), "{n} of 400 delivered at loss 0.5");
    assert_eq!(loss_run(0.5, 1, 400), n, "same seed, same result");
    assert_ne!(loss_run(0.5, 2, 400), n, "another seed differs");
}

fn scenario(seed: u64) -> Vec<em_host::medium::AirFrame> {
    let cfg = SimConfig {
        seed,
        ..SimConfig::default()
    };
    let (mut sim, ids) = probes(cfg, &["a", "b", "c"]);
    let lossy = em_host::LinkParams {
        loss: 0.3,
        ..good()
    };
    sim.link(ids[0], ids[1], lossy).unwrap();
    sim.link(ids[2], ids[1], lossy).unwrap();
    for round in 0..20u8 {
        sim.probe_send(ids[0], &frame(round, 12)).unwrap();
        sim.run_for(500);
        sim.probe_send(ids[2], &frame(round, 20)).unwrap();
        sim.run_for(500);
    }
    sim.air_log()
}

#[test]
fn same_seed_gives_identical_air_log() {
    let a = scenario(42);
    assert!(a.len() >= 20);
    assert!(a.iter().any(|f| f.heard.iter().any(|h| h.1 == Fate::Lost)));
    assert!(
        a.iter()
            .any(|f| f.heard.iter().any(|h| h.1 == Fate::Delivered))
    );
    assert_eq!(a, scenario(42));
    assert!(a != scenario(43));
}

#[test]
fn packet_score_follows_upstream() {
    use meshcore::radio::Radio;
    let medium = em_host::Medium::new_ref(em_host::SimClock::new(0), 1);
    let r = em_host::SimRadio::attach(&medium); // SF8: threshold -10 dB
    assert_eq!(r.packet_score(-10.5, 20), 0.0);
    let s = r.packet_score(0.0, 128);
    assert!(
        (s - (10.0 / 10.0) * (1.0 - 128.0 / 256.0)).abs() < 1e-6,
        "{s}"
    );
    assert_eq!(r.packet_score(30.0, 0), 1.0);
}

/// `n` bare radios with open gates, every pair linked both ways.
fn radios(
    clock: &em_host::SimClock,
    n: usize,
) -> (em_host::medium::MediumRef, Vec<em_host::SimRadio>) {
    let medium = em_host::Medium::new_ref(clock.clone(), 1);
    let radios: Vec<_> = (0..n).map(|_| em_host::SimRadio::attach(&medium)).collect();
    for r in &radios {
        open_gate(r);
        for o in &radios {
            if r.id() != o.id() {
                medium.borrow_mut().set_link(r.id(), o.id(), good());
            }
        }
    }
    (medium, radios)
}

#[test]
fn reception_ends_are_counted_on_the_nodes_clock() {
    use em_host::medium::{LinkParams, WAKE_RX};
    use meshcore::radio::Radio;
    // The nodes' clock wraps during the first frame.
    let clock = em_host::SimClock::new(u32::MAX - 5);
    let (medium, mut r) = radios(&clock, 2);
    let (a, b) = (r[0].id(), r[1].id());
    assert_eq!((r[1].rx_end_seq(), r[1].last_rx_end_ms()), (0, 0));

    let mut end = 0;
    let mut send = |r: &mut Vec<em_host::SimRadio>| {
        r[0].start_send_raw(&[1; 10]).unwrap();
        end += airtime(10);
        // Collected late: the stamp is the frame's end, not the time it was noticed.
        clock.advance_to(end + 3);
        medium.borrow_mut().finish_due();
        let at = clock.wrap(end);
        end += 3;
        at
    };
    let at = send(&mut r);
    assert_eq!((r[1].rx_end_seq(), r[1].last_rx_end_ms()), (1, at));
    assert_eq!(at, airtime(10) as u32 - 6, "wrapped");
    // The sender received nothing.
    assert_eq!((r[0].rx_end_seq(), r[0].last_rx_end_ms()), (0, 0));

    // A frame with a CRC error ends a reception, and wakes the node.
    medium.borrow_mut().take_wake(b);
    medium.borrow_mut().set_corrupt(a, b, 1.0);
    let at = send(&mut r);
    assert_eq!((r[1].rx_end_seq(), r[1].last_rx_end_ms()), (2, at));
    assert_eq!(medium.borrow_mut().take_wake(b), WAKE_RX);

    // One the link lost does not.
    medium.borrow_mut().set_corrupt(a, b, 0.0);
    medium.borrow_mut().set_link(
        a,
        b,
        LinkParams {
            loss: 1.0,
            ..good()
        },
    );
    send(&mut r);
    assert_eq!((r[1].rx_end_seq(), r[1].last_rx_end_ms()), (2, at));

    // A reboot starts afresh.
    medium.borrow_mut().reset_radio(b);
    assert_eq!((r[1].rx_end_seq(), r[1].last_rx_end_ms()), (0, 0));
}

#[test]
fn a_send_without_lbt_skips_the_check_but_not_a_reception() {
    use meshcore::radio::{Radio, TxStartError};
    let clock = em_host::SimClock::new(0);
    let (medium, mut r) = radios(&clock, 2);
    let b = r[1].id();
    medium.borrow_mut().set_cad_jammed(b, true);
    assert!(!r[1].is_receiving(), "nothing it could receive");
    r[1].start_send_raw(&[2; 10]).unwrap();
    assert_eq!(r[1].take_send_outcome(), Some(TxOutcome::LbtRefused));

    // A frame arriving refuses both.
    r[0].start_send_raw(&[1; 10]).unwrap();
    clock.advance_to(1);
    r[1].start_send_raw_no_lbt(&[2; 10]).unwrap();
    assert_eq!(r[1].take_send_outcome(), Some(TxOutcome::LbtRefused));

    clock.advance_to(airtime(10));
    medium.borrow_mut().finish_due();
    r[1].start_send_raw_no_lbt(&[2; 10]).unwrap();
    assert!(r[1].is_tx_active());
    assert_eq!(medium.borrow().air_log().len(), 2);

    // The transmit gate still applies.
    let mut c = em_host::SimRadio::attach(&medium);
    assert_eq!(c.start_send_raw_no_lbt(&[3]), Err(TxStartError::Blocked));
}

#[test]
fn starts_within_one_slot_overlap_when_the_cad_window_is_on() {
    use meshcore::radio::Radio;
    for (window, delay, overlap) in [(false, 1, false), (true, 0, true), (true, 1, true)] {
        let clock = em_host::SimClock::new(0);
        let (medium, mut r) = radios(&clock, 3);
        medium.borrow_mut().cad_window = window;
        // SF8 at 62.5 kHz: 4 symbols of 4.096 ms plus 3 ms.
        assert_eq!(r[0].lbt_slot_ms(), 20);
        r[0].start_send_raw(&[1; 30]).unwrap();
        // `delay` 1: the last millisecond of the slot (without a window, any time is late).
        clock.advance_to(delay * 19);
        r[1].start_send_raw(&[2; 30]).unwrap();
        assert_eq!(r[1].is_tx_active(), overlap, "window {window}, {delay}");
        // From one slot on, the first frame is noticed.
        clock.advance_to(20);
        assert!(r[2].is_receiving());
        r[2].start_send_raw(&[3; 30]).unwrap();
        assert_eq!(r[2].take_send_outcome(), Some(TxOutcome::LbtRefused));

        clock.advance_to(5000);
        medium.borrow_mut().finish_due();
        let fate = if overlap {
            Fate::Collided
        } else {
            Fate::Delivered
        };
        let log = medium.borrow().air_log().to_vec();
        assert!(fates(&log, 0).contains(&(r[2].id(), fate)));
        // Both collided frames end as receptions with an error.
        assert_eq!(r[2].rx_end_seq(), log.len() as u32);
    }
}
