//! The v-contact (ZephCore `app/VContact.cpp`): a chat contact named `"v" + node name` that
//! exists only toward the connected app. Messages to it run the companion CLI; the replies and
//! the node's own notices (battery alert, low-battery shutdown, restart reason) come back as its
//! messages through the offline queue.
//!
//! Invariants, as in ZephCore:
//! - it never enters the contacts table, so it is never matched by received packets;
//! - frames addressed to it are intercepted before any contact lookup, so no packet is created;
//! - nobody holds its private key (derived, then wiped), so traffic to it over the air is inert.
//!
//! This module holds the state and the pure helpers; the role glue is in `mod.rs` and the frame
//! interception in `protocol.rs`.

use heapless::String;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use meshcore::advert::ADV_TYPE_CHAT;
use meshcore::chat::ContactInfo;
use meshcore::consts::{PRV_KEY_SIZE, PUB_KEY_SIZE};
use meshcore::identity::{Identity, LocalIdentity};

use crate::prefs::NodePrefs;

/// Timestamps of recent v-contact messages remembered, so an app resend is re-acked without
/// running the command again (`VCONTACT_DEDUP_SLOTS`).
pub const VC_DEDUP_SLOTS: usize = 16;
/// How long `SEND_CONFIRMED` is held after its `PACKET_SENT` (`VCONTACT_CONFIRM_DELAY_MS`): sent
/// at once, the app can see the confirm before the sent reply's timeout is set up.
pub const VC_CONFIRM_DELAY_MS: u32 = 300;
// A `reboot` (or other halt) sent through the v-contact must not cut off its own confirm: the
// driver's fixed halt delay is longer than the confirm's, so the confirm always goes first. This
// replaces ZephCore's reboot gate on a pending confirm (`CompanionCLI.h:55`).
const _: () = assert!(VC_CONFIRM_DELAY_MS < crate::role::REBOOT_DELAY_MS);
/// Longest text of one v-contact message (a queued frame holds 172 bytes, the header takes 16).
pub const VC_CHUNK_MAX: usize = 150;
/// Notices held while the clock is not valid yet.
pub const VC_PENDING: usize = 2;
/// Bytes of one held notice, terminator included (ZephCore `char[128]`).
pub const VC_PENDING_LEN: usize = 128;
/// With an app connected, a low-battery power-off waits this long so the notice can be fetched
/// (`SHUTDOWN_GRACE_MS`).
pub const VC_SHUTDOWN_GRACE_MS: u32 = 1000;
/// `PACKET_SENT` timeout announced for a v-contact message.
pub const VC_SENT_TIMEOUT_MS: u32 = 3000;

/// Salt of the key derivation.
const SALT: &[u8] = b"zc-vcontact";

/// One held notice.
pub type Notice = String<VC_PENDING_LEN>;
/// One v-contact message text.
pub type Chunk = String<VC_CHUNK_MAX>;

/// The v-contact state (`_vcontact_*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VContact {
    /// The contact's public key (see [`VContact::derive_key`]).
    pub pubkey: [u8; PUB_KEY_SIZE],
    /// When the contact last changed, by the node's clock. 0: not activated yet (the clock was not
    /// valid when it would have been stamped).
    pub lastmod: u32,
    recent: [u32; VC_DEDUP_SLOTS],
    head: u8,
    pending: [Notice; VC_PENDING],
    pending_n: u8,
    /// The app deleted it this session; it comes back at the next `CMD_APP_START`.
    pub hidden: bool,
    /// The held `SEND_CONFIRMED`: (ack, due time in ms).
    confirm: Option<(u32, u32)>,
}

impl Default for VContact {
    fn default() -> Self {
        Self::new()
    }
}

impl VContact {
    /// No key, not activated, nothing held. All zero, so a role holding it can sit in `.bss`.
    pub const fn new() -> Self {
        Self {
            pubkey: [0; PUB_KEY_SIZE],
            lastmod: 0,
            recent: [0; VC_DEDUP_SLOTS],
            head: 0,
            pending: [String::new(), String::new()],
            pending_n: 0,
            hidden: false,
            confirm: None,
        }
    }

