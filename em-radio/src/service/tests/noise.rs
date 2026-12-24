//! The noise-floor sampler and what hangs on it: the AGC reset and the interference check.

use super::*;

/// The role's maintenance once per second for `secs` seconds, from the mesh clock `now`; returns
/// the clock after it.
async fn maintain(port: &mut RadioPort, mut now: u32, secs: u32) -> u32 {
    for _ in 0..secs {
        if port.ms_until_maintenance(now) == Some(0) {
            port.maintenance(now);
        }
        // Room for a sample that is read twice.
        for _ in 0..40 {
            advance_ms(1);
            yield_now().await;
        }
        advance_ms(960);
        now = now.wrapping_add(1_000);
    }
    now
}

/// The SX126x keeps HEADER_ERR in its status until the next good frame or transmit.
#[test]
fn a_header_error_left_in_the_status_does_not_stop_the_floor() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -110);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        advance_ms(1);
        let now = maintain(&mut port, 0, 60).await;
        assert_eq!(port.noise_floor(), -110);
        {
            let mut st = fake.st();
            st.polled = Irq::PREAMBLE_DETECTED | Irq::HEADER_ERR;
            st.rssi = -100;
        }
        // Shorter than the silence before an AGC reset, which would clear the status.
        maintain(&mut port, now, 9 * 60).await;
        assert_eq!(fake.st().polled, Irq::HEADER_ERR);
        // Within the estimator's 3 dB dead zone.
        assert!(
            (-103..=-100).contains(&port.noise_floor()),
            "{}",
            port.noise_floor()
        );
    });
}

/// A receiver that goes deaf after a damaged header is still found and reset.
#[test]
fn a_header_error_left_in_the_status_does_not_stop_the_agc_reset() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -110);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        advance_ms(1);
        fake.st().polled = Irq::HEADER_ERR;
        maintain(&mut port, 0, 11 * 60).await;
        assert_eq!(fake.count("agc_reset"), 1);
    });
}

/// A frame in progress still stops a burst, with an old header error beside it.
#[test]
fn a_frame_in_progress_still_stops_the_burst() {
    for sign in [
        Irq::PREAMBLE_DETECTED,
        Irq::SYNC_WORD_VALID,
        Irq::HEADER_VALID,
        Irq::RX_DONE,
    ] {
        let _c = clock();
        let Rig {
            fake,
            shared,
            mut service,
            ..
        } = rig_with(|s| s.rssi = -110);
        block_on(async {
            assert!(service.bring_up().await);
            service.stage = Stage::Initialised;
            service.reconfigure(false).await;
            assert!(service.rx_armed);
            advance_ms(1);
            fake.st().polled = sign | Irq::HEADER_ERR;
            assert_eq!(
                service.floor_burst(false).await,
                Burst::Abandoned { active: true },
                "{sign:?}"
            );
        });
        assert_eq!(fake.count("rssi"), 0);
        assert_eq!(shared.noise_floor.load(Ordering::Relaxed), 0);
    }
}

/// Lets the service run for `ms` ms in steps short enough for the RSSI start-up.
async fn run_ms(ms: u64) {
    for _ in 0..ms * 20 {
        MockDriver::get().advance(Duration::from_micros(50));
        yield_now().await;
    }
}

/// With `rxduty` on every sample starts the receiver, and must wait out the RSSI start-up.
#[test]
fn a_floor_sample_from_duty_cycle_waits_for_the_rssi_to_climb() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| {
        s.rssi = -104;
        s.slow_rssi = true;
    });
    drive(service, async {
        port.control().set_rx_duty_cycle(true);
        until("dc", || port.control().rx_duty_cycle_active()).await;
        let mut now = 0;
        for i in 0..40 {
            port.maintenance(now);
            run_ms(25).await;
            assert_eq!(port.noise_floor(), -104, "sample {i}");
            assert!(port.control().rx_duty_cycle_active());
            now += NOISE_FLOOR_INTERVAL_MS;
        }
        // The seed is read twice, the others once: they waited long enough the first time.
        assert_eq!(fake.count("rssi"), 41 * 8);
    });
}

