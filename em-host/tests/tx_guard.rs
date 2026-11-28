//! "No preset = no transmit": a node that never had a radio preset set listens but does not
//! transmit, whatever its role, until the preset is set (and, where a reboot applies it, until
//! that reboot).

use em_host::medium::NodeId;
use em_host::{LinkParams, NodeSpec, RoleKind, Sim, SimConfig};
use embermesh::effects::ModemConfig;
use meshcore::kiss::*;

/// Runs `f` on a thread with a big stack: a booted role is large.
fn big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test thread panicked");
}

fn us() -> ModemConfig {
    ModemConfig {
        freq_mhz: 910.525,
        bw_khz: 62.5,
        sf: 7,
        cr: 5,
    }
}

/// Frames `src` has put on air.
fn sent_by(sim: &Sim, src: NodeId) -> usize {
    sim.air_log().iter().filter(|f| f.src == src).count()
}

/// A probe next to `node`, tuned to `modem`, that hears everything.
fn listener(sim: &mut Sim, node: NodeId, modem: ModemConfig) -> NodeId {
    let p = sim
        .add_node(NodeSpec::new("ear", RoleKind::Probe).seed(99))
        .expect("probe");
    sim.link(node, p, LinkParams::default()).expect("link");
    sim.set_modem(p, modem).expect("modem");
    p
}

/// The reply to `line`: the console text after the echoed line, without the `  -> ` marker.
fn said(sim: &mut Sim, n: NodeId, line: &str) -> String {
    sim.console_output(n);
    sim.cli(n, line).expect("cli");
    sim.run_for(50);
    let out = sim.console_output(n);
    let (_, reply) = out.split_once('\n').unwrap_or(("", &out));
    reply.trim().trim_start_matches("-> ").to_string()
}

#[test]
fn a_fresh_repeater_stays_silent_until_set_radio_and_a_reboot() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let r = sim
            .add_node(
                NodeSpec::new("r", RoleKind::Repeater)
                    .seed(1)
                    .unprovisioned(),
            )
            .expect("repeater");
        let ear = listener(&mut sim, r, us());
        // The boot warning is on the console.
        let boot = sim.console_output(r);
        assert!(
            boot.contains(
                "radio not configured: transmit disabled until a preset is set (set radio ...)"
            ),
            "{boot:?}"
        );
        // The volume remembers that nothing was set.
        assert!(sim.read_file(r, "/repeater/radio_unset").is_some());

        // Two minutes: no boot advert, no periodic advert.
        sim.run_for(120_000);
        assert_eq!(
            sent_by(&sim, r),
            0,
            "an unconfigured node must not transmit"
        );
        // A command that would transmit says so instead of claiming success.
        assert_eq!(
            said(&mut sim, r, "advert").trim(),
            "Err - radio not configured"
        );
        assert_eq!(
            said(&mut sim, r, "advert.zerohop").trim(),
            "Err - radio not configured"
        );
        assert_eq!(sent_by(&sim, r), 0);
        // `get radio` is the saved preset (ZephCore parity); `get radio.active` the live one,
        // with the gate and the refusals counted (the boot advert was dropped, not queued).
        assert_eq!(said(&mut sim, r, "get radio").trim(), "> 869.618,62.5,7,5");
        let active = said(&mut sim, r, "get radio.active");
        assert!(active.contains("> 869.618,62.5,7,5 tx=22"), "{active:?}");
        assert!(
            active.contains("tx_enabled=0 (not configured)"),
            "{active:?}"
        );
        assert!(!active.contains("tx_blocked=0"), "{active:?}");

        // Receive stays on: a frame from a neighbour is heard.
        let (live, _) = sim.medium().borrow().modem_of(r).expect("modem");
        sim.set_modem(ear, live).expect("modem");
        sim.probe_send(ear, &[0x11; 30]).expect("probe send");
        sim.run_for(5_000);
        let packets = said(&mut sim, r, "stats-packets");
        assert!(packets.contains("\"recv\":1"), "{packets:?}");
        sim.set_modem(ear, us()).expect("modem");

        // `set radio` saves the preset; the radio keeps the old one until the reboot, so still no
        // transmit (a change is pending).
        let set = said(&mut sim, r, "set radio 910.525,62.5,7,5");
        assert!(set.contains("OK - reboot to apply"), "{set:?}");
        assert_eq!(said(&mut sim, r, "get radio").trim(), "> 910.525,62.5,7,5");
        let active = said(&mut sim, r, "get radio.active");
        assert!(active.contains("> 869.618,62.5,7,5"), "{active:?}");
        assert!(
            active.contains("tx_enabled=0 (pending reboot)"),
            "{active:?}"
        );
        assert_eq!(
            said(&mut sim, r, "advert").trim(),
            "Err - radio change pending, reboot to apply"
        );
        sim.run_for(30_000);
        assert_eq!(sent_by(&sim, r), 0, "still silent before the reboot");
        // The marker is gone once the preset is saved.
        assert!(sim.read_file(r, "/repeater/radio_unset").is_none());

        // After the reboot the node runs the saved preset and transmits.
        sim.reboot(r).expect("reboot");
        let boot = sim.console_output(r);
        assert!(!boot.contains("radio not configured"), "{boot:?}");
        sim.run_for(30_000);
        assert!(sent_by(&sim, r) >= 1, "the boot advert goes out");
        let heard = sim.probe(ear).expect("probe").take_heard();
        assert!(!heard.is_empty(), "the listener on 910.525 hears it");
        let active = said(&mut sim, r, "get radio.active");
        assert!(active.contains("> 910.525,62.5,7,5"), "{active:?}");
        assert!(active.contains("tx_enabled=1 (open)"), "{active:?}");
        assert_eq!(said(&mut sim, r, "advert").trim(), "OK - Advert sent");
    });
}