    /// The v-contact's public key for `self_id` (`deriveVContactKey`): the Ed25519 public key of
    /// the key pair seeded from `SHA256("zc-vcontact" || prv[64] || counter)`, with the counter
    /// counting up from 0 past any key whose first byte is 0x00 or 0xFF (reserved in path
    /// hashes). A real curve point, stable per node, not linkable to the node's own key.
    ///
    /// The private key copy, the seed and the derived key pair are wiped before returning.
    pub fn derive_key(self_id: &LocalIdentity) -> [u8; PUB_KEY_SIZE] {
        let mut material = Zeroizing::new([0u8; PRV_KEY_SIZE + 1]);
        {
            let blob = self_id.export();
            material[..PRV_KEY_SIZE].copy_from_slice(&blob[..PRV_KEY_SIZE]);
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        let mut key = [0u8; PUB_KEY_SIZE];
        for counter in 0..=u8::MAX {
            material[PRV_KEY_SIZE] = counter;
            let mut h = Sha256::new();
            h.update(SALT);
            h.update(&material[..]);
            h.finalize_into((&mut *seed).into());
            // Dropped (and its private half wiped) at the end of this iteration.
            let vc = LocalIdentity::from_seed(&seed);
            key = vc.identity().pub_key;
            if key[0] != 0x00 && key[0] != 0xFF {
                break;
            }
        }
        key
    }

    /// Re-keys for a new identity: a new key, not activated, flags of the old one forgotten by
    /// the caller.
    pub fn rekey(&mut self, self_id: &LocalIdentity) {
        self.pubkey = Self::derive_key(self_id);
        self.lastmod = 0;
    }

    /// Whether `prefix` (cut to 32 bytes) addresses the v-contact (`isVContactKey`).
    pub fn is_key(&self, enabled: bool, prefix: &[u8]) -> bool {
        let n = prefix.len().min(PUB_KEY_SIZE);
        enabled && prefix[..n] == self.pubkey[..n]
    }

    /// Whether the contact is shown to the app (`vcontactReady`): enabled, not hidden, activated.
    pub fn ready(&self, enabled: bool) -> bool {
        enabled && !self.hidden && self.lastmod != 0
    }

    /// The contact record the app sees (`buildVContact`): a chat contact, zero hops, the flags
    /// the app owns (kept in the prefs), name `"v" + node name`.
    pub fn contact(&self, prefs: &NodePrefs) -> ContactInfo {
        let mut c = ContactInfo::new(Identity::new(self.pubkey));
        c.adv_type = ADV_TYPE_CHAT;
        c.flags = prefs.v_contact_flags;
        c.out_path_len = 0;
        c.name[0] = b'v';
        meshcore::txt::strzcpy(&mut c.name[1..], &prefs.node_name);
        c.last_advert_timestamp = self.lastmod;
        c.lastmod = self.lastmod;
        c
    }

    /// Whether a contact record looks like a v-contact (a chat contact named `"v"` plus text):
    /// another node's v-contact, which the MeshCore app's export saves as an ordinary contact.
    /// Its key belongs to that node, so nothing on the record proves it is one; the name is
    /// the only sign.
    pub fn looks_like(c: &ContactInfo) -> bool {
        c.adv_type == ADV_TYPE_CHAT && c.name[0] == b'v' && c.name[1] != 0
    }

    /// The delivery ack the app expects for a message (as `composeMsgPacket` computes it): the
    /// first 4 bytes of `SHA256(ts_le || attempt & 3 || text || self_pub)`, read little-endian;
    /// 0 becomes 1. `text` is the message as sent, before any case folding.
    pub fn delivery_ack(
        ts_le: [u8; 4],
        attempt: u8,
        text: &[u8],
        self_pub: &[u8; PUB_KEY_SIZE],
    ) -> u32 {
        let mut out = [0u8; 4];
        meshcore::crypto::sha256_into(&mut out, &[&ts_le, &[attempt & 3], text, self_pub]);
        match u32::from_le_bytes(out) {
            0 => 1,
            a => a,
        }
    }

    /// Records a message timestamp; true when it is a resend (seen among the last
    /// [`VC_DEDUP_SLOTS`]). Timestamp 0 is never recorded and never a resend.
    pub fn note_ts(&mut self, ts: u32) -> bool {
        if ts == 0 {
            return false;
        }
        if self.recent.contains(&ts) {
            return true;
        }
        self.recent[usize::from(self.head)] = ts;
        self.head = ((usize::from(self.head) + 1) % VC_DEDUP_SLOTS) as u8;
        false
    }

    /// Splits `text` into v-contact messages (`vcontactQueueText`): at most [`VC_CHUNK_MAX`]
    /// bytes each, cut after the last line break in the second half of a full chunk when there
    /// is one; CR becomes a space; trailing line breaks and spaces are trimmed and empty chunks
    /// dropped. A cut never splits a UTF-8 character (it moves back to the character start).
    pub fn chunks(text: &str) -> impl Iterator<Item = Chunk> + '_ {
        let mut rest = text;
        core::iter::from_fn(move || {
            while !rest.is_empty() {
                let b = rest.as_bytes();
                let mut take = b.len();
                if take > VC_CHUNK_MAX {
                    take = (VC_CHUNK_MAX / 2 + 1..=VC_CHUNK_MAX)
                        .rev()
                        .find(|&i| b[i - 1] == b'\n')
                        .unwrap_or(VC_CHUNK_MAX);
                    while !rest.is_char_boundary(take) {
                        take -= 1;
                    }
                }
                let (head, tail) = rest.split_at(take);
                rest = tail;
                let trimmed = head.trim_end_matches(['\n', ' ', '\r']);
                if trimmed.is_empty() {
                    continue;
                }
                let mut c = Chunk::new();
                for ch in trimmed.chars() {
                    // Fits: `trimmed` is at most VC_CHUNK_MAX bytes and the mapping keeps sizes.
                    let _ = c.push(if ch == '\r' { ' ' } else { ch });
                }
                return Some(c);
            }
            None
        })
    }