/// In continuous receive a sample can land just after the receiver started, as after a transmit.
#[test]
fn a_floor_sample_during_the_rssi_start_up_is_taken_again() {
    for bw_hz in [62_500, 125_000, 250_000] {
        let _c = clock();
        let Rig {
            fake,
            service,
            mut port,
            ..
        } = rig_with(|s| {
            s.rssi = -104;
            s.slow_rssi = true;
        });
        port.control()
            .set_modem_config(ModemConfig { bw_hz, ..modem(8) });
        drive(service, async {
            until("ready", || port.is_radio_ready()).await;
            let mut now = 0;
            for i in 0..20 {
                port.recover_rx_state();
                until("rx", || port.is_in_recv_mode()).await;
                let reads = fake.count("rssi");
                MockDriver::get().advance(Duration::from_micros(300));
                port.maintenance(now);
                run_ms(15).await;
                assert_eq!(port.noise_floor(), -104, "{bw_hz} Hz, sample {i}");
                assert_eq!(fake.count("rssi") - reads, 16, "{bw_hz} Hz, sample {i}");
                now += NOISE_FLOOR_INTERVAL_MS;
            }
        });
    }
}

/// A quieter channel reads low twice, and the floor follows it.
#[test]
fn the_floor_follows_a_quieter_channel() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -100);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        advance_ms(1);
        let now = maintain(&mut port, 0, 3 * 60).await;
        assert_eq!(port.noise_floor(), -100);
        fake.st().rssi = -115;
        maintain(&mut port, now, 9 * 60).await;
        assert!(
            (-115..=-112).contains(&port.noise_floor()),
            "{}",
            port.noise_floor()
        );
    });
}

/// A reading below the thermal noise measures nothing: the floor keeps its value and the next
/// sample comes after 5 s. A receiver that reads nothing else and hears nothing is still reset.
#[test]
fn readings_below_the_thermal_noise_do_not_move_the_floor_but_show_a_deaf_receiver() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -104);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        advance_ms(1);
        let now = maintain(&mut port, 0, 60).await;
        assert_eq!(port.noise_floor(), -104);
        let inst = port.control().last_rssi_inst();
        fake.st().rssi = -127;
        // The next is due at once.
        port.maintenance(now);
        run_ms(15).await;
        assert_eq!(port.noise_floor(), -104);
        assert_eq!(port.control().last_rssi_inst(), inst);
        assert_eq!(port.ms_until_maintenance(now), Some(5_000));
        maintain(&mut port, now, 11 * 60).await;
        assert_eq!(port.noise_floor(), -104);
        assert_eq!(fake.count("agc_reset"), 1);
    });
}

/// A frame that ends while the second reading waits stops it, and is taken right after the wait.
#[test]
fn the_second_reading_gives_way_to_a_frame() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -104);
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        advance_ms(1);
        port.maintenance(0);
        until_advancing("first burst", || fake.count("rssi") == 8).await;
        fake.deliver(&[1, 2, 3], -90, 20);
        run_ms(11).await;
        assert_eq!(port.stats().recv, 1);
        // Not a sample: the seed was not confirmed.
        assert_eq!(fake.count("rssi"), 8);
        assert_eq!(port.noise_floor(), 0);
        assert_eq!(port.ms_until_maintenance(0), Some(5_000));
    });
}

// --- the interference check -------------------------------------------------