#[test]
fn an_existing_prefs_file_counts_as_configured() {
    big_stack(|| {
        // The default spec seeds a prefs file first: a volume upgraded in place.
        let mut sim = Sim::new(SimConfig::default());
        let r = sim
            .add_node(NodeSpec::new("r", RoleKind::Repeater).seed(1))
            .expect("repeater");
        let boot = sim.console_output(r);
        assert!(!boot.contains("radio not configured"), "{boot:?}");
        assert!(sim.read_file(r, "/repeater/radio_unset").is_none());
        let ear = listener(&mut sim, r, em_host::medium::default_modem());
        let _ = ear;
        sim.run_for(30_000);
        assert!(sent_by(&sim, r) >= 1);
        // Companion volumes too.
        let c = sim
            .add_node(NodeSpec::new("c", RoleKind::Companion).seed(2))
            .expect("companion");
        assert!(sim.read_file(c, "/radio_unset").is_none());
        assert!(!sim.console_output(c).contains("radio not configured"));
    });
}

#[test]
fn a_fresh_boot_that_is_not_set_stays_unconfigured_across_reboots() {
    big_stack(|| {
        // Boot 1 writes the default prefs file; boot 2 finds it, but the marker says no preset
        // was ever set, so the node is still silent (the bug this guard exists for).
        let mut sim = Sim::new(SimConfig::default());
        let r = sim
            .add_node(
                NodeSpec::new("r", RoleKind::Repeater)
                    .seed(1)
                    .unprovisioned(),
            )
            .expect("repeater");
        assert!(sim.read_file(r, "/repeater/prefs.json").is_some());
        sim.reboot(r).expect("reboot");
        assert!(sim.console_output(r).contains("radio not configured"));
        sim.run_for(60_000);
        assert_eq!(sent_by(&sim, r), 0);
        // A factory reset after a configured boot returns to unconfigured.
        said(&mut sim, r, "set radio 910.525,62.5,7,5");
        sim.reboot(r).expect("reboot");
        sim.run_for(30_000);
        assert!(sent_by(&sim, r) >= 1);
        let boots = sim.boot_count(r);
        let sent = sent_by(&sim, r);
        said(&mut sim, r, "erase");
        sim.run_for(5_000);
        assert_eq!(sim.boot_count(r), boots + 1, "the erase rebooted the node");
        let boot = sim.console_output(r);
        assert!(boot.contains("radio not configured"), "{boot:?}");
        sim.run_for(60_000);
        assert_eq!(
            sent_by(&sim, r),
            sent,
            "silent again after the factory reset"
        );
    });
}

#[test]
fn a_room_server_and_a_sensor_obey_the_guard_too() {
    big_stack(|| {
        for (kind, marker) in [
            (RoleKind::Room, "/repeater/radio_unset"),
            (RoleKind::Sensor, "/repeater/radio_unset"),
        ] {
            let mut sim = Sim::new(SimConfig::default());
            let n = sim
                .add_node(NodeSpec::new("n", kind).seed(3).unprovisioned())
                .expect("node");
            assert!(sim.console_output(n).contains("radio not configured"));
            assert!(sim.read_file(n, marker).is_some());
            sim.run_for(60_000);
            assert_eq!(sent_by(&sim, n), 0, "{kind:?}");
            assert_eq!(
                said(&mut sim, n, "advert").trim(),
                "Err - radio not configured",
                "{kind:?}"
            );
        }
    });
}