    /// Holds a notice until the clock is valid; when full the oldest is dropped. Cut to 127
    /// bytes (at a character boundary), as ZephCore's `strncpy` into 128 bytes.
    pub fn hold(&mut self, text: &str) {
        if usize::from(self.pending_n) >= VC_PENDING {
            self.pending.rotate_left(1);
            self.pending_n = (VC_PENDING - 1) as u8;
        }
        let mut n = text.len().min(VC_PENDING_LEN - 1);
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        let slot = &mut self.pending[usize::from(self.pending_n)];
        slot.clear();
        // Fits: at most VC_PENDING_LEN - 1 bytes.
        let _ = slot.push_str(&text[..n]);
        self.pending_n += 1;
    }

    /// Notices held so far.
    pub fn pending_len(&self) -> usize {
        usize::from(self.pending_n)
    }

    /// Takes the held notices, oldest first.
    pub fn take_pending(&mut self) -> impl Iterator<Item = Notice> + use<> {
        let n = usize::from(core::mem::take(&mut self.pending_n));
        let all = core::mem::replace(&mut self.pending, [String::new(), String::new()]);
        all.into_iter().take(n)
    }

    /// Holds `ack` as the confirm due at `due_ms`, replacing any earlier one (the caller flushes
    /// that first).
    pub fn arm_confirm(&mut self, ack: u32, due_ms: u32) {
        self.confirm = Some((ack, due_ms));
    }

    /// Takes the held confirm's ack, due or not.
    pub fn take_confirm(&mut self) -> Option<u32> {
        self.confirm.take().map(|(ack, _)| ack)
    }

    /// Whether a confirm is held (`vcontactConfirmPending`).
    pub fn confirm_pending(&self) -> bool {
        self.confirm.is_some()
    }

    /// When the held confirm is due.
    pub fn confirm_due(&self) -> Option<u32> {
        self.confirm.map(|(_, at)| at)
    }

    /// Drops the held confirm unsent (a new app session never sent its message).
    pub fn drop_confirm(&mut self) {
        self.confirm = None;
    }
}