/// While `int.thresh` holds the transmits, the floor is still measured and a deaf receiver reset.
#[test]
fn held_transmits_stop_neither_the_floor_nor_the_agc_reset() {
    let _c = clock();
    let Rig {
        fake,
        shared,
        mut service,
        mut port,
        ..
    } = rig_with(|s| s.rssi = -110);
    block_on(async {
        assert!(service.bring_up().await);
        service.stage = Stage::Initialised;
        service.reconfigure(false).await;
        service.floor.update(-110, -126);
        port.trigger_noise_floor_calibrate(14);
        advance_ms(AGC_IDLE_RESET_MS);
        fake.st().rssi = -60;
        assert!(service.busy_now().await);
        assert!(shared.rx_busy.load(Ordering::Relaxed));

        service.agc = AgcWatch {
            last_activity: Some(Instant::from_ticks(0)),
            frozen: AGC_STUCK_RSSI_SAMPLES,
            ..AgcWatch::default()
        };
        service.maintenance().await;
        assert_eq!(fake.count("agc_reset"), 1);
        service.requested_agc_reset().await;
        assert_eq!(fake.count("agc_reset"), 2);

        advance_ms(1);
        let sample = async {
            loop {
                yield_now().await;
                advance_ms(1);
            }
        };
        assert!(matches!(
            select(service.sample_noise_floor(), sample).await,
            Either::First(())
        ));
        // The second sample of the warm-up weighs as much as the first.
        assert_eq!(shared.noise_floor.load(Ordering::Relaxed), -85);
        // Still held, once the RSSI has climbed again after the resets.
        advance_ms(10);
        fake.st().rssi = -20;
        assert!(service.busy_now().await);
    });
}

/// Noise above `int.thresh` does not keep a duty-cycled receiver on after a floor sample.
#[test]
fn the_interference_threshold_does_not_stop_duty_cycle() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|s| s.rssi = -110);
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        port.trigger_noise_floor_calibrate(5);
        port.maintenance(0);
        run_ms(30).await;
        assert_eq!(port.noise_floor(), -110);
        fake.st().rssi = -90;
        port.maintenance(NOISE_FLOOR_INTERVAL_MS);
        run_ms(30).await;
        assert!(port.noise_floor() > -110);
        assert!(port.control().rx_duty_cycle_active());
    });
}

/// A node on a quiet channel with `int.thresh` 14 and its floor measured; `then` runs with it.
/// The RSSI climbs as an SX126x's.
fn with_threshold(then: impl AsyncFnOnce(&Fake, &mut RadioPort)) {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = rig_with(|s| {
        s.rssi = QUIET;
        s.slow_rssi = true;
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        run_ms(10).await;
        port.maintenance(0);
        run_ms(25).await;
        assert_eq!(port.noise_floor(), QUIET);
        port.trigger_noise_floor_calibrate(14);
        then(&fake, &mut port).await;
    });
}

/// Hands a frame over and gives the service `ms` ms with it; what came of it, if it is over.
async fn send_for(port: &mut RadioPort, ms: u64) -> Option<TxOutcome> {
    port.start_send_raw(&[1, 2, 3]).unwrap();
    run_ms(ms).await;
    port.take_send_outcome()
}

/// Noise that begins while the node sends, or while its radio restarts, holds the next transmit,
/// although the RSSI reads quiet on any channel until 8 ms after the receiver starts.
#[test]
fn the_rssi_start_up_lets_no_transmit_past_the_interference_check() {
    with_threshold(async |fake, port| {
        assert_eq!(send_for(port, 1).await, None);
        assert_eq!(fake.mode(), Mode::Tx);
        fake.st().rssi = -60;
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;
        assert_eq!(send_for(port, 11).await, Some(TxOutcome::Gated));

        port.recover_rx_state();
        assert_eq!(send_for(port, 11).await, Some(TxOutcome::Gated));

        // A poll of the gate waits as well.
        port.recover_rx_state();
        settle().await;
        port.is_receiving();
        run_ms(11).await;
        assert!(port.is_receiving());
        assert_eq!(fake.count("start_tx"), 1);
    });
}

