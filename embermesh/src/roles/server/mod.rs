//! Helpers shared by the server roles (repeater, room server, sensor; KISS uses only the
//! identity half of [`boot`]). A pure move out of
//! `repeater/{handler,host,mod}.rs`, with no change of behaviour.

pub(crate) mod boot;
pub(crate) mod login;
#[cfg(test)]
pub(crate) mod longpath;
pub(crate) mod low_batt;
pub(crate) mod owner;
pub(crate) mod pktlog;
pub(crate) mod replay;
pub(crate) mod scope;
pub(crate) mod stats;
pub(crate) mod telemetry;
pub(crate) mod uplink;

// Not every item has a second user until the room, sensor and KISS roles land.
#[allow(unused_imports)]
pub(crate) use boot::{
    boot_server_identity, boot_server_prefs, boot_tx_guard, clear_stale_marker, publish_tx_gate,
    warn_default_password,
};
#[allow(unused_imports)]
pub(crate) use login::{
    PwMatch, Secret, ct_eq, is_due, match_password, match_server_password, read_u32,
};
#[cfg(test)]
pub(crate) use replay::fill_forgotten_marks;
#[allow(unused_imports)]
pub(crate) use replay::{
    ClockAnchor, ReplyEchoGuard, TsFlush, admin_last, echo_plain, is_own_reply, note_reply,
    reply_reads_as_command, set_permissions,
};
#[allow(unused_imports)]
pub(crate) use scope::{
    ReplyRoute, ReplyScope, ScopeChoice, choose_reply_route, choose_reply_scope, copy_path,
    hop_limit_exceeded, is_unscoped_flood,
};
#[allow(unused_imports)]
pub(crate) use stats::{StatsInput, gather_stats};