/// The restart notice of a boot (`main_companion.cpp`): `"Restarted:"` and every reset label of
/// `reset_reason` with ZephCore's hint, unless the labels are only a wake from power-off or a
/// debugger reset (or none is known); then `" | Last shutdown: low battery"` (without the bar when
/// alone) when the previous run powered off for a low battery. Empty when there is nothing to say.
///
/// `reset_reason` is the board's text: labels separated by spaces, possibly followed by a
/// parenthesised note, which is not part of the notice.
pub fn boot_notice(reset_reason: &str, shutdown_reason: &str) -> heapless::String<280> {
    // ZephCore `s_labels` hints, for the labels a board reports.
    const HINTS: &[(&str, &str)] = &[
        ("PIN", "(reset button)"),
        ("SOFTWARE", ""),
        ("BROWNOUT", "(low voltage)"),
        ("POR", "(power-on)"),
        ("WATCHDOG", "(hang)"),
        ("DEBUG", "(debugger)"),
        ("SECURITY", ""),
        ("LOWPOWER", "(wake from off)"),
        ("LOCKUP", "(crash)"),
        ("PARITY", "(memory error)"),
        ("PLL", "(clock fault)"),
        ("CLOCK", ""),
        ("HARDWARE", ""),
        ("USER", ""),
        ("TEMPERATURE", "(overheat)"),
        ("BOOTLOADER", ""),
        ("FLASH", ""),
    ];
    const QUIET: &[&str] = &["LOWPOWER", "DEBUG"];
    let labels = reset_reason.split(" (").next().unwrap_or("");
    let known = || {
        labels
            .split(' ')
            .filter_map(|l| HINTS.iter().find(|(name, _)| *name == l))
    };
    let mut out = heapless::String::<280>::new();
    if known().any(|(name, _)| !QUIET.contains(name)) {
        let _ = out.push_str("Restarted:");
        for (name, hint) in known() {
            let _ = out.push(' ');
            let _ = out.push_str(name);
            let _ = out.push_str(hint);
        }
    }
    if shutdown_reason == "Low Voltage" {
        if !out.is_empty() {
            let _ = out.push_str(" | ");
        }
        let _ = out.push_str("Last shutdown: low battery");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn id(seed: u8) -> LocalIdentity {
        LocalIdentity::from_seed(&[seed; 32])
    }

    #[test]
    fn key_is_stable_per_identity_and_differs_between_identities() {
        let a = VContact::derive_key(&id(1));
        assert_eq!(a, VContact::derive_key(&id(1)));
        assert_ne!(a, VContact::derive_key(&id(2)));
        assert_ne!(a, id(1).identity().pub_key);
        assert!(a[0] != 0x00 && a[0] != 0xFF);
    }

    /// The derivation spelled out with counter 0, for an identity whose counter-0 key is usable.
    #[test]
    fn key_is_sha256_seeded_ed25519() {
        let me = id(3);
        let mut seed = [0u8; 32];
        let prv = me.export();
        let mut m = Vec::from(SALT);
        m.extend_from_slice(&prv[..PRV_KEY_SIZE]);
        m.push(0);
        meshcore::crypto::sha256_into(&mut seed, &[&m]);
        let want = LocalIdentity::from_seed(&seed).identity().pub_key;
        assert!(
            want[0] != 0 && want[0] != 0xFF,
            "pick another seed for this test"
        );
        assert_eq!(VContact::derive_key(&me), want);
    }

    /// Some identity derives a reserved first byte at counter 0: the counter moves on.
    #[test]
    fn reserved_first_byte_moves_the_counter_on() {
        let derive = |me: &LocalIdentity, counter: u8| {
            let prv = me.export();
            let mut m = Vec::from(SALT);
            m.extend_from_slice(&prv[..PRV_KEY_SIZE]);
            m.push(counter);
            let mut seed = [0u8; 32];
            meshcore::crypto::sha256_into(&mut seed, &[&m]);
            LocalIdentity::from_seed(&seed).identity().pub_key
        };
        let me = (0..4096u16)
            .map(|n| {
                let mut seed = [0u8; 32];
                seed[..2].copy_from_slice(&n.to_le_bytes());
                LocalIdentity::from_seed(&seed)
            })
            .find(|me| matches!(derive(me, 0)[0], 0x00 | 0xFF))
            .expect("about one in 128 identities hits a reserved byte");
        let k = VContact::derive_key(&me);
        let want = (1..=255u8)
            .map(|c| derive(&me, c))
            .find(|k| !matches!(k[0], 0x00 | 0xFF))
            .unwrap();
        assert_eq!(k, want);
    }

    #[test]
    fn key_prefix_match_needs_enabled_and_caps_at_32() {
        let mut vc = VContact::new();
        vc.pubkey = [7; 32];
        assert!(vc.is_key(true, &[7; 6]));
        assert!(
            vc.is_key(true, &[7; 40]),
            "a longer prefix is cut to the key"
        );
        assert!(!vc.is_key(false, &[7; 6]));
        assert!(!vc.is_key(true, &[7, 7, 7, 7, 7, 8]));
        assert!(
            vc.is_key(true, &[]),
            "an empty prefix matches, as memcmp of 0 bytes"
        );
    }

    #[test]
    fn ready_needs_enabled_shown_and_activated() {
        let mut vc = VContact::new();
        assert!(!vc.ready(true), "not activated");
        vc.lastmod = 5;
        assert!(vc.ready(true));
        assert!(!vc.ready(false));
        vc.hidden = true;
        assert!(!vc.ready(true));
    }

    #[test]
    fn contact_record_is_v_plus_name_zero_hop_with_pref_flags() {
        let mut p = NodePrefs::BLANK;
        p.node_name[..4].copy_from_slice(b"Node");
        p.v_contact_flags = 0x81;
        let mut vc = VContact::new();
        vc.pubkey = [9; 32];
        vc.lastmod = 1234;
        let c = vc.contact(&p);
        assert_eq!(&c.name[..6], b"vNode\0");
        assert_eq!(
            (c.adv_type, c.flags, c.out_path_len),
            (ADV_TYPE_CHAT, 0x81, 0)
        );
        assert_eq!((c.lastmod, c.last_advert_timestamp), (1234, 1234));
        assert_eq!(c.id.pub_key, [9; 32]);
        // A 31-character name keeps 30 characters after the 'v', and the terminator.
        p.node_name = [b'x'; 32];
        p.node_name[31] = 0;
        let c = vc.contact(&p);
        assert_eq!(c.name[0], b'v');
        assert!(c.name[1..31].iter().all(|&b| b == b'x'));
        assert_eq!(c.name[31], 0);
    }

    #[test]
    fn delivery_ack_hashes_ts_attempt_text_and_key() {
        let me = [0x11; 32];
        let ts = 0x6b49_d20au32.to_le_bytes();
        let a = VContact::delivery_ack(ts, 0, b"Get name", &me);
        let mut want = [0u8; 4];
        let mut m = Vec::from(ts);
        m.push(0);
        m.extend_from_slice(b"Get name");
        m.extend_from_slice(&me);
        meshcore::crypto::sha256_into(&mut want, &[&m]);
        assert_eq!(a, u32::from_le_bytes(want));
        // attempt & 3: attempt 4 hashes as attempt 0.
        assert_eq!(VContact::delivery_ack(ts, 4, b"Get name", &me), a);
        assert_ne!(VContact::delivery_ack(ts, 1, b"Get name", &me), a);
        // The original case counts.
        assert_ne!(VContact::delivery_ack(ts, 0, b"get name", &me), a);
    }

    #[test]
    fn dedup_ring_remembers_sixteen_and_evicts_in_order() {
        let mut vc = VContact::new();
        assert!(!vc.note_ts(0));
        assert!(!vc.note_ts(0), "0 is never recorded");
        for ts in 1..=16 {
            assert!(!vc.note_ts(ts));
        }
        assert!(vc.note_ts(1) && vc.note_ts(16));
        assert!(!vc.note_ts(17), "17th evicts the 1st");
        // Each resend of an evicted one is new again and evicts the next oldest.
        assert!(!vc.note_ts(1));
        assert!(!vc.note_ts(2));
        assert!(!vc.note_ts(3));
        assert!(vc.note_ts(17));
        assert!(!vc.note_ts(4), "evicted by the resend of 3");
    }

    fn chunks(s: &str) -> Vec<std::string::String> {
        VContact::chunks(s).map(|c| c.as_str().into()).collect()
    }

    #[test]
    fn chunks_trim_and_fold_cr() {
        assert!(chunks("").is_empty());
        assert!(chunks("\r\n \n").is_empty());
        assert_eq!(chunks("OK\r\n"), ["OK"]);
        assert_eq!(chunks("a\r\nb"), ["a \nb"]);
    }

    #[test]
    fn chunks_split_at_150_preferring_a_late_line_break() {
        let long = "x".repeat(400);
        let c = chunks(&long);
        assert_eq!(
            c.iter().map(|s| s.len()).collect::<Vec<_>>(),
            [150, 150, 100]
        );

        // A break in the second half of the chunk is used.
        let s = std::format!("{}\n{}", "a".repeat(100), "b".repeat(100));
        let c = chunks(&s);
        assert_eq!(c, ["a".repeat(100), "b".repeat(100)]);

        // A break in the first half (at or before byte 75) is not.
        let s = std::format!("{}\n{}", "a".repeat(74), "b".repeat(100));
        let c = chunks(&s);
        assert_eq!(c[0].len(), 150);

        // Exactly 150 bytes is one chunk.
        assert_eq!(chunks(&"y".repeat(150)).len(), 1);
    }

    #[test]
    fn chunks_never_split_a_character() {
        let s = std::format!("{}é{}", "a".repeat(149), "b".repeat(10));
        let c = chunks(&s);
        assert_eq!(c[0], "a".repeat(149));
        assert!(c[1].starts_with('é'));
    }

    #[test]
    fn hold_keeps_the_newest_two_cut_to_127_bytes() {
        let mut vc = VContact::new();
        vc.hold("one");
        vc.hold("two");
        vc.hold(&"3".repeat(200));
        assert_eq!(vc.pending_len(), 2);
        let got: Vec<_> = vc.take_pending().collect();
        assert_eq!(got[0], "two");
        assert_eq!(got[1].len(), 127);
        assert_eq!(vc.pending_len(), 0);
        assert_eq!(vc.take_pending().count(), 0);
    }

    #[test]
    fn confirm_is_one_slot() {
        let mut vc = VContact::new();
        assert!(!vc.confirm_pending());
        vc.arm_confirm(5, 300);
        assert_eq!(vc.confirm_due(), Some(300));
        assert_eq!(vc.take_confirm(), Some(5));
        assert_eq!(vc.take_confirm(), None);
        vc.arm_confirm(6, 400);
        vc.drop_confirm();
        assert!(!vc.confirm_pending());
    }

    #[test]
    fn boot_notice_labels_hints_and_quiet_causes() {
        assert_eq!(boot_notice("PIN", "None"), "Restarted: PIN(reset button)");
        assert_eq!(
            boot_notice("PIN SOFTWARE", "None"),
            "Restarted: PIN(reset button) SOFTWARE"
        );
        assert_eq!(boot_notice("POR", "None"), "Restarted: POR(power-on)");
        assert_eq!(
            boot_notice("WATCHDOG (panic: hardfault)", "None"),
            "Restarted: WATCHDOG(hang)"
        );
        // A wake from power-off or a debugger reset is quiet, alone or together.
        assert_eq!(boot_notice("LOWPOWER", "None"), "");
        assert_eq!(boot_notice("DEBUG LOWPOWER", "None"), "");
        assert_eq!(boot_notice("Unknown", "None"), "");
        assert_eq!(boot_notice("?", "None"), "");
        // ... but not with another cause.
        assert_eq!(
            boot_notice("DEBUG LOCKUP", "None"),
            "Restarted: DEBUG(debugger) LOCKUP(crash)"
        );
        // The low-battery power-off of the previous run.
        assert_eq!(
            boot_notice("LOWPOWER", "Low Voltage"),
            "Last shutdown: low battery"
        );
        assert_eq!(
            boot_notice("POR", "Low Voltage"),
            "Restarted: POR(power-on) | Last shutdown: low battery"
        );
        assert_eq!(
            boot_notice("PIN", "User Request"),
            "Restarted: PIN(reset button)"
        );
    }
}