/// Three failed checks at samples taken from the mesh clock `now` on, up to the receive start of the
/// restart they lead to, with no time passed since. Returns the clock for the next sample.
async fn restart_chip(fake: &Fake, port: &mut RadioPort, mut now: u32) -> u32 {
    let (restarts, starts) = (port.control().restarts().0, fake.count("start_rx"));
    fake.st().health = ChipHealth::Reset;
    while port.control().restarts().0 == restarts {
        port.maintenance(now);
        settle().await;
        now += NOISE_FLOOR_INTERVAL_MS;
    }
    until("rx", || fake.count("start_rx") > starts).await;
    assert!(port.is_radio_ready());
    now
}

/// A chip restart starts the receiver, whose RSSI then climbs from the bottom of the scale. The
/// transmit that is due at once waits for it and is held by the noise, and the sample that is due
/// with it takes no low reading into the floor.
#[test]
fn a_transmit_and_a_floor_sample_right_after_a_chip_restart_wait_for_the_rssi() {
    with_threshold(async |fake, port| {
        fake.st().rssi = -60;
        let now = restart_chip(fake, port, NOISE_FLOOR_INTERVAL_MS).await;
        // An SX126x keeps its floor: every sample in it follows a check that reads the settings.
        assert_eq!(port.noise_floor(), QUIET);
        let reads = fake.count("rssi");
        port.maintenance(now);
        assert_eq!(send_for(port, 9).await, None);
        assert_eq!(
            fake.count("rssi"),
            reads,
            "nothing is read during the climb"
        );
        run_ms(5).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));
        assert_eq!(fake.count("start_tx"), 0);
        // One burst of the noise: the second sample weighs as much as the first. The transmit, the
        // sample and the maintenance look at the threshold once each.
        assert_eq!(port.noise_floor(), -85);
        assert_eq!(fake.count("rssi"), reads + 3 + 8);
    });
    // The sample alone, during the climb: read again, and not taken for a quieter channel.
    with_threshold(async |fake, port| {
        let now = restart_chip(fake, port, NOISE_FLOOR_INTERVAL_MS).await;
        let reads = fake.count("rssi");
        MockDriver::get().advance(Duration::from_micros(300));
        port.maintenance(now);
        run_ms(15).await;
        assert_eq!(port.noise_floor(), QUIET);
        assert_eq!(fake.count("rssi"), reads + 2 + 16);
    });
}

/// A chip whose check reads no settings may have been sampled after a reset nobody noticed: its
/// floor starts again after the restart, with a seed that is read twice.
#[test]
fn a_chip_restart_starts_the_floor_again_where_the_check_reads_no_settings() {
    with_threshold(async |fake, port| {
        fake.st().reads_settings = false;
        let now = restart_chip(fake, port, NOISE_FLOOR_INTERVAL_MS).await;
        assert_eq!(port.noise_floor(), 0);
        MockDriver::get().advance(Duration::from_micros(300));
        port.maintenance(now);
        run_ms(15).await;
        assert_eq!(port.noise_floor(), QUIET);
        fake.st().rssi = -60;
        assert_eq!(send_for(port, 1).await, Some(TxOutcome::Gated));
    });
}

/// Equal readings counted before a restart say nothing about the fresh chip.
#[test]
fn a_chip_restart_clears_the_evidence_for_a_jammed_agc() {
    let _c = clock();
    let Rig {
        fake, mut service, ..
    } = rig();
    block_on(async {
        assert!(service.bring_up().await);
        service.stage = Stage::Initialised;
        service.reconfigure(false).await;
        advance_ms(AGC_IDLE_RESET_MS);
        service.agc = AgcWatch {
            last_activity: Some(Instant::from_ticks(0)),
            frozen: AGC_STUCK_RSSI_SAMPLES,
            ..AgcWatch::default()
        };
        service.restart(RadioFault::ChipReset).await;
        service.pursue().await;
        assert!(service.rx_armed);
        assert_eq!(service.rx_entry, Instant::now());
        service.maintenance().await;
        assert_eq!(fake.count("agc_reset"), 0);
    });
}

