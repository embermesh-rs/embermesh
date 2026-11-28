#![allow(dead_code)] // Each test crate uses a different part.

use em_host::medium::{AirFrame, NodeId};
use em_host::{LinkParams, NodeSpec, RoleKind, Sim, SimConfig};
use em_radio::{ModemConfig, time_on_air_ms};

/// The air parameters of the default modem (869.618 MHz, 62.5 kHz, SF8, CR 4/8).
pub fn default_air() -> ModemConfig {
    ModemConfig {
        freq_hz: 869_618_000,
        bw_hz: 62_500,
        sf: 8,
        cr: 8,
        tx_power_dbm: 22,
        sync_word: 0x12,
        preamble_len: 32,
    }
}

pub fn airtime(len: usize) -> u64 {
    u64::from(time_on_air_ms(&default_air(), len))
}

pub fn probes(cfg: SimConfig, names: &[&str]) -> (Sim, Vec<NodeId>) {
    let mut sim = Sim::new(cfg);
    let ids = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            sim.add_node(NodeSpec::new(n, RoleKind::Probe).seed(i as u64 + 1))
                .unwrap()
        })
        .collect();
    (sim, ids)
}

pub fn good() -> LinkParams {
    LinkParams {
        snr_db: 8.0,
        rssi_dbm: -80,
        loss: 0.0,
    }
}

pub fn with_rssi(rssi_dbm: i16) -> LinkParams {
    LinkParams { rssi_dbm, ..good() }
}

pub fn frame(tag: u8, len: usize) -> Vec<u8> {
    vec![tag; len]
}

pub fn fates(log: &[AirFrame], i: usize) -> Vec<(NodeId, em_host::medium::Fate)> {
    log[i].heard.clone()
}
