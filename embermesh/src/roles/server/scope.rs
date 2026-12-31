//! Reply routing and scope helpers (`isUnscopedFlood`, `chooseReplyRoute`, `chooseReplyScope`).

use meshcore::consts::{
    MAX_PATH_SIZE, PAYLOAD_TYPE_ADVERT, ROUTE_TYPE_FLOOD, ROUTE_TYPE_TRANSPORT_FLOOD,
};
use meshcore::mesh::MeshCtx;
use meshcore::packet::Packet;
use meshcore::pool::PacketHandle;
use meshcore::transport_key::TransportKey;

/// An un-scoped flood: a plain flood, or a transport flood whose first code is 0
/// (`isUnscopedFlood`).
pub(crate) fn is_unscoped_flood(p: &Packet) -> bool {
    p.route_type() == ROUTE_TYPE_FLOOD
        || (p.route_type() == ROUTE_TYPE_TRANSPORT_FLOOD && p.transport_codes[0] == 0)
}

/// How a server routes a reply to the requesting client (`ReplyRoute`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyRoute {
    /// Back along the path the request came in on.
    PathReturn,
    /// Direct, over the path the request supplied.
    DirectSupplied,
    /// Direct, over the stored out path.
    DirectOutPath,
    /// Flooded.
    Flood,
}

/// `chooseReplyRoute`.
pub(crate) fn choose_reply_route(
    inbound_is_flood: bool,
    have_supplied_path: bool,
    have_out_path: bool,
) -> ReplyRoute {
    if inbound_is_flood {
        ReplyRoute::PathReturn
    } else if have_supplied_path {
        ReplyRoute::DirectSupplied
    } else if have_out_path {
        ReplyRoute::DirectOutPath
    } else {
        ReplyRoute::Flood
    }
}

/// Which transport scope a flooded reply carries (`ReplyScope`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScopeChoice {
    /// The request's region.
    Request,
    /// The default region.
    Default,
    /// Un-scoped.
    None,
}

/// `chooseReplyScope`.
pub(crate) fn choose_reply_scope(
    request_scope_known: bool,
    request_was_unscoped_flood: bool,
    default_scope_known: bool,
) -> ScopeChoice {
    if request_scope_known {
        ScopeChoice::Request
    } else if request_was_unscoped_flood || !default_scope_known {
        ScopeChoice::None
    } else {
        ScopeChoice::Default
    }
}

/// `isFloodHopLimitExceeded`.
pub(crate) fn hop_limit_exceeded(
    p: &Packet,
    flood_max: u8,
    max_unscoped: u8,
    max_advert: u8,
) -> bool {
    let hops = p.path_hash_count();
    hops >= flood_max
        || (is_unscoped_flood(p) && hops >= max_unscoped)
        || (p.payload_type() == PAYLOAD_TYPE_ADVERT && hops >= max_advert)
}

/// `Packet::copyPath`: the encoded length if it is valid and `src` holds the bytes, else 0.
pub(crate) fn copy_path(dest: &mut [u8; MAX_PATH_SIZE], src: &[u8], path_len: u8) -> u8 {
    if !Packet::is_valid_path_len(path_len) {
        return 0;
    }
    let n = usize::from(path_len & 0x3F) * (usize::from(path_len >> 6) + 1);
    match src.get(..n) {
        Some(s) => {
            dest[..n].copy_from_slice(s);
            path_len
        }
        None => 0,
    }
}

/// How a reply to a flood-scoped request is scoped (`sendFloodReply`'s inputs).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReplyScope {
    /// The transport key of the request's region, if it resolved.
    pub(crate) key: Option<TransportKey>,
    /// The request was an un-scoped flood.
    pub(crate) unscoped_flood: bool,
}

/// How long a CLI reply waits in the send queue while the neighbours forward a flooded packet
/// (MeshCore's `CLI_REPLY_DELAY_MILLIS`).
pub(crate) const FLOOD_REPLY_DELAY_MS: u32 = 600;

/// The queue delay of a CLI reply; ZephCore 1.19.2 has none. When the command came in by flood, the
/// neighbours are still forwarding it. When the reply floods, so did its ACK, if the command got one,
/// and they are forwarding that. A reply sent right away, by whichever route, can collide with those
/// forwards at a receiver that this node cannot hear. A direct reply to a direct command has no delay.
///
/// The wait runs from the moment the reply is queued, not from the end of the ACK's transmission.
/// Only the reply waits: the queue passes over a packet that is not due, so an ACK (queued before
/// it, with no delay) and all other traffic go out in the meantime.
pub(crate) const fn reply_delay_ms(command_flooded: bool, reply_floods: bool) -> u32 {
    if command_flooded || reply_floods {
        FLOOD_REPLY_DELAY_MS
    } else {
        0
    }
}

/// `sendFloodScoped`: a flood with the transport code of `scope`, or a plain flood when the
/// scope is the null key.
pub(crate) fn send_flood_scoped(
    ctx: &mut MeshCtx<'_>,
    scope: &TransportKey,
    h: PacketHandle,
    delay: u32,
    hash_size: u8,
) {
    if scope.is_null() {
        ctx.send_flood(h, None, delay, hash_size);
    } else {
        let code = scope.calc_packet_code(ctx.packet(&h));
        ctx.send_flood(h, Some([code, 0]), delay, hash_size);
    }
}