/// From duty cycle, a chip that fails its check is asked twice and not read, although a first sample
/// would be read twice.
#[test]
fn a_failed_check_from_duty_cycle_ends_the_sample() {
    let _c = clock();
    let Rig {
        fake,
        service,
        mut port,
        ..
    } = dc_rig(|_| {});
    drive(service, async {
        until("dc", || port.control().rx_duty_cycle_active()).await;
        fake.st().health = ChipHealth::NoAnswer;
        port.maintenance(0);
        run_ms(30).await;
        assert!(port.control().rx_duty_cycle_active());
        assert_eq!(port.control().restarts().0, 0);
    });
    assert_eq!((fake.count("check"), fake.count("rssi")), (2, 0));
}

/// The receive that a busy CAD probe goes on to is one the chip starts, with the same climb.
#[test]
fn the_receive_after_a_cad_probe_is_waited_for_too() {
    with_threshold(async |fake, port| {
        port.control().set_cad_config(probe_cfg(10));
        fake.st().probe.push_back(Ok(CadProbe::Busy));
        port.maintenance(NOISE_FLOOR_INTERVAL_MS);
        while fake.count("cad_probe") == 0 {
            run_ms(1).await;
        }
        fake.st().rssi = -60;
        assert_eq!(send_for(port, 11).await, Some(TxOutcome::Gated));
    });
}

/// The wait costs a transmit on a quiet channel at most 10 ms, right after the receiver started,
/// and nothing with the threshold off. A frame that begins meanwhile is not cut off.
#[test]
fn the_wait_for_the_rssi_is_short_and_sees_a_frame() {
    with_threshold(async |fake, port| {
        let restart = async |port: &mut RadioPort| {
            let n = fake.count("start_rx");
            port.recover_rx_state();
            until("rx", || fake.count("start_rx") > n).await;
        };

        restart(port).await;
        assert_eq!(send_for(port, 9).await, None);
        assert_eq!(fake.mode(), Mode::Rx);
        run_ms(1).await;
        assert_eq!(fake.mode(), Mode::Tx);
        fake.raise(Irq::TX_DONE);
        until("tx end", || !port.is_tx_active()).await;

        restart(port).await;
        assert_eq!(send_for(port, 5).await, None);
        fake.st().polled = Irq::PREAMBLE_DETECTED;
        run_ms(6).await;
        assert_eq!(port.take_send_outcome(), Some(TxOutcome::Gated));

        port.trigger_noise_floor_calibrate(0);
        restart(port).await;
        let at = Instant::now();
        port.start_send_raw(&[1]).unwrap();
        until("tx", || fake.mode() == Mode::Tx).await;
        assert_eq!(Instant::now(), at);
    });
}

/// A busy verdict nobody asks about again does not stand: ESP32 light sleep waits for it.
#[test]
fn sampling_and_maintenance_withdraw_an_old_busy_verdict() {
    for sample in [true, false] {
        with_threshold(async |fake, port| {
            let ctl = port.control();
            let busy = async |port: &mut RadioPort| {
                port.is_receiving();
                settle().await;
                assert!(ctl.is_busy());
            };
            let mut now = 0;
            // Asks for a sample when one is due, else for maintenance alone.
            let mut look = async |port: &mut RadioPort| {
                if sample {
                    now += NOISE_FLOOR_INTERVAL_MS;
                }
                port.maintenance(now);
                run_ms(25).await;
            };

            // Noise above the threshold: it stands while the noise lasts, and the floor is sampled
            // all the same.
            fake.st().rssi = -60;
            busy(port).await;
            look(port).await;
            assert!(ctl.is_busy(), "sample {sample}");
            assert_eq!(port.noise_floor() > QUIET, sample);
            fake.st().rssi = QUIET;
            look(port).await;
            assert!(!ctl.is_busy(), "sample {sample}");

            // A frame that got no further than its header: it stands for the longest a frame can
            // take, then it goes.
            fake.raise(Irq::HEADER_VALID);
            settle().await;
            look(port).await;
            assert!(ctl.is_busy(), "sample {sample}");
            advance_ms(u64::from(max_payload_ms(8, 62_500)));
            look(port).await;
            assert!(!ctl.is_busy(), "sample {sample}");
        });
    }
}