#[test]
fn a_companion_is_enabled_at_once_by_the_apps_set_radio_params() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let c = sim
            .add_node(
                NodeSpec::new("c", RoleKind::Companion)
                    .seed(2)
                    .unprovisioned(),
            )
            .expect("companion");
        let ear = listener(&mut sim, c, us());
        assert!(sim.console_output(c).contains("radio not configured"));
        assert!(sim.read_file(c, "/radio_unset").is_some());
        assert_eq!(
            said(&mut sim, c, "advert").trim(),
            "Err - radio not configured"
        );
        sim.app_send(c, &[1, 3, b'a', b'p', b'p', b' ', b' ', b' ', b' '])
            .expect("app");
        sim.run_for(200);
        // SET_RADIO_PARAMS: kHz, Hz, sf, cr.
        let mut f = vec![11u8];
        f.extend_from_slice(&910_525u32.to_le_bytes());
        f.extend_from_slice(&62_500u32.to_le_bytes());
        f.extend_from_slice(&[7, 5]);
        sim.app_send(c, &f).expect("app");
        sim.run_for(500);
        assert_eq!(
            sim.app_recv(c).last().map(|f| f[0]),
            Some(0),
            "RESP_CODE_OK"
        );
        // Applied live: the saved preset is what runs, so transmit is on now.
        assert_eq!(said(&mut sim, c, "advert").trim(), "OK - Advert sent");
        sim.run_for(10_000);
        assert!(sent_by(&sim, c) >= 1);
        assert!(!sim.probe(ear).expect("probe").take_heard().is_empty());
        // The marker went with the prefs save.
        assert!(sim.read_file(c, "/radio_unset").is_none());
    });
}

#[test]
fn a_companion_cli_set_radio_waits_for_the_reboot() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let c = sim
            .add_node(
                NodeSpec::new("c", RoleKind::Companion)
                    .seed(2)
                    .unprovisioned(),
            )
            .expect("companion");
        said(&mut sim, c, "set radio 910.525,62.5,7,5");
        assert_eq!(
            said(&mut sim, c, "advert").trim(),
            "Err - radio change pending, reboot to apply"
        );
        sim.reboot(c).expect("reboot");
        assert_eq!(said(&mut sim, c, "advert").trim(), "OK - Advert sent");
    });
}

#[test]
fn a_kiss_modem_drops_data_until_the_host_sends_set_radio() {
    big_stack(|| {
        let mut sim = Sim::new(SimConfig::default());
        let k = sim
            .add_node(NodeSpec::new("kiss", RoleKind::Kiss).seed(5))
            .expect("kiss");
        let ear = listener(&mut sim, k, us());
        sim.kiss_send(k, CMD_DATA, &[1, 2, 3]).expect("send");
        sim.run_for(3_000);
        // TX_DONE(0) at once, nothing on air, nothing queued for later.
        let out = sim.kiss_recv(k);
        assert!(
            out.contains(&(CMD_SETHARDWARE, vec![HW_RESP_TX_DONE, 0])),
            "{out:?}"
        );
        assert_eq!(sent_by(&sim, k), 0);
        sim.run_for(30_000);
        assert_eq!(
            sent_by(&sim, k),
            0,
            "the dropped frame never goes out later"
        );

        // SET_RADIO enables transmit at once (the modem applies it live).
        let mut d = vec![HW_CMD_SET_RADIO];
        d.extend_from_slice(&910_525_000u32.to_le_bytes());
        d.extend_from_slice(&62_500u32.to_le_bytes());
        d.extend_from_slice(&[7, 5]);
        sim.kiss_send(k, CMD_SETHARDWARE, &d).expect("send");
        sim.run_for(50);
        assert_eq!(sim.kiss_recv(k), [(CMD_SETHARDWARE, vec![HW_RESP_OK])]);
        // The modem runs what it was told (the f32 of Hz / 1e6).
        let (live, _) = sim.medium().borrow().modem_of(k).expect("modem");
        sim.set_modem(ear, live).expect("modem");
        sim.kiss_send(k, CMD_DATA, &[9, 9]).expect("send");
        sim.run_for(10_000);
        assert!(
            sim.air_log()
                .iter()
                .any(|f| f.src == k && f.bytes == [9, 9])
        );
        assert!(!sim.probe(ear).expect("probe").take_heard().is_empty());

        // The prefs are RAM-only: after a reboot the radio is back on the default, so the host
        // must configure it again.
        sim.reboot(k).expect("reboot");
        sim.kiss_recv(k);
        sim.kiss_send(k, CMD_DATA, &[7]).expect("send");
        sim.run_for(3_000);
        assert!(sim.air_log().iter().all(|f| f.bytes != [7]));
    });
}
