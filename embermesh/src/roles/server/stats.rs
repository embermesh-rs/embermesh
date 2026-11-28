//! The inputs of a stats reply, gathered from the mesh, radio and board.

use meshcore::mesh::Mesh;
use meshcore::radio::Radio;

use crate::role::Sys;

/// Everything a `RepeaterStats` (and the room server's status) reply needs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StatsInput {
    pub(crate) battery_mv: u16,
    pub(crate) temperature_c: Option<f32>,
    pub(crate) queue_len: u16,
    pub(crate) noise_floor: i16,
    pub(crate) last_rssi: i16,
    pub(crate) last_snr_q4: i16,
    pub(crate) recv: u32,
    pub(crate) sent: u32,
    pub(crate) air_secs: u32,
    pub(crate) uptime_secs: u32,
    pub(crate) sent_flood: u32,
    pub(crate) sent_direct: u32,
    pub(crate) recv_flood: u32,
    pub(crate) recv_direct: u32,
    pub(crate) err_flags: u16,
    pub(crate) direct_dups: u32,
    pub(crate) flood_dups: u32,
    pub(crate) rx_air_secs: u32,
    pub(crate) recv_errors: u32,
}

/// Gathers everything a stats reply needs.
pub(crate) fn gather_stats<R: Radio>(
    mesh: &mut Mesh<R>,
    sys: &mut Sys<'_>,
    uptime_secs: u32,
) -> StatsInput {
    let d = mesh.stats();
    let queue_len = mesh.dispatcher().pool().outbound_total();
    let radio = mesh.radio();
    let rs = radio.stats();
    let noise_floor = radio.noise_floor();
    let last_rssi = radio.last_rssi() as i16;
    let last_snr_q4 = (radio.last_snr() * 4.0) as i16;
    StatsInput {
        battery_mv: sys.board.battery_mv().unwrap_or(0),
        temperature_c: sys.board.mcu_temperature_c(),
        queue_len: queue_len.min(usize::from(u16::MAX)) as u16,
        noise_floor,
        last_rssi,
        last_snr_q4,
        recv: rs.recv,
        sent: rs.sent,
        air_secs: d.total_air_ms / 1000,
        uptime_secs,
        sent_flood: d.sent_flood,
        sent_direct: d.sent_direct,
        recv_flood: d.recv_flood,
        recv_direct: d.recv_direct,
        err_flags: d.err_flags,
        direct_dups: mesh.tables().num_direct_dups(),
        flood_dups: mesh.tables().num_flood_dups(),
        rx_air_secs: d.rx_air_ms / 1000,
        recv_errors: rs.recv_errors,
    }
}