// Over the real dispatcher.

const QUIET: i16 = -110;

/// The roles' transmit policy, with `int.thresh`.
struct Policy {
    threshold: i16,
}

impl DispatchHandler for Policy {
    fn rx_delay_ms(&self, _score: f32, _airtime_ms: u32) -> u32 {
        0
    }
    fn cad_fail_retry_delay_ms(&self, _rng: &mut dyn Rng, slot_ms: u32) -> u32 {
        slot_ms.max(1) * 10
    }
    fn rx_stuck_duration_ms(&self, mtu_airtime_ms: u32) -> Option<u32> {
        Some((mtu_airtime_ms * 3).max(10_000))
    }
    fn lbt_ceiling_ms(&self) -> u32 {
        15_000
    }
    fn interference_threshold(&self) -> i16 {
        self.threshold
    }
    fn lbt_refusal(&self) -> LbtRefusal {
        LbtRefusal::Requeue
    }
    fn tx_starvation_ms(&self) -> Option<u32> {
        Some(60_000)
    }
    fn deadline_maintenance(&self) -> bool {
        true
    }
    fn on_recv(&mut self, _io: &mut DispatchIo<'_>, _pkt: &mut Packet) -> RecvAction {
        RecvAction::Release
    }
}

/// A repeater's radio side with one packet of its own every 30 s.
struct NoisyNode {
    fake: Fake,
    d: Dispatcher<RadioPort>,
    h: Policy,
    sent: Vec<Sent>,
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    /// When the transmit started, ms.
    at: u64,
    /// The channel's level then.
    rssi: i16,
    /// A CAD looked at the channel right before.
    checked: bool,
}

impl NoisyNode {
    fn new(fake: &Fake, port: RadioPort, threshold: i16) -> Self {
        Self {
            fake: fake.clone(),
            d: Dispatcher::new(port, 0),
            h: Policy { threshold },
            sent: Vec::new(),
        }
    }

    /// `secs` seconds with the channel at `level(ms)`.
    async fn run(&mut self, secs: u32, level: impl Fn(u32) -> i16) {
        const STEP: u32 = 20;
        for ms in (0..secs * 1_000).step_by(STEP as usize) {
            let rssi = level(ms);
            self.fake.st().rssi = rssi;
            let now = MeshClock.millis();
            // None is free while a full queue waits.
            if ms % 30_000 == 0
                && let Some(p) = self.d.obtain_new_packet()
            {
                assert!(try_parse_packet(self.d.packet_mut(&p), &[9, 0, OWN]));
                self.d.send_packet(p, 0, 0, now);
            }
            let mut env = Env {
                ms: &MeshClock,
                rtc: &mut NoRtc,
                rng: &mut LowRng,
            };
            if self.d.ms_until_maintenance(true, now) == Some(0) {
                self.d.maintenance(&mut self.h, &mut env);
            }
            self.d.poll(&mut self.h, &mut env);
            for _ in 0..STEP {
                yield_now().await;
                if self.fake.mode() == Mode::Tx && self.fake.st().irq.is_empty() {
                    let checked = self.fake.st().calls.ends_with(&["cad", "start_tx"]);
                    let at = Instant::now().as_millis();
                    self.sent.push(Sent { at, rssi, checked });
                    self.fake.raise(Irq::TX_DONE);
                }
                advance_ms(1);
            }
        }
    }
}

/// A node after five quiet minutes; `then` runs with it. With `slow_rssi` the RSSI climbs as an
/// SX126x's after each receive start.
fn with_noisy_node(threshold: i16, slow_rssi: bool, then: impl AsyncFnOnce(&mut NoisyNode)) {
    let _c = clock();
    let Rig {
        fake,
        service,
        port,
        ..
    } = rig_with(|s| {
        s.rssi = QUIET;
        s.slow_rssi = slow_rssi;
    });
    drive(service, async {
        until("ready", || port.is_radio_ready()).await;
        let mut n = NoisyNode::new(&fake, port, threshold);
        n.run(5 * 60, |_| QUIET).await;
        assert_eq!(n.sent.len(), 10);
        assert_eq!(n.d.radio().noise_floor(), QUIET);
        then(&mut n).await;
    });
}

/// Five quiet minutes, an hour of noise, five quiet minutes, with a packet every 30 s. The floor
/// follows the noise, and the node sends again once the noise is within `int.thresh` of it. With a
/// threshold inside the estimator's 3 dB dead zone, or noise above the floor's upper limit, that
/// never comes, and the node is silent until the noise ends.
#[test]
fn noise_step_table() {
    // `int.thresh`, noise, RSSI with a start-up; then the packets sent during the noise, the first
    // of them after how many minutes, and the floor at the end of it.
    for (threshold, noise, slow_rssi, sent, first_min, floor) in [
        (0, -85, true, 120, Some(0), -88),
        (14, -100, true, 120, Some(0), -103),
        (14, -90, false, 120, Some(11), -93),
        (14, -90, true, 120, Some(11), -93),
        // The packet pool runs out before the floor is there.
        (14, -70, true, 89, Some(31), -73),
        (5, -100, true, 120, Some(1), -103),
        (2, -90, true, 0, None, -93),
        (14, -20, true, 0, None, noise_floor::CEILING_DBM as i16),
    ] {
        let what = std::format!("threshold {threshold}, noise {noise}, slow RSSI {slow_rssi}");
        with_noisy_node(threshold, slow_rssi, async |n| {
            let from = Instant::now().as_millis();
            n.sent.clear();
            n.run(60 * 60, |_| noise).await;
            let first = n.sent.first().map(|s| (s.at - from) / 60_000);
            let got = (n.sent.len(), first, n.d.radio().noise_floor());
            assert_eq!(got, (sent, first_min, floor), "{what}");

            n.sent.clear();
            n.run(5 * 60, |_| QUIET).await;
            assert!(n.sent.len() >= 10, "{what}: {} sent", n.sent.len());
        });
    }
}

/// Interference holds each packet for as long as it lasts.
#[test]
fn interference_holds_transmits_until_it_is_gone() {
    with_noisy_node(14, false, async |n| {
        n.sent.clear();
        let level = |ms: u32| if ms % 120_000 < 100_000 { -85 } else { QUIET };
        n.run(30 * 60, level).await;
        assert!(n.sent.iter().all(|s| s.rssi == QUIET), "{:?}", n.sent);
        assert_eq!(n.sent.len(), 60);
    });
}

/// The time a packet is held counts towards `cad.ceiling` (15 s here), as in ZephCore: one held for
/// longer goes out without a CAD once the channel is quiet, one held for less gets its CAD.
#[test]
fn a_hold_counts_towards_the_ceiling() {
    for (held_s, checked) in [(10, true), (20, false)] {
        with_noisy_node(14, false, async |n| {
            n.sent.clear();
            let from = Instant::now().as_millis();
            n.run(30, |ms| if ms < held_s * 1_000 { -85 } else { QUIET })
                .await;
            assert_eq!(n.sent.len(), 1, "{:?}", n.sent);
            let s = n.sent[0];
            let after = u64::from(held_s) * 1_000;
            assert!((after..after + 1_000).contains(&(s.at - from)), "{s:?}");
            assert_eq!(s.checked, checked, "held for {held_s} s");
        });
    }
}
