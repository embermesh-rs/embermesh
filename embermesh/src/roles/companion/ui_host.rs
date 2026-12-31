//! The companion's side of the on-device chat UI ([`UiRole`], feature `ui-tap`): drains the tap,
//! runs UI commands through the same send paths the app commands use, and lends the tables.
//!
//! A DM sent from the screen is registered in the ACK table like one from the app, so the app
//! may get a `SEND_CONFIRMED` for a tag it never saw; apps ignore unknown tags. Nothing here
//! logs: the commands carry message text.
//!
//! A settings change from the screen ([`UiSetting`]) is run as the CLI line it stands for, through
//! the role's own CLI path (`run_cli`, as from the USB console: the screen is physical access).
//! So the checks, the saving and the restart rule are the CLI's, with no second copy here; the
//! effects the CLI asks for (saves, a reboot) are done at the role's next step.

#[cfg(any(test, feature = "ui-apps"))]
use meshcore::advert::ADV_TYPE_CHAT;
use meshcore::advert::ADV_TYPE_NONE;
use meshcore::chat::ChatHandler as _;
use meshcore::chat::{ChannelDetails, ContactInfo, MAX_TEXT_LEN, SendError, SendRoute};
use meshcore::consts::{MAX_PATH_SIZE, PATH_COUNT_MASK, PATH_SIZE_SHIFT};
use meshcore::packet::Packet;
use meshcore::radio::Radio;

use hkdf::Hkdf;
use meshcore::identity::LocalIdentity;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::CliSource;
use super::CompanionRole;
use crate::cli::util::wifi_psk_ok;
use crate::effects::Effects;
use crate::role::{Role, Sys};
use crate::ui_tap::{
    CONTACT_RECORD_SIZE, NodeFacts, TapSink, UiCommand, UiPref, UiPrefRead, UiPrefReply, UiPrefVal,
    UiRefusal, UiReply, UiRole, UiSetting, UiSettingReply,
};
#[cfg(any(test, feature = "ui-apps"))]
use crate::ui_tap::{UiBound, channel_tag};

/// The lowest power `set tx` takes (its range is -9 dBm to the board's cap); for the screen's
/// stepper only: the CLI checks the value again.
const TX_MIN_DBM: i8 = -9;
/// `set tx`'s top without a board cap.
const TX_MAX_DEFAULT_DBM: i8 = 30;
/// Longest CLI line a setting makes (`set name ` and a 31-byte name fit with room).
const SETTING_LINE_MAX: usize = 64;

/// The CLI line for `s`, or `None` for a name the line cannot carry (empty, a control byte that
/// would end or split the line, or too long for the buffer).
fn setting_line(s: &UiSetting<'_>) -> Option<heapless::Vec<u8, SETTING_LINE_MAX>> {
    use core::fmt::Write as _;
    let mut text: heapless::String<SETTING_LINE_MAX> = heapless::String::new();
    let mut line = heapless::Vec::new();
    match *s {
        UiSetting::Name(n) => {
            if n.is_empty() || n.iter().any(|&b| b < 0x20 || b == 0x7F) {
                return None;
            }
            line.extend_from_slice(b"set name ").ok()?;
            line.extend_from_slice(n).ok()?;
            return Some(line);
        }
        UiSetting::Radio {
            freq_khz,
            bw_hz,
            sf,
            cr,
        } => write!(
            text,
            "set radio {}.{:03},{}.{:03},{sf},{cr}",
            freq_khz / 1000,
            freq_khz % 1000,
            bw_hz / 1000,
            bw_hz % 1000
        )
        .ok()?,
        UiSetting::TxPower(dbm) => write!(text, "set tx {dbm}").ok()?,
        UiSetting::Restart => text.push_str("reboot").ok()?,
    }
    line.extend_from_slice(text.as_bytes()).ok()?;
    Some(line)
}

/// The role's send errors as the UI's refusals.
fn refusal(e: SendError) -> UiRefusal {
    match e {
        SendError::UnknownContact | SendError::BadKey => UiRefusal::NotFound,
        SendError::TooLong => UiRefusal::TooLong,
        SendError::NoPacket => UiRefusal::NoPacket,
    }
}

/// MHz or kHz as a float to the next unit down, rounded (prefs hold the radio as floats).
fn milli(x: f32) -> u32 {
    let v = x * 1000.0 + 0.5;
    // A float-to-int `as` saturates; negative and NaN become 0.
    v as u32
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    fn ui_send_dm(
        &mut self,
        to: &[u8],
        attempt: u8,
        ts: Option<u32>,
        text: &[u8],
        sys: &mut Sys<'_>,
    ) -> UiReply {
        if text.len() > MAX_TEXT_LEN || (attempt > 3 && text.len() > MAX_TEXT_LEN - 2) {
            return UiReply::Refused(UiRefusal::TooLong);
        }
        let now = sys.env.ms.millis();
        self.chat(sys, |h, c| {
            let Some(i) = c.tables().contact_index(to, to.len()) else {
                return UiReply::Refused(UiRefusal::NotFound);
            };
            let key = c.contacts()[i].id.pub_key;
            let ts = ts.unwrap_or_else(|| c.unique_time());
            h.ui_sent.take_last();
            match c.send_message(h, &key, ts, attempt, text) {
                Ok(s) => {
                    if s.token != 0 {
                        // As for a text from the app: a direct text records the stored route
                        // it went over, so its ACK or its miss counts for that route.
                        let route = match s.route {
                            SendRoute::Direct => c
                                .tables()
                                .lookup_contact_by_pub_key(&key, key.len())
                                .map_or(super::handler::AckRoute::Flood, |ct| {
                                    super::handler::AckRoute::Direct {
                                        route_fp: super::route_hold::route_fingerprint(
                                            &ct.out_path,
                                            ct.out_path_len,
                                        ),
                                        wait_ms: s.est_timeout_ms,
                                    }
                                }),
                            SendRoute::Flood => super::handler::AckRoute::Flood,
                        };
                        h.add_pending_ack(s.token, key, route, now);
                    }
                    UiReply::DmSent {
                        ts,
                        ack: s.token,
                        flood: s.route == SendRoute::Flood,
                        timeout_ms: s.est_timeout_ms,
                        hash: h.ui_sent.take_last(),
                    }
                }
                Err(e) => UiReply::Refused(refusal(e)),
            }
        })
    }

    fn ui_send_channel(&mut self, idx: u8, text: &[u8], sys: &mut Sys<'_>) -> UiReply {
        self.chat(sys, |h, c| {
            let Some(ch) = c
                .tables()
                .channel(usize::from(idx))
                .filter(|d| !d.is_empty_slot())
                .map(|d| d.channel.clone())
            else {
                return UiReply::Refused(UiRefusal::NotFound);
            };
            let ts = c.unique_time();
            let name = h.prefs.node_name;
            h.ui_sent.take_last();
            match c.send_group_message(h, ts, &ch, &name, text) {
                Ok(()) => UiReply::ChannelSent {
                    ts,
                    hash: h.ui_sent.take_last(),
                },
                Err(e) => UiReply::Refused(refusal(e)),
            }
        })
    }
}

#[cfg(any(test, feature = "ui-apps"))]
impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Sends `text` to `to` if the tables hold exactly that recipient
    /// ([`UiCommand::SendBound`]). Nothing can change the tables between the check and the send:
    /// both run in this call.
    fn ui_send_bound(
        &mut self,
        to: &UiBound,
        attempt: u8,
        ts: Option<u32>,
        text: &[u8],
        sys: &mut Sys<'_>,
    ) -> UiReply {
        match to {
            UiBound::Contact(key) => {
                if !self.ui_holds_contact(key) {
                    return UiReply::Refused(UiRefusal::NotFound);
                }
                // By the whole key, so the send cannot find another contact than the check did.
                self.ui_send_dm(key, attempt, ts, text, sys)
            }
            UiBound::Channel { idx, tag } => {
                let t = self.zc.inner_mut().tables();
                if !t
                    .channel(usize::from(*idx))
                    .is_some_and(|d| !d.is_empty_slot() && channel_tag(d) == *tag)
                {
                    return UiReply::Refused(UiRefusal::NotFound);
                }
                // The send cuts what does not fit behind "name: ".
                let name = meshcore::txt::c_str(&self.prefs().node_name).len();
                if name + 2 + text.len() > MAX_TEXT_LEN {
                    return UiReply::Refused(UiRefusal::TooLong);
                }
                self.ui_send_channel(*idx, text, sys)
            }
        }
    }

    /// Whether the contact with `key` is in the table, is a person's node and is the only one with
    /// the first six bytes of its key. Slots of `ADV_TYPE_NONE` count for the last: an anonymous
    /// request of the app makes one for any key.
    fn ui_holds_contact(&mut self, key: &[u8; 32]) -> bool {
        let t = self.zc.inner_mut().tables();
        let mut same = t
            .contacts()
            .iter()
            .filter(|c| !c.is_empty_slot() && c.id.pub_key[..6] == key[..6]);
        match (same.next(), same.next()) {
            (Some(c), None) => c.id.pub_key == *key && c.adv_type == ADV_TYPE_CHAT,
            _ => false,
        }
    }
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Floods the chat packet remembered under `hash` again, byte for byte: same payload, same
    /// transport codes, same hop hash size. A repeater that saw it drops the copy as a
    /// duplicate; one that missed it carries it on.
    fn ui_resend(&mut self, hash: &[u8; 8], sys: &mut Sys<'_>) -> UiReply {
        let Some((pkt, codes, size)) = self
            .h()
            .ui_sent
            .get(hash)
            .map(|(p, c, s)| (p.clone(), c, s))
        else {
            return UiReply::Refused(UiRefusal::NotFound);
        };
        self.chat(sys, |_, c| {
            let m = c.mesh();
            let Some(h) = m.obtain_new_packet() else {
                return UiReply::Refused(UiRefusal::NoPacket);
            };
            *m.packet_mut(&h) = pkt;
            m.send_flood(h, codes, 0, size);
            UiReply::Resent
        })
    }

    /// Sends a trace out along the contact's known path and back to this node, as the app's
    /// trace command does (`CMD_SEND_TRACE_PATH`): the path is the planned list of nodes to
    /// visit, here the contact's repeaters out and back, so the answer comes back with the SNR
    /// each hop heard the packet at.
    fn ui_trace(&mut self, to: &[u8; 6], sys: &mut Sys<'_>) -> UiReply {
        self.chat(sys, |h, c| {
            let Some(i) = c.tables().contact_index(to, to.len()) else {
                return UiReply::Refused(UiRefusal::NotFound);
            };
            let (out_len, out_path) = {
                let ct = &c.contacts()[i];
                (ct.out_path_len, ct.out_path)
            };
            // An app or a contacts file can store any byte here; `OUT_PATH_UNKNOWN` is not valid
            // either.
            if !Packet::is_valid_path_len(out_len) {
                return UiReply::Refused(UiRefusal::NoPath);
            }
            let (hops, size) = (
                usize::from(out_len & PATH_COUNT_MASK),
                usize::from(out_len >> PATH_SIZE_SHIFT) + 1,
            );
            // The trace flags carry the hash size as a power of two: 1 and 2 bytes only.
            if hops == 0 || size > 2 {
                return UiReply::Refused(UiRefusal::NoPath);
            }
            let out = &out_path[..hops * size];
            let mut path = [0u8; MAX_PATH_SIZE];
            let Some(n) = trace_path(out, size, &mut path) else {
                return UiReply::Refused(UiRefusal::TooLong);
            };
            let m = c.mesh();
            // Never 0: 0 means "no trace awaited".
            let tag = m.rng().next_int(1, u32::MAX);
            let Some(t) = m.create_trace(tag, 0, (size - 1) as u8) else {
                return UiReply::Refused(UiRefusal::NoPacket);
            };
            m.send_direct(t, &path[..n], n as u8, 0);
            h.ui_trace_tag = tag;
            let airtime = m.airtime_ms(9 + n + 2);
            UiReply::TraceSent {
                tag,
                timeout_ms: h.calc_direct_timeout_millis_for(airtime, (n / size) as u8),
            }
        })
    }
}

/// The path of a trace to a contact `out` (the repeater hashes toward it, `size` bytes each):
/// out, then back (the same repeaters in reverse, without the last one, which is the turning
/// point). The trace ends where a node hears the packet after its last hop: this node hears the
/// last repeater's transmission and reports it, so this node is not on the path. `None` when it
/// does not fit in `path`.
fn trace_path(out: &[u8], size: usize, path: &mut [u8]) -> Option<usize> {
    let hops = out.len() / size;
    let total = (2 * hops).saturating_sub(1) * size;
    if total == 0 || total > path.len() {
        return None;
    }
    let mut n = 0;
    for h in out
        .chunks_exact(size)
        .chain(out.chunks_exact(size).rev().skip(1))
    {
        path[n..n + size].copy_from_slice(h);
        n += size;
    }
    Some(n)
}

/// The HKDF salt of the SD storage root key.
const SD_ROOT_SALT: &[u8] = b"embermesh/sd/v1";

/// `HKDF-Extract(SD_ROOT_SALT, prv[64])` of `id`. The private key is copied once into a
/// `Zeroizing` buffer that is wiped before returning.
///
/// `extract` also returns an `Hkdf` holding the HMAC keyed with the PRK (its inner and outer
/// SHA-256 states, which are as good as the key). It is dropped here on purpose, at once: with
/// the `zeroize` feature of `sha2` (enabled in this crate's manifest) each SHA-256 core wipes its
/// state when dropped, and the block buffers wipe through `digest/zeroize`, so nothing of the
/// key stays in it. Moves of that value before the drop (out of `extract`) may leave unwiped
/// stack copies, as for any Rust move; they are overwritten as the stack is reused.
fn sd_root_of(id: &LocalIdentity) -> Zeroizing<[u8; 32]> {
    let blob = id.to_storage();
    let (mut prk, hk) = Hkdf::<Sha256>::extract(Some(SD_ROOT_SALT), &blob[32..]);
    drop(hk);
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&prk);
    // The PRK is the root key: do not leave a copy in the temporary.
    zeroize::Zeroize::zeroize(prk.as_mut_slice());
    out
}

impl<R: Radio, const C: usize, const CH: usize> UiRole for CompanionRole<R, C, CH> {
    fn ui_drain(&mut self, sink: &mut dyn TapSink) {
        self.h().ui_tap.drain(sink);
    }

    fn ui_command(&mut self, cmd: &UiCommand<'_>, sys: &mut Sys<'_>) -> UiReply {
        // The radio would refuse the frame anyway; say why instead of queueing it.
        if !sys.radio.tx_gate().is_open() {
            return UiReply::Refused(UiRefusal::TxOff);
        }
        match *cmd {
            UiCommand::SendDm {
                to,
                attempt,
                ts,
                text,
            } => self.ui_send_dm(&to, attempt, ts, text, sys),
            UiCommand::SendChannel { idx, text } => self.ui_send_channel(idx, text, sys),
            UiCommand::Resend { hash } => self.ui_resend(&hash, sys),
            UiCommand::Trace { to } => self.ui_trace(&to, sys),
            #[cfg(any(test, feature = "ui-apps"))]
            UiCommand::SendBound {
                to,
                attempt,
                ts,
                text,
            } => self.ui_send_bound(&to, attempt, ts, text, sys),
            UiCommand::Advert { flood } => {
                if self.send_self_advert(flood, sys) {
                    UiReply::AdvertSent
                } else {
                    UiReply::Refused(UiRefusal::NoPacket)
                }
            }
        }
    }

    fn ui_setting(&mut self, setting: &UiSetting<'_>, sys: &mut Sys<'_>) -> UiSettingReply {
        let Some(line) = setting_line(setting) else {
            return UiSettingReply::Refused;
        };
        let mut fx = Effects::NONE;
        // Sender timestamp 0: a local command, as typed on the USB console.
        let reply = self.run_cli(&line, 0, CliSource::Console, sys, &mut fx);
        // Only saves and a (normal) reboot can come of these four commands; both wait for the
        // next step.
        let h = self.h();
        h.ui_save |= fx.save;
        h.ui_reboot |= fx.reboot.is_some();
        if !reply.as_bytes().starts_with(b"OK") {
            return UiSettingReply::Refused;
        }
        match setting {
            UiSetting::Name(_) => UiSettingReply::Saved,
            // ZephCore's companion applies neither live: both wait for the next boot.
            UiSetting::Radio { .. } | UiSetting::TxPower(_) => UiSettingReply::RestartNeeded,
            UiSetting::Restart => UiSettingReply::Restarting,
        }
    }

    fn ui_pref_get(&mut self, pref: UiPref, sys: &mut Sys<'_>) -> Option<UiPrefRead> {
        self.pref_get(pref, sys)
    }

    fn ui_set_wifi(&mut self, ssid: &[u8], pwd: Option<&[u8]>) -> bool {
        let p = &self.h().prefs;
        // Room for the text and its terminator, as the prefs file reads it back.
        let fits =
            |v: &[u8], field: usize, min: usize| (min..field).contains(&v.len()) && !v.contains(&0);
        // The password rule is `set wifi.pwd`'s.
        if !fits(ssid, p.wifi_ssid.len(), 1)
            || pwd.is_some_and(|w| !fits(w, p.wifi_pwd.len(), 0) || !wifi_psk_ok(w))
        {
            return false;
        }
        self.wifi_staged = true;
        let h = self.h();
        h.prefs.wifi_ssid.fill(0);
        h.prefs.wifi_ssid[..ssid.len()].copy_from_slice(ssid);
        if let Some(w) = pwd {
            zeroize::Zeroize::zeroize(&mut h.prefs.wifi_pwd);
            h.prefs.wifi_pwd[..w.len()].copy_from_slice(w);
        }
        h.ui_save |= crate::effects::SaveMask::PREFS;
        true
    }

    fn ui_pref_set(&mut self, pref: UiPref, value: &UiPrefVal, sys: &mut Sys<'_>) -> UiPrefReply {
        self.pref_set(pref, value, sys)
    }

    fn ui_pref_list(
        &mut self,
        pref: UiPref,
        key: &[u8; 8],
        add: bool,
        sys: &mut Sys<'_>,
    ) -> UiPrefReply {
        self.pref_list(pref, key, add, sys)
    }

    fn ui_tables_gen(&self) -> u32 {
        self.handler().ui_gen
    }

    fn ui_for_each_contact(&mut self, f: &mut dyn FnMut(&ContactInfo)) {
        let t = self.zc.inner_mut().tables();
        t.contacts()
            .iter()
            .filter(|c| !c.is_empty_slot() && c.adv_type != ADV_TYPE_NONE)
            .for_each(f);
    }

    fn ui_for_each_channel(&mut self, f: &mut dyn FnMut(u8, &ChannelDetails)) {
        let t = self.zc.inner_mut().tables();
        for (i, d) in t.channels().iter().enumerate() {
            if d.is_empty_slot() {
                continue;
            }
            let Ok(i) = u8::try_from(i) else { break };
            f(i, d);
        }
    }

    fn ui_facts(&mut self, out: &mut NodeFacts, rtc_now: u32) {
        out.snap = crate::ui::UiSnap::default();
        Role::ui_snapshot(self, &mut out.snap, rtc_now);
        out.clock_valid = self.clock_valid(rtc_now);
        out.settings = true;
        out.tx_min_dbm = TX_MIN_DBM;
        out.tx_max_dbm = self
            .caps
            .get()
            .build
            .max_tx_power_dbm
            .unwrap_or(TX_MAX_DEFAULT_DBM);
        out.pub_key = self.identity().pub_key;
        let p = self.prefs();
        out.name = p.node_name;
        out.freq_khz = milli(p.freq);
        out.bw_hz = milli(p.bw);
        out.sf = p.sf;
        out.cr = p.cr;
        out.tx_dbm = p.tx_power_dbm;
        out.ble_pin = p.ble_pin;
        out.ble_disabled = p.ble_disabled != 0;
        let t = self.zc.inner_mut().tables();
        let n = t
            .contacts()
            .iter()
            .filter(|c| !c.is_empty_slot() && c.adv_type != ADV_TYPE_NONE)
            .count();
        out.contacts = u16::try_from(n).unwrap_or(u16::MAX);
    }

    /// Uses all 64 bytes of the stored private key (not only the seed half), so an import with
    /// the same public key but a different second half yields a different root.
    fn sd_root_key(&self) -> Zeroizing<[u8; 32]> {
        sd_root_of(self.mesh.self_id())
    }

    fn sd_identity_key(&self) -> Option<Zeroizing<[u8; 64]>> {
        let blob = self.mesh.self_id().to_storage();
        let mut out = Zeroizing::new([0u8; 64]);
        out.copy_from_slice(&blob[32..]);
        Some(out)
    }

    fn sd_identity_gen(&self) -> u32 {
        self.handler().identity_gen
    }

    fn ui_overflow_forget(&mut self) {
        let h = self.h();
        h.ov.forget();
        h.ui_gen = h.ui_gen.wrapping_add(1);
    }

    fn ui_overflow_hold(&mut self) {
        self.h().ov.hold();
    }

    fn ui_overflow_restore(&mut self, records: &[u8]) -> Option<usize> {
        let keys = self.table_keys();
        let h = self.h();
        let n = h.ov.restore(records, |k| keys.binary_search(k).is_ok());
        h.ui_gen = h.ui_gen.wrapping_add(1);
        n
    }

    fn ui_overflow_active(&self) -> bool {
        self.handler().ov_on()
    }

    fn ui_overflow_enabled(&self) -> bool {
        self.handler().prefs.contact_overflow != 0
    }

    fn ui_set_overflow(&mut self, on: bool) {
        let h = self.h();
        if (h.prefs.contact_overflow != 0) != on {
            h.prefs.contact_overflow = u8::from(on);
            h.ov_save = true;
        }
    }

    fn ui_overflow_len(&self) -> usize {
        self.handler().ov.len()
    }

    fn ui_for_each_contact_record(&mut self, f: &mut dyn FnMut(&[u8; CONTACT_RECORD_SIZE])) {
        let t = self.zc.inner_mut().tables();
        for c in t
            .contacts()
            .iter()
            .filter(|c| !c.is_empty_slot() && c.adv_type != ADV_TYPE_NONE)
        {
            f(&c.to_record());
        }
        if self.handler().ov.is_empty() {
            return;
        }
        // A contact added back by other means (the app, an import) may still sit in the
        // overflow: the table's copy wins and the overflow forgets its own.
        let keys = self.table_keys();
        let ov = &mut self.h().ov;
        ov.remove_where(|k| keys.binary_search(k).is_ok());
        ov.iter().for_each(f);
    }
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// The keys of the internal table (empty and transient slots skipped), sorted. Empty when
    /// the heap cannot hold them (then nothing is recognised as a table contact).
    fn table_keys(&mut self) -> alloc::vec::Vec<[u8; 32]> {
        let t = self.zc.inner_mut().tables();
        let mut keys = alloc::vec::Vec::new();
        if keys.try_reserve_exact(t.contacts().len()).is_err() {
            return keys;
        }
        keys.extend(
            t.contacts()
                .iter()
                .filter(|c| !c.is_empty_slot() && c.adv_type != ADV_TYPE_NONE)
                .map(|c| c.id.pub_key),
        );
        sort_keys(&mut keys);
        keys
    }
}

/// Sorts `keys` ascending (a shell sort). Small on purpose: the library sort would add its own
/// copy for this element type, about 1.5 KiB of flash, for a list sorted once per UI refresh.
#[inline(never)]
fn sort_keys(keys: &mut [[u8; 32]]) {
    for gap in [701usize, 301, 132, 57, 23, 10, 4, 1] {
        for i in gap..keys.len() {
            let mut j = i;
            while j >= gap && keys[j - gap] > keys[j] {
                keys.swap(j, j - gap);
                j -= gap;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::vec;
    use std::vec::Vec;

    use meshcore::companion::*;
    use meshcore::rng::{CryptoRng, Rng};
    use meshcore::txt::TXT_TYPE_PLAIN;

    use super::*;
    use crate::cli::CliCaps;
    use crate::datastore::CompanionStore;
    use crate::effects::{Effects, SaveMask};
    use crate::prefs::{BuildDefaults, NodePrefs};
    use crate::role::{BootCfg, BootInPlace, MeshEvent};
    use crate::storage::ram::{RamStorage, block_on};
    use crate::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
    use crate::tx_guard::TxGate;
    use crate::ui_tap::{TapFrom, TapMsg, TapPacket, TapPktFrom};

    type Comp = CompanionRole<QueueRadio<32>, 24, 4>;
    const T0_RTC: u32 = 1_700_000_000;

    struct TestCrypto(XorShiftRng);
    impl Rng for TestCrypto {
        fn fill_bytes(&mut self, d: &mut [u8]) {
            self.0.fill_bytes(d);
        }
    }
    impl CryptoRng for TestCrypto {}

    struct Node {
        role: Box<Comp>,
        rig: Rig,
        t: u32,
    }

    impl Node {
        /// A booted, configured, app-connected companion (v-contact off).
        fn new(seed: u64) -> Self {
            let b = BuildDefaults::default();
            let mut p = NodePrefs::companion(&b);
            p.v_contact_enabled = 0;
            let mut store = RamStorage::<12, 6144>::new();
            block_on(CompanionStore::new(&mut store, b).save_prefs(&p)).expect("seed prefs");
            let cfg = BootCfg {
                firmware_version: "test",
                build_date: "test",
                manufacturer: "test",
                build: b,
                cli_caps: CliCaps::repeater(),
                build_epoch: 0,
                adv_blob_slots: 20,
            };
            let mut rig = Rig::new();
            rig.rtc = ManualRtc(T0_RTC);
            rig.rng = XorShiftRng(seed);
            let mut role = Box::new(Comp::blank(QueueRadio::new()));
            block_on(role.boot_in_place(
                &mut store,
                &cfg,
                &mut rig.sys(),
                &mut TestCrypto(XorShiftRng(seed ^ 0x5555)),
            ))
            .expect("boot");
            let mut n = Self { role, rig, t: 0 };
            n.rig.link.connect();
            n.step();
            n
        }

        fn step(&mut self) -> Effects {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            let fx = self
                .role
                .on_event(MeshEvent::LINK_RX | MeshEvent::TIMER, &mut sys);
            while self.rig.link.pop_tx().is_some() {}
            fx
        }

        fn cmd(&mut self, frame: &[u8]) {
            assert!(self.rig.link.push_rx(frame));
            self.step();
        }

        fn ui(&mut self, c: &UiCommand<'_>) -> UiReply {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            self.role.ui_command(c, &mut sys)
        }

        fn drain(&mut self) -> Rec {
            let mut r = Rec::default();
            self.role.ui_drain(&mut r);
            r
        }

        fn key(&self) -> [u8; 32] {
            self.role.identity().pub_key
        }

        fn prefix(&self) -> [u8; 6] {
            let mut p = [0; 6];
            p.copy_from_slice(&self.key()[..6]);
            p
        }
    }

    /// Runs both nodes for `ms`, delivering every transmitted frame to the other.
    fn run(a: &mut Node, b: &mut Node, ms: u32) {
        for _ in 0..ms / 10 {
            a.t += 10;
            b.t += 10;
            a.step();
            b.step();
            while let Some(f) = a.role.mesh.radio().tx_log.pop_front() {
                b.role.mesh.radio().push_rx(&f, 32, -60);
            }
            while let Some(f) = b.role.mesh.radio().tx_log.pop_front() {
                a.role.mesh.radio().push_rx(&f, 32, -60);
            }
        }
    }

    fn pair() -> (Node, Node) {
        let mut a = Node::new(1);
        let mut b = Node::new(2);
        for n in [&mut a, &mut b] {
            n.cmd(&[CMD_DEVICE_QUERY, 3]);
            n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
        }
        a.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        b.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        (a, b)
    }

    #[derive(Default)]
    struct Rec {
        msgs: Vec<(TapFrom, u8, u32, Vec<u8>)>,
        acks: Vec<u32>,
        pkts: Vec<TapPacket>,
        sent: Vec<Sent>,
        sent_hashes: Vec<[u8; 8]>,
        heard: Vec<crate::ui_tap::TapHeard>,
        traces: Vec<crate::ui_tap::TapTrace>,
        /// Per received message: its path bytes, encoded path length and RSSI.
        rx: Vec<(Vec<u8>, u8, i16)>,
    }

    /// A message the app sent, as tapped.
    #[derive(Debug, PartialEq)]
    struct Sent {
        to: TapFrom,
        ts: u32,
        attempt: u8,
        ack: u32,
        timeout_ms: u32,
        flood: bool,
        text: Vec<u8>,
    }

    impl TapSink for Rec {
        fn sent(&mut self, m: &crate::ui_tap::TapSent<'_>) {
            assert_eq!(m.origin, crate::ui_tap::TapOrigin::App);
            self.sent_hashes.push(m.hash);
            self.sent.push(Sent {
                to: m.to,
                ts: m.ts,
                attempt: m.attempt,
                ack: m.ack,
                timeout_ms: m.timeout_ms,
                flood: m.flood,
                text: m.text.to_vec(),
            });
        }
        fn message(&mut self, m: &TapMsg<'_>) {
            self.rx.push((m.path.to_vec(), m.path_len, m.rssi_dbm));
            self.msgs
                .push((m.from, m.txt_type, m.sender_ts, m.text.to_vec()));
        }
        fn acked(&mut self, ack: u32, _rtt_ms: u32) {
            self.acks.push(ack);
        }
        fn dropped(&mut self, _n: u16) {}
        fn packet(&mut self, p: &TapPacket) {
            self.pkts.push(*p);
        }
        fn heard(&mut self, h: &crate::ui_tap::TapHeard) {
            self.heard.push(*h);
        }
        fn trace(&mut self, t: &crate::ui_tap::TapTrace) {
            self.traces.push(*t);
        }
    }

    #[test]
    fn the_screen_stores_the_wifi_credentials_in_the_prefs() {
        let mut n = Node::new(7);
        let pwd63 = [b'p'; 63];
        assert!(n.role.ui_set_wifi(b"Home Net", Some(&pwd63)));
        assert!(
            n.step().save.contains(SaveMask::PREFS),
            "saved at the next step"
        );
        let p = n.role.prefs().clone();
        assert_eq!(crate::prefs::cstr_bytes(&p.wifi_ssid), b"Home Net");
        assert_eq!(crate::prefs::cstr_bytes(&p.wifi_pwd), pwd63);
        // The prefs file keeps all 63 bytes and the key names: a restart reads the same back.
        let b = BuildDefaults::default();
        let mut store = RamStorage::<12, 6144>::new();
        let mut cs = CompanionStore::new(&mut store, b);
        block_on(cs.save_prefs(&p)).expect("save");
        let mut q = NodePrefs::companion(&b);
        block_on(cs.load_prefs(&mut q)).expect("load");
        assert_eq!(q.wifi_ssid, p.wifi_ssid);
        assert_eq!(q.wifi_pwd, p.wifi_pwd);
        // A shorter password replaces the longer one whole: no tail of the old one is left.
        assert!(n.role.ui_set_wifi(b"Home Net", Some(b"12345678")));
        let p = n.role.prefs();
        assert_eq!(&p.wifi_pwd[..8], b"12345678");
        assert!(p.wifi_pwd[8..].iter().all(|&b| b == 0));
        // Keep the password, change the name.
        n.role.wifi_staged = false;
        assert!(n.role.ui_set_wifi(b"Lab", None));
        assert!(n.role.wifi_staged, "the new network waits for the reboot");
        assert_eq!(crate::prefs::cstr_bytes(&n.role.prefs().wifi_ssid), b"Lab");
        assert_eq!(
            crate::prefs::cstr_bytes(&n.role.prefs().wifi_pwd),
            b"12345678"
        );
        // An open network: the password goes.
        assert!(n.role.ui_set_wifi(b"Cafe", Some(b"")));
        assert!(n.role.prefs().wifi_pwd.iter().all(|&b| b == 0));
    }

    #[test]
    fn wifi_credentials_the_prefs_cannot_keep_are_refused_untouched() {
        let mut n = Node::new(8);
        assert!(n.role.ui_set_wifi(b"Home", Some(b"secret-1")));
        n.step();
        let before = n.role.prefs().clone();
        for (ssid, pwd) in [
            (&b""[..], None),
            (&[b's'; 33][..], None),
            (b"Home", Some(&[b'p'; 64][..])),
            (b"Ho\0me", None),
            (b"Home", Some(&b"pa\0ss-word"[..])),
        ] {
            assert!(!n.role.ui_set_wifi(ssid, pwd));
        }
        assert!(!n.step().save.contains(SaveMask::PREFS), "nothing to save");
        let after = n.role.prefs();
        assert_eq!(after.wifi_ssid, before.wifi_ssid);
        assert_eq!(after.wifi_pwd, before.wifi_pwd);
        // The 32-byte name fits.
        assert!(n.role.ui_set_wifi(&[b's'; 32], None));
    }

    #[test]
    fn a_wifi_password_that_cannot_work_is_refused_untouched() {
        let mut n = Node::new(9);
        assert!(n.role.ui_set_wifi(b"Home", Some(b"secret-1")));
        n.step();
        let before = n.role.prefs().clone();
        for pwd in [&b"1"[..], b"1234567"] {
            assert!(!n.role.ui_set_wifi(b"Lab", Some(pwd)));
        }
        assert!(!n.step().save.contains(SaveMask::PREFS), "nothing to save");
        assert_eq!(n.role.prefs().wifi_ssid, before.wifi_ssid);
        assert_eq!(n.role.prefs().wifi_pwd, before.wifi_pwd);
        // An empty password is an open network.
        assert!(n.role.ui_set_wifi(b"Lab", Some(b"")));
    }

    #[test]
    fn every_received_packet_is_tapped_without_its_payload() {
        use meshcore::consts::{PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_GRP_TXT, PAYLOAD_TYPE_TXT_MSG};
        let (mut a, mut b) = pair();
        // The pairing adverts went through the tap: one carries b's key prefix.
        let r = a.drain();
        let adv = r
            .pkts
            .iter()
            .find(|p| p.payload_type == PAYLOAD_TYPE_ADVERT)
            .expect("advert tapped");
        assert_eq!(adv.from, TapPktFrom::Key(b.prefix()));
        assert_eq!((adv.hops, adv.snr_x4, adv.rssi_dbm), (0, 32, -60));
        // The test boots with build epoch 0, so the clock counts as set.
        assert!(adv.time.is_some_and(|t| t >= T0_RTC));
        let mut f = vec![CMD_SEND_TXT_MSG, TXT_TYPE_PLAIN, 0];
        f.extend_from_slice(&(T0_RTC + 3).to_le_bytes());
        f.extend_from_slice(&a.key()[..6]);
        f.extend_from_slice(b"secret words");
        b.cmd(&f);
        let mut g = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
        g.extend_from_slice(&(T0_RTC + 4).to_le_bytes());
        g.extend_from_slice(b"to all");
        b.cmd(&g);
        run(&mut a, &mut b, 3000);
        let r = a.drain();
        let dm = r
            .pkts
            .iter()
            .find(|p| p.payload_type == PAYLOAD_TYPE_TXT_MSG)
            .expect("direct text tapped");
        assert_eq!(dm.from, TapPktFrom::Hash(b.key()[0]), "the source hash");
        let ch = r
            .pkts
            .iter()
            .find(|p| p.payload_type == PAYLOAD_TYPE_GRP_TXT)
            .expect("channel text tapped");
        assert_eq!(
            ch.from,
            TapPktFrom::Unknown,
            "a channel message names no sender"
        );
        // b heard a's ACK of the DM.
        assert!(!b.drain().pkts.is_empty());
        // Drained: nothing waits.
        assert!(a.drain().pkts.is_empty());
    }

    #[test]
    fn received_dm_and_channel_message_are_tapped() {
        let (mut a, mut b) = pair();
        a.drain();
        let mut f = vec![CMD_SEND_TXT_MSG, TXT_TYPE_PLAIN, 0];
        f.extend_from_slice(&(T0_RTC + 3).to_le_bytes());
        f.extend_from_slice(&a.key()[..6]);
        f.extend_from_slice(b"hello a");
        b.cmd(&f);
        let mut g = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
        g.extend_from_slice(&(T0_RTC + 4).to_le_bytes());
        g.extend_from_slice(b"to all");
        b.cmd(&g);
        run(&mut a, &mut b, 3000);
        let r = a.drain();
        let dm = r
            .msgs
            .iter()
            .find(|m| m.0 == TapFrom::Contact(b.prefix()))
            .expect("DM tapped");
        assert_eq!((dm.1, dm.2), (TXT_TYPE_PLAIN, T0_RTC + 3));
        assert_eq!(meshcore::txt::c_str(&dm.3), b"hello a");
        let ch = r
            .msgs
            .iter()
            .find(|m| m.0 == TapFrom::Channel(0))
            .expect("channel message tapped");
        assert!(meshcore::txt::c_str(&ch.3).ends_with(b": to all"));
        // Drained: the ring is empty now.
        assert!(a.drain().msgs.is_empty());
        // The app's offline queue still holds both.
        assert_eq!(a.role.handler().offline_queue_len(), 2);
    }

    /// A `CMD_SEND_TXT_MSG` frame to `to`.
    fn txt_frame(txt_type: u8, attempt: u8, ts: u32, to: &[u8], text: &[u8]) -> Vec<u8> {
        let mut f = vec![CMD_SEND_TXT_MSG, txt_type, attempt];
        f.extend_from_slice(&ts.to_le_bytes());
        f.extend_from_slice(to);
        f.extend_from_slice(text);
        f
    }

    /// A `CMD_SEND_CHANNEL_TXT_MSG` frame.
    fn chan_frame(txt_type: u8, idx: u8, ts: u32, text: &[u8]) -> Vec<u8> {
        let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, txt_type, idx];
        f.extend_from_slice(&ts.to_le_bytes());
        f.extend_from_slice(text);
        f
    }

    #[test]
    fn an_app_dm_is_tapped_as_sent_with_its_ack_and_a_retry_again() {
        let (mut a, b) = pair();
        a.drain();
        let ts = T0_RTC + 9;
        a.cmd(&txt_frame(
            TXT_TYPE_PLAIN,
            0,
            ts,
            &b.prefix(),
            b"from the app",
        ));
        let r = a.drain();
        assert!(r.msgs.is_empty(), "not a received message");
        assert_eq!(r.sent.len(), 1);
        let s = &r.sent[0];
        assert_eq!(
            (s.to, s.ts, s.attempt),
            (TapFrom::Contact(b.prefix()), ts, 0)
        );
        assert!(s.ack != 0 && s.timeout_ms > 0, "{s:?}");
        assert_eq!(s.text, b"from the app");
        let first_ack = s.ack;
        // The app's retry: same timestamp, next attempt, a new ACK hash.
        a.cmd(&txt_frame(
            TXT_TYPE_PLAIN,
            1,
            ts,
            &b.prefix(),
            b"from the app",
        ));
        let r = a.drain();
        assert_eq!(r.sent.len(), 1);
        assert_eq!((r.sent[0].ts, r.sent[0].attempt), (ts, 1));
        assert_ne!(r.sent[0].ack, first_ack, "a retry has its own ACK");
        assert!(a.drain().sent.is_empty(), "drained once");
    }

    #[test]
    fn an_app_channel_message_is_tapped_without_the_name_prefix() {
        let (mut a, _b) = pair();
        a.drain();
        a.cmd(&chan_frame(TXT_TYPE_PLAIN, 0, T0_RTC + 5, b"to everyone"));
        let r = a.drain();
        assert_eq!(
            r.sent,
            [Sent {
                to: TapFrom::Channel(0),
                ts: T0_RTC + 5,
                attempt: 0,
                ack: 0,
                timeout_ms: 0,
                flood: false,
                text: b"to everyone".to_vec(),
            }]
        );
    }

    #[test]
    fn sends_that_fail_or_are_not_chat_are_not_tapped() {
        let (mut a, b) = pair();
        a.drain();
        let ts = T0_RTC + 2;
        // No such contact; a frame too short; a text type the node does not send.
        a.cmd(&txt_frame(TXT_TYPE_PLAIN, 0, ts, &[0xEE; 6], b"x"));
        a.cmd(&[CMD_SEND_TXT_MSG, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        a.cmd(&txt_frame(9, 0, ts, &b.prefix(), b"x"));
        // No such channel (an unused slot, and past the table); a channel message of another text type; a frame under 7 bytes.
        a.cmd(&chan_frame(TXT_TYPE_PLAIN, 3, ts, b"x"));
        a.cmd(&chan_frame(TXT_TYPE_PLAIN, 200, ts, b"x"));
        a.cmd(&chan_frame(1, 0, ts, b"x"));
        a.cmd(&[CMD_SEND_CHANNEL_TXT_MSG, 0, 0, 1, 2]);
        assert!(a.drain().sent.is_empty());
    }

    #[test]
    fn an_app_cli_data_exchange_is_not_tapped() {
        let (mut a, b) = pair();
        a.drain();
        for t in [
            meshcore::txt::TXT_TYPE_CLI_DATA,
            meshcore::txt::TXT_TYPE_CLI_COMMAND,
        ] {
            a.cmd(&txt_frame(t, 0, T0_RTC + 1, &b.prefix(), b"ver"));
        }
        let r = a.drain();
        assert!(r.sent.is_empty() && r.msgs.is_empty());
    }

    #[test]
    fn a_message_sent_from_the_screen_is_not_tapped_as_sent() {
        let (mut a, b) = pair();
        a.drain();
        let r = a.ui(&UiCommand::SendDm {
            to: b.prefix(),
            attempt: 0,
            ts: None,
            text: b"typed here",
        });
        assert!(matches!(r, UiReply::DmSent { .. }));
        assert!(matches!(
            a.ui(&UiCommand::SendChannel {
                idx: 0,
                text: b"too"
            }),
            UiReply::ChannelSent { .. }
        ));
        assert!(a.drain().sent.is_empty());
    }

    #[test]
    fn ui_dm_goes_out_and_its_ack_is_tapped() {
        let (mut a, mut b) = pair();
        a.drain();
        let r = a.ui(&UiCommand::SendDm {
            to: b.prefix(),
            attempt: 0,
            ts: None,
            text: b"hi b",
        });
        let UiReply::DmSent {
            ts,
            ack,
            timeout_ms,
            ..
        } = r
        else {
            panic!("not sent: {r:?}");
        };
        assert!(ts >= T0_RTC && ack != 0 && timeout_ms > 0);
        run(&mut a, &mut b, 4000);
        let rb = b.drain();
        assert!(
            rb.msgs
                .iter()
                .any(|m| m.0 == TapFrom::Contact(a.prefix()) && m.2 == ts)
        );
        assert_eq!(a.drain().acks, [ack], "the matched ACK is tapped once");

        // A given timestamp is kept (a retry).
        let r = a.ui(&UiCommand::SendDm {
            to: b.prefix(),
            attempt: 1,
            ts: Some(ts),
            text: b"hi b",
        });
        assert!(matches!(r, UiReply::DmSent { ts: t, .. } if t == ts));
    }

    #[test]
    fn ui_channel_and_advert_commands_queue_packets() {
        let (mut a, _b) = pair();
        while a.role.mesh.radio().tx_log.pop_front().is_some() {}
        assert!(matches!(
            a.ui(&UiCommand::SendChannel { idx: 0, text: b"x" }),
            UiReply::ChannelSent { .. }
        ));
        assert_eq!(
            a.ui(&UiCommand::Advert { flood: false }),
            UiReply::AdvertSent
        );
        for _ in 0..300 {
            a.t += 10;
            a.step();
        }
        assert!(a.role.mesh.radio().tx_log.len() >= 2);
    }

    #[test]
    fn ui_commands_are_refused_with_a_reason() {
        let (mut a, b) = pair();
        assert_eq!(
            a.ui(&UiCommand::SendDm {
                to: [0xEE; 6],
                attempt: 0,
                ts: None,
                text: b"x",
            }),
            UiReply::Refused(UiRefusal::NotFound)
        );
        assert_eq!(
            a.ui(&UiCommand::SendChannel { idx: 3, text: b"x" }),
            UiReply::Refused(UiRefusal::NotFound)
        );
        let long = [b'a'; MAX_TEXT_LEN + 1];
        assert_eq!(
            a.ui(&UiCommand::SendDm {
                to: b.prefix(),
                attempt: 0,
                ts: None,
                text: &long,
            }),
            UiReply::Refused(UiRefusal::TooLong)
        );
        assert_eq!(
            a.ui(&UiCommand::SendDm {
                to: b.prefix(),
                attempt: 4,
                ts: None,
                text: &long[..MAX_TEXT_LEN - 1],
            }),
            UiReply::Refused(UiRefusal::TooLong),
            "past the third retry the attempt byte costs two text bytes"
        );
        a.rig.radio.gate = TxGate::Unconfigured;
        for c in [
            UiCommand::Advert { flood: true },
            UiCommand::SendChannel { idx: 0, text: b"x" },
        ] {
            assert_eq!(a.ui(&c), UiReply::Refused(UiRefusal::TxOff));
        }
    }

    #[test]
    fn tables_gen_moves_on_contact_changes_and_tables_are_lent() {
        let mut a = Node::new(1);
        let mut b = Node::new(2);
        let g0 = a.role.ui_tables_gen();
        let mut n = 0;
        a.role.ui_for_each_contact(&mut |_| n += 1);
        assert_eq!(n, 0);
        b.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        assert_ne!(a.role.ui_tables_gen(), g0);
        let mut keys = Vec::new();
        a.role.ui_for_each_contact(&mut |c| keys.push(c.id.pub_key));
        assert_eq!(keys, [b.key()]);
        let mut chans = Vec::new();
        a.role
            .ui_for_each_channel(&mut |i, d| chans.push((i, d.name_bytes().to_vec())));
        assert_eq!(chans, [(0, b"Public".to_vec())]);

        let mut f = NodeFacts::default();
        a.role.ui_facts(&mut f, T0_RTC + 10);
        assert_eq!(f.pub_key, a.key());
        assert_eq!(f.contacts, 1);
        assert!(f.clock_valid);
        assert!(f.freq_khz > 100_000 && f.bw_hz > 1000 && f.sf >= 5);
        assert_eq!(f.snap.recent_count, 1);
        assert!(a.role.ui_role().is_some(), "the companion offers a UI side");
    }

    /// A fixed identity from a seed byte (the key is the clamped SHA-512 expansion).
    fn fixed_id(seed_byte: u8) -> LocalIdentity {
        LocalIdentity::from_seed(&[seed_byte; 32])
    }

    fn hex(b: &[u8]) -> std::string::String {
        use core::fmt::Write;
        b.iter().fold(std::string::String::new(), |mut s, x| {
            write!(s, "{x:02x}").expect("write to String");
            s
        })
    }

    #[test]
    fn sd_root_known_answer() {
        let id = fixed_id(7);
        let blob = id.to_storage();
        // Independent derivation straight from hkdf over the 64 stored private key bytes.
        let (prk, _) = Hkdf::<Sha256>::extract(Some(b"embermesh/sd/v1"), &blob[32..]);
        let root = sd_root_of(&id);
        assert_eq!(root[..], prk[..]);
        assert_eq!(
            hex(&root[..]),
            "42ec19e095f597343f9017ade081de1a8323765dfc902723fb56154f94f5f0a9",
            "the SD root key derivation changed: existing cards would not open"
        );
    }

    #[test]
    fn sd_root_differs_per_key_and_uses_all_64_bytes() {
        assert_ne!(sd_root_of(&fixed_id(7))[..], sd_root_of(&fixed_id(8))[..]);
        // Same public key (it comes from the first half), different second half.
        let a = fixed_id(7);
        let mut raw = Zeroizing::new([0u8; 64]);
        raw.copy_from_slice(&a.to_storage()[32..]);
        raw[63] ^= 0x01;
        let b = LocalIdentity::import(&raw[..]).expect("import");
        assert_eq!(a.identity().pub_key, b.identity().pub_key);
        assert_ne!(sd_root_of(&a)[..], sd_root_of(&b)[..]);
    }

    #[test]
    fn sd_root_of_the_role_matches_its_identity_and_no_debug_shows_keys() {
        let n = Node::new(3);
        let root = n.role.sd_root_key();
        assert_eq!(root[..], sd_root_of(n.role.mesh.self_id())[..]);
        let key = n
            .role
            .sd_identity_key()
            .expect("the companion exports its key");
        assert_eq!(key[..], n.role.mesh.self_id().to_storage()[32..]);
        assert_ne!(*root, [0u8; 32]);
        let prv = n.role.mesh.self_id().to_storage();
        let dbg = std::format!("{:?} {:?}", n.role, n.role.mesh.self_id());
        for secret in [&prv[32..], &root[..]] {
            assert!(!dbg.contains(&hex(secret)));
            assert!(!dbg.contains(&std::format!("{secret:?}")));
        }
    }

    #[test]
    fn nothing_goes_into_an_overflow_that_is_not_saved() {
        let mut n = Node::new(3);
        n.role.ui_set_overflow(true);
        n.fill();
        assert_eq!(n.role.ui_overflow_restore(&[]), Some(0));
        n.role.ui_overflow_hold();
        // As without a card: the table is full, and the user has not allowed to overwrite.
        n.hear(&peer(100), T0_RTC, T0_RTC + 100);
        assert!(!n.in_table(&peer(100)) && n.in_table(&peer(1)));
        assert_eq!(n.role.ui_overflow_len(), 0);
        // The next whole restore turns it on again.
        assert_eq!(n.role.ui_overflow_restore(&[]), Some(0));
        n.hear(&peer(101), T0_RTC, T0_RTC + 200);
        assert!(n.in_table(&peer(101)));
        assert_eq!(n.role.ui_overflow_len(), 1);
    }

    #[test]
    fn the_overflow_is_forgotten_as_after_a_start() {
        let mut n = Node::new(3);
        n.role.ui_set_overflow(true);
        let rec = ContactInfo::new(*peer(1).identity());
        let mut rec = rec.to_record();
        rec[crate::roles::companion::overflow::rec::KIND] = 1;
        assert_eq!(n.role.ui_overflow_restore(&rec), Some(1));
        assert!(n.role.ui_overflow_active());
        let tables = n.role.ui_tables_gen();
        n.role.ui_overflow_forget();
        assert!(!n.role.ui_overflow_active() && n.role.ui_overflow_enabled());
        assert_eq!(n.role.ui_overflow_len(), 0);
        assert_ne!(n.role.ui_tables_gen(), tables);
    }

    // ---- contact overflow ------------------------------------------------------------------

    /// Real (non-transient) contact slots of the test build.
    const REAL: usize = 24 - meshcore::chat::MAX_ANON_CONTACTS;

    /// A peer identity from a seed number (never 0: Node::new uses small seeds for itself).
    fn peer(n: u16) -> LocalIdentity {
        let mut seed = [0xA5u8; 32];
        seed[..2].copy_from_slice(&n.to_le_bytes());
        LocalIdentity::from_seed(&seed)
    }

    /// The raw frame of a signed zero-hop flood advert of `id` (a chat node named `name`) at `ts`.
    fn advert_frame_named(id: &LocalIdentity, ts: u32, name: &[u8]) -> Vec<u8> {
        use meshcore::advert::{ADV_TYPE_CHAT, AdvertDataBuilder};
        use meshcore::consts::MAX_ADVERT_DATA_SIZE;
        use meshcore::consts::{PAYLOAD_TYPE_ADVERT, PH_TYPE_SHIFT, ROUTE_TYPE_FLOOD};
        use meshcore::packet::Packet;
        let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
        let n = AdvertDataBuilder::new(ADV_TYPE_CHAT)
            .name(name)
            .encode_to(&mut app);
        let key = id.identity().pub_key;
        let mut msg = Vec::new();
        msg.extend_from_slice(&key);
        msg.extend_from_slice(&ts.to_le_bytes());
        msg.extend_from_slice(&app[..n]);
        let sig = id.sign(&msg);
        let mut p = Packet::new();
        p.header = (PAYLOAD_TYPE_ADVERT << PH_TYPE_SHIFT) | ROUTE_TYPE_FLOOD;
        let mut pl = Vec::new();
        pl.extend_from_slice(&key);
        pl.extend_from_slice(&ts.to_le_bytes());
        pl.extend_from_slice(&sig);
        pl.extend_from_slice(&app[..n]);
        p.payload[..pl.len()].copy_from_slice(&pl);
        p.payload_len = pl.len() as u8;
        let mut raw = [0u8; meshcore::consts::MAX_TRANS_UNIT];
        let len = p.write_to(&mut raw);
        raw[..len].to_vec()
    }

    impl Node {
        /// Hears `id`'s advert at `ts`, with the wall clock at `rtc` (the contact's `lastmod`).
        fn hear(&mut self, id: &LocalIdentity, ts: u32, rtc: u32) {
            self.hear_named(id, ts, rtc, b"peer");
        }

        /// [`Node::hear`] with the advertised name `name`.
        fn hear_named(&mut self, id: &LocalIdentity, ts: u32, rtc: u32, name: &[u8]) {
            self.rig.rtc = ManualRtc(rtc);
            let f = advert_frame_named(id, ts, name);
            assert!(self.role.mesh.radio().push_rx(&f, 32, -60));
            for _ in 0..100 {
                self.t += 20;
                self.step();
            }
        }

        fn in_table(&mut self, id: &LocalIdentity) -> bool {
            let key = id.identity().pub_key;
            self.role
                .zc
                .inner_mut()
                .tables()
                .contact_index(&key, 32)
                .is_some()
        }

        fn in_overflow(&self, id: &LocalIdentity) -> bool {
            self.role.handler().ov.get(&id.identity().pub_key).is_some()
        }

        fn real_contacts(&mut self) -> usize {
            let mut n = 0;
            self.role.ui_for_each_contact(&mut |_| n += 1);
            n
        }

        fn snapshot(&mut self) -> Vec<[u8; CONTACT_RECORD_SIZE]> {
            let mut v = Vec::new();
            self.role.ui_for_each_contact_record(&mut |r| v.push(*r));
            v
        }

        /// Fills the table with peers 1..=REAL, heard one second apart.
        fn fill(&mut self) {
            for i in 1..=REAL as u16 {
                self.hear(&peer(i), T0_RTC, T0_RTC + u32::from(i));
            }
            assert_eq!(self.real_contacts(), REAL);
        }
    }

    #[test]
    fn without_a_card_a_full_table_refuses_new_contacts_as_before() {
        let mut n = Node::new(41);
        n.fill();
        assert!(!n.role.ui_overflow_active());
        n.hear(&peer(100), T0_RTC, T0_RTC + 100);
        assert!(
            !n.in_table(&peer(100)),
            "the 'overwrite oldest' pref is off"
        );
        assert_eq!(n.real_contacts(), REAL);
        assert_eq!(n.role.ui_overflow_len(), 0);
        assert!(n.in_table(&peer(1)));
        // The snapshot is the table alone.
        assert_eq!(n.snapshot().len(), REAL);
    }

    #[test]
    fn a_full_table_moves_the_least_recently_heard_to_the_overflow() {
        let mut n = Node::new(42);
        let g0 = n.role.ui_tables_gen();
        n.role.ui_set_overflow(true);
        assert_eq!(n.role.ui_overflow_restore(&[]), Some(0));
        assert!(n.role.ui_overflow_active());
        assert_ne!(
            n.role.ui_tables_gen(),
            g0,
            "a restore asks for a new snapshot"
        );
        n.fill();
        // Peer 1 is the least recently heard; give it a path and a flag to keep.
        {
            let key = peer(1).identity().pub_key;
            let mut t = n.role.zc.inner_mut().tables();
            let c = t.lookup_contact_by_pub_key(&key, 32).expect("peer 1");
            c.out_path_len = 2;
            c.out_path[..2].copy_from_slice(&[0x11, 0x22]);
            c.flags = 0b100;
            c.sync_since = 77;
        }
        n.hear(&peer(100), T0_RTC, T0_RTC + 100);
        assert!(n.in_table(&peer(100)));
        assert!(!n.in_table(&peer(1)) && n.in_overflow(&peer(1)));
        assert_eq!(n.real_contacts(), REAL, "the internal cap holds");
        assert_eq!(n.role.ui_overflow_len(), 1);

        // Peer 1 is heard again: it swaps back in with its path and flags, and the next least
        // recently heard (peer 2) moves out.
        n.hear(&peer(1), T0_RTC + 5, T0_RTC + 200);
        assert!(n.in_table(&peer(1)) && !n.in_overflow(&peer(1)));
        assert!(!n.in_table(&peer(2)) && n.in_overflow(&peer(2)));
        assert_eq!(n.real_contacts(), REAL);
        let key = peer(1).identity().pub_key;
        let mut t = n.role.zc.inner_mut().tables();
        let c = t.lookup_contact_by_pub_key(&key, 32).expect("peer 1 back");
        assert_eq!((c.out_path_len, &c.out_path[..2]), (2, &[0x11, 0x22][..]));
        assert_eq!((c.flags, c.sync_since), (0b100, 77));
        assert_eq!(c.last_advert_timestamp, T0_RTC + 5);
        assert_eq!(c.lastmod, T0_RTC + 200);
    }

    #[test]
    fn a_replayed_advert_of_an_overflow_contact_changes_nothing() {
        let mut n = Node::new(43);
        n.role.ui_set_overflow(true);
        n.role.ui_overflow_restore(&[]);
        n.fill();
        n.hear(&peer(100), T0_RTC, T0_RTC + 100);
        assert!(n.in_overflow(&peer(1)));
        // The same advert again (timestamp not newer than the stored one).
        n.hear(&peer(1), T0_RTC, T0_RTC + 300);
        assert!(n.in_overflow(&peer(1)) && !n.in_table(&peer(1)));
        assert!(n.in_table(&peer(2)), "nobody was evicted");
    }

    #[test]
    fn favourites_are_never_moved_to_the_overflow() {
        let mut n = Node::new(44);
        n.role.ui_set_overflow(true);
        n.role.ui_overflow_restore(&[]);
        n.fill();
        for i in [1u16, 2] {
            let key = peer(i).identity().pub_key;
            let mut t = n.role.zc.inner_mut().tables();
            t.lookup_contact_by_pub_key(&key, 32).expect("peer").flags |= 1;
        }
        for i in 0..4u16 {
            n.hear(&peer(200 + i), T0_RTC, T0_RTC + 300 + u32::from(i));
        }
        assert!(n.in_table(&peer(1)) && n.in_table(&peer(2)));
        for i in 3..=6u16 {
            assert!(n.in_overflow(&peer(i)), "peer {i}");
        }
        assert_eq!(n.real_contacts(), REAL);
    }

    #[test]
    fn the_snapshot_is_the_full_list_once_and_restores_at_boot() {
        let mut n = Node::new(45);
        n.role.ui_set_overflow(true);
        n.role.ui_overflow_restore(&[]);
        n.fill();
        for i in 0..3u16 {
            n.hear(&peer(100 + i), T0_RTC, T0_RTC + 100 + u32::from(i));
        }
        assert_eq!(n.role.ui_overflow_len(), 3);
        // A table contact also left in the overflow (added back by the app, say) is listed once.
        let dup = n.snapshot()[0];
        assert!(n.role.h().ov.insert(dup));
        assert_eq!(n.role.ui_overflow_len(), 4);
        let snap = n.snapshot();
        assert_eq!(snap.len(), REAL + 3);
        let mut keys: Vec<[u8; 32]> = snap
            .iter()
            .map(|r| *r.first_chunk::<32>().expect("key"))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), REAL + 3, "each contact once");
        assert_eq!(n.role.ui_overflow_len(), 3, "the duplicate was forgotten");

        // Boot again: the table comes back from flash, the overflow from the card snapshot.
        let bytes: Vec<u8> = snap.iter().flatten().copied().collect();
        n.role.h().ov = super::super::overflow::Overflow::new(super::super::overflow::OVERFLOW_CAP);
        assert!(!n.role.ui_overflow_active());
        assert_eq!(n.role.ui_overflow_restore(&bytes), Some(3));
        for i in 1..=3u16 {
            assert!(n.in_overflow(&peer(i)), "peer {i}");
        }
        assert!(
            !n.in_overflow(&peer(100)),
            "table contacts stay out of the overflow"
        );
        // A restored contact swaps in when heard, as one evicted this boot does.
        n.hear(&peer(2), T0_RTC + 9, T0_RTC + 900);
        assert!(n.in_table(&peer(2)) && !n.in_overflow(&peer(2)));
        assert_eq!(n.real_contacts(), REAL);
    }

    #[test]
    fn the_overflow_is_off_by_default_even_with_a_card() {
        let mut n = Node::new(46);
        assert!(!n.role.ui_overflow_enabled());
        // A card was read (empty list), the setting is off: the table refuses, as before.
        n.role.ui_overflow_restore(&[]);
        assert!(!n.role.ui_overflow_active());
        n.fill();
        n.hear(&peer(100), T0_RTC, T0_RTC + 100);
        assert!(!n.in_table(&peer(100)), "overwrite-oldest pref is off");
        assert_eq!(n.role.ui_overflow_len(), 0);
        assert_eq!(n.snapshot().len(), REAL, "the card still gets a copy");
    }

    #[test]
    fn off_respects_the_overwrite_oldest_pref_and_keeps_nothing() {
        let mut n = Node::new(47);
        n.role.ui_overflow_restore(&[]);
        n.role.h().prefs.autoadd_config |= meshcore::companion::AUTO_ADD_OVERWRITE_OLDEST;
        n.fill();
        n.hear(&peer(100), T0_RTC, T0_RTC + 100);
        assert!(n.in_table(&peer(100)) && !n.in_table(&peer(1)));
        assert!(!n.in_overflow(&peer(1)), "no eviction to the overflow");
        assert_eq!(n.role.ui_overflow_len(), 0);
        // Heard again: no swap-in, it is a new contact that evicts another.
        n.hear(&peer(1), T0_RTC + 5, T0_RTC + 200);
        assert!(n.in_table(&peer(1)));
        assert!(!n.in_table(&peer(2)) && !n.in_overflow(&peer(2)));
    }

    #[test]
    fn off_keeps_card_only_contacts_in_the_snapshot_until_turned_on() {
        // An earlier ON session: three contacts only the card holds.
        let mut n = Node::new(48);
        n.role.ui_set_overflow(true);
        n.role.ui_overflow_restore(&[]);
        n.fill();
        for i in 0..3u16 {
            n.hear(&peer(100 + i), T0_RTC, T0_RTC + 100 + u32::from(i));
        }
        let bytes: Vec<u8> = n.snapshot().iter().flatten().copied().collect();
        assert_eq!(bytes.len(), (REAL + 3) * CONTACT_RECORD_SIZE);

        // Boot with the setting off and the same table: the card's extras are loaded, frozen.
        let mut m = Node::new(48);
        m.fill();
        assert!(!m.role.ui_overflow_enabled());
        assert_eq!(m.role.ui_overflow_restore(&bytes), Some(3));
        assert!(!m.role.ui_overflow_active());
        assert_eq!(m.snapshot().len(), REAL + 3, "nothing was dropped");
        m.hear(&peer(100), T0_RTC + 9, T0_RTC + 900);
        assert!(
            m.in_overflow(&peer(100)) && !m.in_table(&peer(100)),
            "refused, still held"
        );
        let before = m.snapshot().len();
        assert_eq!(
            before,
            REAL + 3,
            "an advert off does not lose a card contact"
        );
        // Turned on without a restart: a frozen contact swaps in when heard again.
        m.role.ui_set_overflow(true);
        assert!(m.role.ui_overflow_active());
        let card_only = (0..3u16)
            .map(|i| peer(100 + i))
            .find(|p| m.in_overflow(p))
            .expect("a card-only contact");
        m.hear(&card_only, T0_RTC + 50, T0_RTC + 1000);
        assert!(m.in_table(&card_only) && !m.in_overflow(&card_only));
        assert_eq!(m.snapshot().len(), REAL + 3);
    }

    impl Node {
        fn set(&mut self, s: &UiSetting<'_>) -> UiSettingReply {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            self.role.ui_setting(s, &mut sys)
        }

        /// Runs a CLI line as the USB console does.
        fn console(&mut self, line: &[u8]) -> std::string::String {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            let mut fx = Effects::NONE;
            let r = self
                .role
                .run_cli(line, 0, super::CliSource::Console, &mut sys, &mut fx);
            let h = self.role.h();
            h.ui_save |= fx.save;
            std::string::String::from_utf8_lossy(r.as_bytes()).into_owned()
        }

        fn facts(&mut self) -> NodeFacts {
            let mut f = NodeFacts::default();
            self.role.ui_facts(&mut f, T0_RTC);
            f
        }
    }

    fn name_of(n: &Node) -> &[u8] {
        meshcore::txt::c_str(&n.role.handler().prefs.node_name)
    }

    #[test]
    fn a_name_from_the_screen_is_saved_like_set_name() {
        let mut n = Node::new(60);
        assert_eq!(
            n.set(&UiSetting::Name(b"Trail Deck")),
            UiSettingReply::Saved
        );
        assert_eq!(name_of(&n), b"Trail Deck");
        assert!(
            n.step().save.contains(SaveMask::PREFS),
            "saved at the next step"
        );
        assert!(!n.step().save.contains(SaveMask::PREFS));
        // The same as the CLI's result for the same line.
        let mut m = Node::new(60);
        assert_eq!(m.console(b"set name Trail Deck"), "OK");
        assert_eq!(name_of(&m), name_of(&n));
        // A name longer than the field is cut by the CLI, as from the console.
        assert_eq!(n.set(&UiSetting::Name(&[b'x'; 40])), UiSettingReply::Saved);
        assert_eq!(name_of(&n).len(), 31);
    }

    #[test]
    fn a_name_the_cli_refuses_changes_nothing() {
        let mut n = Node::new(61);
        let before = name_of(&n).to_vec();
        for bad in [&b"a:b"[..], b"[x]", b"a,b", b"q?", b"st*r", b"back\\slash"] {
            assert_eq!(n.set(&UiSetting::Name(bad)), UiSettingReply::Refused);
        }
        // Bytes a CLI line cannot carry are refused before it.
        for bad in [&b""[..], b"a\nb", b"a\rb", b"\x7f"] {
            assert_eq!(n.set(&UiSetting::Name(bad)), UiSettingReply::Refused);
        }
        assert_eq!(name_of(&n), &before[..]);
        assert!(!n.step().save.contains(SaveMask::PREFS));
    }

    #[test]
    fn a_preset_from_the_screen_waits_for_the_restart_like_set_radio() {
        let mut n = Node::new(62);
        let running = n.rig.radio.modem_cfg;
        assert!(n.rig.radio.gate.is_open());
        let r = n.set(&UiSetting::Radio {
            freq_khz: 910_525,
            bw_hz: 62_500,
            sf: 7,
            cr: 5,
        });
        assert_eq!(r, UiSettingReply::RestartNeeded);
        let p = &n.role.handler().prefs;
        assert_eq!((p.freq, p.bw, p.sf, p.cr), (910.525, 62.5, 7, 5));
        assert_eq!(
            n.rig.radio.modem_cfg, running,
            "the radio keeps running as it was"
        );
        assert!(!n.rig.radio.gate.is_open(), "no transmit until the restart");
        assert!(n.step().save.contains(SaveMask::PREFS));
        // The CLI line gives the same prefs.
        let mut m = Node::new(62);
        assert!(
            m.console(b"set radio 910.525,62.5,7,5")
                .starts_with("OK - reboot to apply")
        );
        let q = &m.role.handler().prefs;
        assert_eq!((q.freq, q.bw, q.sf, q.cr), (910.525, 62.5, 7, 5));
        assert_eq!(q.cad_offset, n.role.handler().prefs.cad_offset);
        // Values the CLI refuses stay refused.
        for (freq_khz, bw_hz, sf, cr) in [
            (910_525, 62_500, 13, 5),
            (910_525, 62_500, 7, 9),
            (100_000, 62_500, 7, 5),
            (910_525, 600_000, 7, 5),
        ] {
            assert_eq!(
                n.set(&UiSetting::Radio {
                    freq_khz,
                    bw_hz,
                    sf,
                    cr
                }),
                UiSettingReply::Refused
            );
        }
        let p = &n.role.handler().prefs;
        assert_eq!((p.freq, p.bw, p.sf, p.cr), (910.525, 62.5, 7, 5));
    }

    #[test]
    fn the_tx_power_respects_the_board_cap_and_waits_for_the_restart() {
        let mut n = Node::new(63);
        let mut caps = *n.role.caps.get();
        caps.build.max_tx_power_dbm = Some(22);
        n.role.caps = crate::role::Slot::Full(caps);
        let f = n.facts();
        assert!(f.settings);
        assert_eq!((f.tx_min_dbm, f.tx_max_dbm), (-9, 22));
        assert_eq!(
            n.set(&UiSetting::TxPower(22)),
            UiSettingReply::RestartNeeded
        );
        assert_eq!(n.role.handler().prefs.tx_power_dbm, 22);
        assert!(
            n.rig.radio.gate.is_open(),
            "a power change leaves transmit on"
        );
        for bad in [23, -10, i8::MAX, i8::MIN] {
            assert_eq!(n.set(&UiSetting::TxPower(bad)), UiSettingReply::Refused);
        }
        assert_eq!(
            n.set(&UiSetting::TxPower(-9)),
            UiSettingReply::RestartNeeded
        );
        assert_eq!(n.role.handler().prefs.tx_power_dbm, -9);
        // Without a board cap the CLI's own top applies.
        let mut m = Node::new(64);
        assert_eq!(m.facts().tx_max_dbm, 30);
    }

    #[test]
    fn a_restart_from_the_screen_goes_through_the_next_step() {
        let mut n = Node::new(65);
        assert_eq!(n.set(&UiSetting::Restart), UiSettingReply::Restarting);
        assert_eq!(n.step().reboot, Some(crate::effects::RebootKind::Normal));
        assert_eq!(n.step().reboot, None, "once");
    }

    #[test]
    fn a_role_without_screen_settings_says_so() {
        struct Nothing;
        impl UiRole for Nothing {
            fn ui_drain(&mut self, _: &mut dyn TapSink) {}
            fn ui_command(&mut self, _: &UiCommand<'_>, _: &mut Sys<'_>) -> UiReply {
                UiReply::Refused(UiRefusal::NotFound)
            }
            fn ui_tables_gen(&self) -> u32 {
                0
            }
            fn ui_for_each_contact(&mut self, _: &mut dyn FnMut(&ContactInfo)) {}
            fn ui_for_each_channel(&mut self, _: &mut dyn FnMut(u8, &ChannelDetails)) {}
            fn ui_facts(&mut self, _: &mut NodeFacts, _: u32) {}
            fn sd_root_key(&self) -> Zeroizing<[u8; 32]> {
                Zeroizing::new([0; 32])
            }
        }
        let mut rig = Rig::new();
        let mut sys = rig.sys();
        assert_eq!(
            Nothing.ui_setting(&UiSetting::Restart, &mut sys),
            UiSettingReply::Unsupported
        );
        assert!(!NodeFacts::default().settings);
    }

    #[test]
    fn the_setting_is_saved_by_the_next_step_and_ignored_when_unchanged() {
        let mut n = Node::new(49);
        n.role.ui_set_overflow(false);
        assert!(!n.role.h().ov_save, "no change, nothing to save");
        n.role.ui_set_overflow(true);
        assert!(n.role.ui_overflow_enabled() && n.role.h().prefs.contact_overflow == 1);
        assert!(n.step().save.contains(crate::effects::SaveMask::PREFS));
        assert!(!n.step().save.contains(crate::effects::SaveMask::PREFS));
        n.role.ui_set_overflow(false);
        assert!(!n.role.ui_overflow_enabled());
        assert!(n.step().save.contains(crate::effects::SaveMask::PREFS));
    }

    // ---- generic settings (ui_pref_*) -------------------------------------------------------

    fn txt(s: &[u8]) -> UiPrefVal {
        UiPrefVal::Text(heapless::Vec::from_slice(s).expect("fits"))
    }

    impl Node {
        /// A node with a GPS receiver (found, off).
        fn with_gps(seed: u64) -> Self {
            let mut n = Self::new(seed);
            n.rig.board.gps = Some(crate::testkit::FakeGps::default());
            n.rig.board.gps.as_ref().expect("gps").available.set(true);
            n
        }

        fn pset(&mut self, p: UiPref, v: UiPrefVal) -> UiPrefReply {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            self.role.ui_pref_set(p, &v, &mut sys)
        }

        fn pget(&mut self, p: UiPref) -> UiPrefRead {
            let mut sys = self.rig.sys();
            self.role
                .ui_pref_get(p, &mut sys)
                .expect("the companion has it")
        }

        fn plist(&mut self, key: &[u8; 8], add: bool) -> UiPrefReply {
            let mut sys = self.rig.sys();
            self.role
                .ui_pref_list(UiPref::FindAllow, key, add, &mut sys)
        }

        fn prefs_now(&self) -> crate::prefs::NodePrefs {
            self.role.handler().prefs.clone()
        }
    }

    fn refused(r: &UiPrefReply) -> &str {
        match r {
            UiPrefReply::Refused(m) => m.as_str(),
            other => panic!("not refused: {other:?}"),
        }
    }

    /// Each CLI-backed setting set from the screen leaves the prefs exactly as its CLI line does
    /// on a twin node, reads back as set, and is saved at the next step.
    #[test]
    fn every_cli_backed_setting_matches_its_cli_line_and_reads_back() {
        use UiPref as P;
        use UiPrefReply::{RestartNeeded, Saved};
        let cases: Vec<(P, UiPrefVal, &[u8], UiPrefReply)> = vec![
            (P::Name, txt(b"Trail Deck"), b"set name Trail Deck", Saved),
            (
                P::BatteryAlert,
                UiPrefVal::Int(3300),
                b"set v.batteryalert 3300",
                Saved,
            ),
            (
                P::BatteryAlert,
                UiPrefVal::Int(0),
                b"set v.batteryalert 0",
                Saved,
            ),
            (
                P::BatteryAlert,
                UiPrefVal::Int(-1),
                b"set v.batteryalert default",
                Saved,
            ),
            (
                P::Radio,
                UiPrefVal::Radio {
                    freq_khz: 906_000,
                    bw_hz: 250_000,
                    sf: 11,
                    cr: 5,
                },
                b"set radio 906.000,250.000,11,5",
                RestartNeeded,
            ),
            (P::TxPower, UiPrefVal::Int(-9), b"set tx -9", RestartNeeded),
            (P::AirtimeFactor, UiPrefVal::Int(0), b"set af 0", Saved),
            (P::AirtimeFactor, UiPrefVal::Int(9), b"set af 9", Saved),
            (
                P::PathHashMode,
                UiPrefVal::Int(2),
                b"set path.hash.mode 2",
                Saved,
            ),
            (
                P::MultiAcks,
                UiPrefVal::Bool(true),
                b"set multi.acks 1",
                Saved,
            ),
            (
                P::RxDutyCycle,
                UiPrefVal::Bool(true),
                b"set rxduty on",
                RestartNeeded,
            ),
            (
                P::CadAuto,
                UiPrefVal::Bool(false),
                b"set cad.auto off",
                Saved,
            ),
            (
                P::CadOffset,
                UiPrefVal::Int(-8),
                b"set cad.offset -8",
                Saved,
            ),
            (
                P::CadOffset,
                UiPrefVal::Int(12),
                b"set cad.offset 12",
                Saved,
            ),
            (
                P::CadProbeInterval,
                UiPrefVal::Int(0),
                b"set probe.interval 0",
                Saved,
            ),
            (
                P::CadProbeInterval,
                UiPrefVal::Int(255),
                b"set probe.interval 255",
                Saved,
            ),
            (
                P::CadBusyCap,
                UiPrefVal::Int(90),
                b"set cad.busycap 90",
                Saved,
            ),
            (
                P::CadBusyCap,
                UiPrefVal::Int(0),
                b"set cad.busycap 0",
                Saved,
            ),
            (
                P::BleName,
                txt(b"Deck BLE"),
                b"set ble.name Deck BLE",
                RestartNeeded,
            ),
            (
                P::ContactNotices,
                UiPrefVal::Bool(true),
                b"set v.contact on",
                Saved,
            ),
            (
                P::FloodRetries,
                UiPrefVal::Int(3),
                b"set flood.retry 3",
                Saved,
            ),
            (
                P::FloodRetries,
                UiPrefVal::Int(0),
                b"set flood.retry off",
                Saved,
            ),
            (
                P::FloodRetryWait,
                UiPrefVal::Int(30_000),
                b"set flood.retry.wait 30000",
                Saved,
            ),
            (
                P::FloodRetryWait,
                UiPrefVal::Int(0),
                b"set flood.retry.wait auto",
                Saved,
            ),
            (
                P::MeshTimeSync,
                UiPrefVal::Bool(true),
                b"set meshtimesync on",
                Saved,
            ),
            (
                P::TimeZone,
                UiPrefVal::Int(330),
                b"set tz.offset 5.5",
                Saved,
            ),
            (
                P::TimeZone,
                UiPrefVal::Int(-570),
                b"set tz.offset -9.5",
                Saved,
            ),
            (
                P::TimeZone,
                UiPrefVal::Int(345),
                b"set tz.offset 5.75",
                Saved,
            ),
            (
                P::TimeZone,
                UiPrefVal::Int(-720),
                b"set tz.offset -12",
                Saved,
            ),
            (P::TimeZone, UiPrefVal::Int(840), b"set tz.offset 14", Saved),
            (
                P::AdvertLocation,
                UiPrefVal::Int(2),
                b"set advert.loc prefs",
                Saved,
            ),
            (
                P::AdvertLocation,
                UiPrefVal::Int(1),
                b"set advert.loc share",
                Saved,
            ),
            (P::FixedLat, txt(b"-33.854700"), b"set lat -33.8547", Saved),
            (P::FixedLon, txt(b"151.209300"), b"set lon 151.2093", Saved),
            (P::Gps, UiPrefVal::Bool(true), b"gps on", Saved),
            (
                P::GpsInterval,
                UiPrefVal::Int(300),
                b"set gps duty 300",
                Saved,
            ),
            (P::GpsInterval, UiPrefVal::Int(0), b"set gps duty 0", Saved),
            (
                P::GpsFirstFix,
                UiPrefVal::Int(86_400),
                b"gps firstfix 86400",
                Saved,
            ),
            (P::GpsFirstFix, UiPrefVal::Int(0), b"gps firstfix 0", Saved),
            (
                P::GpsStandby,
                UiPrefVal::Int(0),
                b"set gps standby 0",
                Saved,
            ),
            (
                P::GpsStandby,
                UiPrefVal::Int(604_800),
                b"set gps standby 604800",
                Saved,
            ),
            (P::DataMessages, UiPrefVal::Int(2), b"set dmg.all on", Saved),
            (P::DataMessages, UiPrefVal::Int(1), b"dmg on", Saved),
            (P::DataMessages, UiPrefVal::Int(0), b"dmg off", Saved),
            (
                P::ClientRepeat,
                UiPrefVal::Bool(true),
                b"set repeat on",
                Saved,
            ),
            (
                P::ContactOverflow,
                UiPrefVal::Bool(true),
                b"set contacts.overflow on",
                Saved,
            ),
        ];
        for (seed, (p, v, line, want)) in (100u64..).zip(cases) {
            let mut n = Node::with_gps(seed);
            let mut m = Node::with_gps(seed);
            assert_eq!(n.pset(p, v.clone()), want, "{p:?} {v:?}");
            let r = m.console(line);
            if p == P::DataMessages && v == UiPrefVal::Int(2) {
                // Two CLI lines for "on, all keys".
                assert!(m.console(b"dmg on").starts_with("OK"));
            }
            assert!(
                r.starts_with("OK") || r.starts_with("> BLE name is now"),
                "{line:?}: {r}"
            );
            assert_eq!(n.prefs_now(), m.prefs_now(), "{p:?}: as `{r}`");
            let back = n.pget(p);
            assert!(back.supported, "{p:?}");
            assert_eq!(back.value, v, "{p:?} reads back");
            // A change is saved at the next step (some CLI lines also save an unchanged value).
            let changed = n.prefs_now() != Node::with_gps(seed).prefs_now();
            let saved = n.step().save.contains(SaveMask::PREFS);
            assert!(saved || !changed, "{p:?} is saved at the next step");
        }
    }

    /// The named time zone is a prefs key with no CLI line: it reads back, is saved at the next
    /// step, and gives way to the manual offset when `set tz.offset` comes from the console or
    /// the screen's own offset row.
    #[test]
    fn the_time_zone_name_is_saved_and_gives_way_to_the_manual_offset() {
        use UiPref as P;
        let mut n = Node::new(77);
        assert_eq!(n.pget(P::TimeZoneName).value, UiPrefVal::Int(0));
        assert!(n.pget(P::TimeZoneName).supported);
        n.pset(P::TimeZone, UiPrefVal::Int(-420));
        let _ = n.step();
        assert_eq!(
            n.pset(P::TimeZoneName, UiPrefVal::Int(6)),
            UiPrefReply::Saved
        );
        assert_eq!(n.pget(P::TimeZoneName).value, UiPrefVal::Int(6));
        assert!(n.step().save.contains(SaveMask::PREFS));
        // The offset beside it is untouched, and reads as before.
        assert_eq!(n.pget(P::TimeZone).value, UiPrefVal::Int(-420));
        assert_eq!(n.prefs_now().tz_zone, 6);
        // The USB console's `set tz.offset` switches back to manual.
        assert!(n.console(b"set tz.offset 2").starts_with("OK"));
        assert_eq!(n.pget(P::TimeZoneName).value, UiPrefVal::Int(0));
        assert_eq!(n.pget(P::TimeZone).value, UiPrefVal::Int(120));
        // So does the screen's offset row, and a refused offset keeps the zone.
        n.pset(P::TimeZoneName, UiPrefVal::Int(35));
        assert!(matches!(
            n.pset(P::TimeZone, UiPrefVal::Int(841)),
            UiPrefReply::Refused(_)
        ));
        assert_eq!(n.pget(P::TimeZoneName).value, UiPrefVal::Int(35));
        assert_eq!(n.pset(P::TimeZone, UiPrefVal::Int(60)), UiPrefReply::Saved);
        assert_eq!(n.pget(P::TimeZoneName).value, UiPrefVal::Int(0));
        // A value that is no id is refused.
        assert!(matches!(
            n.pset(P::TimeZoneName, UiPrefVal::Int(-1)),
            UiPrefReply::Refused(_)
        ));
        assert!(matches!(
            n.pset(P::TimeZoneName, UiPrefVal::Int(256)),
            UiPrefReply::Refused(_)
        ));
        assert!(matches!(
            n.pset(P::TimeZoneName, UiPrefVal::Bool(true)),
            UiPrefReply::Refused(_)
        ));
    }

    /// Values the CLI refuses are refused with the CLI's own words, and change nothing.
    #[test]
    fn values_the_cli_refuses_are_refused_in_its_words() {
        use UiPref as P;
        let cases: Vec<(P, UiPrefVal, &str)> = vec![
            (P::Name, txt(b"a:b"), "[ ] \\ : , ? *"),
            (P::Name, txt(b""), "empty"),
            (P::Name, txt(b"a\nb"), "control"),
            (P::Name, txt(b"a\rb"), "control"),
            (P::Name, txt(&[b'x'; 32]), "31"),
            (P::Name, txt(&[0xC3, 0x28]), "text"),
            (P::BleName, txt(b"x*y"), "[ ] \\ : , ? *"),
            (
                P::BatteryAlert,
                UiPrefVal::Int(5001),
                "ERROR: use 0 (off), 1-5000 mV",
            ),
            (P::BatteryAlert, UiPrefVal::Int(-2), "valid value"),
            (
                P::Radio,
                UiPrefVal::Radio {
                    freq_khz: 906_000,
                    bw_hz: 300_000,
                    sf: 11,
                    cr: 5,
                },
                "Error: freq 150-2500",
            ),
            (
                P::Radio,
                UiPrefVal::Radio {
                    freq_khz: 149_000,
                    bw_hz: 250_000,
                    sf: 11,
                    cr: 5,
                },
                "Error: freq 150-2500",
            ),
            (P::TxPower, UiPrefVal::Int(31), "Error: range -9 to 30 dBm"),
            (P::TxPower, UiPrefVal::Int(-10), "Error: range -9"),
            (
                P::AirtimeFactor,
                UiPrefVal::Int(10),
                "Error: af must be 0-9",
            ),
            (
                P::AirtimeFactor,
                UiPrefVal::Int(-1),
                "Error: af must be 0-9",
            ),
            (P::PathHashMode, UiPrefVal::Int(3), "Error, must be 0, 1, 2"),
            (
                P::CadOffset,
                UiPrefVal::Int(13),
                "Error: offset range is -8..12",
            ),
            (
                P::CadOffset,
                UiPrefVal::Int(-9),
                "Error: offset range is -8..12",
            ),
            (
                P::CadProbeInterval,
                UiPrefVal::Int(9),
                "Error: interval is 0",
            ),
            (
                P::CadProbeInterval,
                UiPrefVal::Int(256),
                "Error: interval is 0",
            ),
            (P::CadBusyCap, UiPrefVal::Int(5), "Error: busycap is 0"),
            (P::CadBusyCap, UiPrefVal::Int(91), "Error: busycap is 0"),
            (P::FemRxGain, UiPrefVal::Bool(true), "Error: unsupported"),
            (P::FloodRetries, UiPrefVal::Int(4), "Error: range 0-3"),
            (
                P::FloodRetryWait,
                UiPrefVal::Int(499),
                "Error: range 500-30000",
            ),
            (
                P::FloodRetryWait,
                UiPrefVal::Int(30_001),
                "Error: range 500-30000",
            ),
            (P::DataMessages, UiPrefVal::Int(3), "off, on or all"),
            (
                P::TimeZone,
                UiPrefVal::Int(841),
                "Error, must be from -12 to +14",
            ),
            (
                P::TimeZone,
                UiPrefVal::Int(-721),
                "Error, must be from -12 to +14",
            ),
            (
                P::TimeZone,
                UiPrefVal::Int(20),
                "Time zone must be in 15-minute steps",
            ),
            (
                P::TimeZone,
                UiPrefVal::Int(-571),
                "Time zone must be in 15-minute steps",
            ),
            (
                P::AdvertLocation,
                UiPrefVal::Int(3),
                "Error, invalid policy",
            ),
            (P::FixedLat, txt(b"90.1"), "Latitude"),
            (P::FixedLat, txt(b"abc"), "Latitude"),
            (P::FixedLat, txt(b"1e2"), "Latitude"),
            (P::FixedLon, txt(b"-180.5"), "Longitude"),
            (P::FixedLon, txt(b"1 2"), "Longitude"),
            (P::GpsInterval, UiPrefVal::Int(-1), "valid value"),
            (
                P::GpsFirstFix,
                UiPrefVal::Int(86_401),
                "Error, invalid first fix timeout",
            ),
            (
                P::GpsStandby,
                UiPrefVal::Int(604_801),
                "usage: set gps standby",
            ),
            // A value of the wrong kind.
            (P::MultiAcks, UiPrefVal::Int(1), "valid value"),
            (P::Name, UiPrefVal::Int(1), "valid value"),
        ];
        for (p, v, want) in cases {
            let mut n = Node::with_gps(7);
            let before = n.prefs_now();
            let r = n.pset(p, v.clone());
            assert!(refused(&r).contains(want), "{p:?} {v:?}: {r:?}");
            assert_eq!(n.prefs_now(), before, "{p:?} {v:?} changed nothing");
            assert!(!n.step().save.contains(SaveMask::PREFS), "{p:?}: no save");
        }
        // Without a GPS the GPS rows are unsupported and the CLI refuses them.
        let mut n = Node::new(8);
        for p in [P::Gps, P::GpsInterval, P::GpsFirstFix, P::GpsStandby] {
            assert!(!n.pget(p).supported, "{p:?}");
        }
        assert!(refused(&n.pset(P::Gps, UiPrefVal::Bool(true))).contains("not found"));
        let before = n.prefs_now();
        assert!(refused(&n.pset(P::GpsInterval, UiPrefVal::Int(60))).contains("not found"));
        let r = n.pset(P::RxGainBoost, UiPrefVal::Bool(false));
        assert!(refused(&r).contains("unsupported"));
        assert_eq!(n.prefs_now(), before, "nothing stored for a missing part");
        assert!(refused(&n.pset(P::GpsFirstFix, UiPrefVal::Int(5))).contains("not found"));
        assert!(
            !n.pget(P::FemRxGain).supported,
            "no FEM switch on a companion"
        );
        assert!(
            n.pget(P::RxGainBoost).supported
                == crate::radio_ctl::RadioCtl::rx_boosted_gain_supported(&n.rig.radio)
        );
    }

    /// The settings with no CLI command: checked as the app command and the loader check them,
    /// written to the fields the app command writes, saved at the next step.
    #[test]
    fn app_only_settings_validate_and_match_the_app_commands() {
        use UiPref as P;
        let mut n = Node::new(70);
        let mut m = Node::new(70);
        // Manual add + telemetry: CMD_SET_OTHER_PARAMS.
        assert_eq!(
            n.pset(P::ManualAdd, UiPrefVal::Bool(true)),
            UiPrefReply::Saved
        );
        assert_eq!(
            n.pset(P::TelemetryBase, UiPrefVal::Int(2)),
            UiPrefReply::Saved
        );
        assert_eq!(
            n.pset(P::TelemetryLocation, UiPrefVal::Int(1)),
            UiPrefReply::Saved
        );
        assert_eq!(
            n.pset(P::TelemetryEnvironment, UiPrefVal::Int(0)),
            UiPrefReply::Saved
        );
        let p = m.prefs_now();
        m.cmd(&[
            CMD_SET_OTHER_PARAMS,
            1,
            2 | (1 << 2),
            p.advert_loc_policy,
            p.multi_acks,
        ]);
        // Auto-add: CMD_SET_AUTOADD_CONFIG.
        use meshcore::companion::{AUTO_ADD_CHAT, AUTO_ADD_OVERWRITE_OLDEST, AUTO_ADD_SENSOR};
        let bits = AUTO_ADD_CHAT | AUTO_ADD_SENSOR;
        assert_eq!(
            n.pset(P::AutoAddTypes, UiPrefVal::Bits(bits)),
            UiPrefReply::Saved
        );
        assert_eq!(
            n.pset(P::OverwriteOldest, UiPrefVal::Bool(true)),
            UiPrefReply::Saved
        );
        assert_eq!(
            n.pset(P::AutoAddMaxHops, UiPrefVal::Int(64)),
            UiPrefReply::Saved
        );
        m.cmd(&[CMD_SET_AUTOADD_CONFIG, bits | AUTO_ADD_OVERWRITE_OLDEST, 64]);
        // The BLE PIN: CMD_SET_DEVICE_PIN.
        assert_eq!(
            n.pset(P::BlePin, UiPrefVal::Pin(654_321)),
            UiPrefReply::RestartNeeded
        );
        let mut f = vec![CMD_SET_DEVICE_PIN];
        f.extend_from_slice(&654_321u32.to_le_bytes());
        m.cmd(&f);
        // The handheld refuses the app command: only its screen sets the PIN.
        #[cfg(feature = "handheld-pin")]
        m.pset(P::BlePin, UiPrefVal::Pin(654_321));
        assert!(
            n.step().save.contains(SaveMask::PREFS),
            "saved at the next step"
        );
        assert_eq!(n.prefs_now(), m.prefs_now());
        // What the phone app reads back is what the screen set.
        assert!(n.rig.link.push_rx(&[CMD_GET_AUTOADD_CONFIG]));
        n.rig.clock.set(n.t);
        let mut sys = n.rig.sys();
        n.role.on_event(MeshEvent::LINK_RX, &mut sys);
        let mut got = None;
        while let Some(fr) = n.rig.link.pop_tx() {
            if fr.first() == Some(&RESP_CODE_AUTOADD_CONFIG) {
                got = Some(fr.to_vec());
            }
        }
        assert_eq!(
            got.as_deref(),
            Some(
                &[
                    RESP_CODE_AUTOADD_CONFIG,
                    bits | AUTO_ADD_OVERWRITE_OLDEST,
                    64
                ][..]
            )
        );
        // Each reads back.
        assert_eq!(n.pget(P::ManualAdd).value, UiPrefVal::Bool(true));
        assert_eq!(n.pget(P::AutoAddTypes).value, UiPrefVal::Bits(bits));
        assert_eq!(n.pget(P::OverwriteOldest).value, UiPrefVal::Bool(true));
        assert_eq!(n.pget(P::AutoAddMaxHops).value, UiPrefVal::Int(64));
        assert_eq!(n.pget(P::TelemetryBase).value, UiPrefVal::Int(2));
        assert_eq!(n.pget(P::TelemetryLocation).value, UiPrefVal::Int(1));
        assert_eq!(n.pget(P::BlePin).value, UiPrefVal::Pin(654_321));
        // The types never touch the overwrite bit, nor it the types.
        n.pset(P::OverwriteOldest, UiPrefVal::Bool(false));
        assert_eq!(n.pget(P::AutoAddTypes).value, UiPrefVal::Bits(bits));
        n.pset(P::AutoAddTypes, UiPrefVal::Bits(0));
        n.pset(P::OverwriteOldest, UiPrefVal::Bool(true));
        assert_eq!(n.pget(P::AutoAddTypes).value, UiPrefVal::Bits(0));
        // Bluetooth off and back: the `ble_off` pref, in effect at once.
        assert_eq!(
            n.pset(P::Bluetooth, UiPrefVal::Bool(false)),
            UiPrefReply::Saved
        );
        assert_eq!(n.prefs_now().ble_disabled, 1);
        assert_eq!(n.pget(P::Bluetooth).value, UiPrefVal::Bool(false));
        assert_eq!(
            n.pset(P::Bluetooth, UiPrefVal::Bool(true)),
            UiPrefReply::Saved
        );
        assert_eq!(n.prefs_now().ble_disabled, 0);
        // A PIN of 0 restores the default; the others are refused.
        assert_eq!(
            n.pset(P::BlePin, UiPrefVal::Pin(0)),
            UiPrefReply::RestartNeeded
        );
        assert_eq!(n.prefs_now().ble_pin, 0);
        n.step();
        // Refusals: the loader's and the app command's ranges; nothing changes or is saved.
        let before = n.prefs_now();
        for (p, v) in [
            (P::BlePin, UiPrefVal::Pin(99_999)),
            (P::BlePin, UiPrefVal::Pin(1_000_000)),
            (P::BlePin, UiPrefVal::Pin(1)),
            (P::AutoAddMaxHops, UiPrefVal::Int(65)),
            (P::AutoAddMaxHops, UiPrefVal::Int(-1)),
            (P::AutoAddTypes, UiPrefVal::Bits(AUTO_ADD_OVERWRITE_OLDEST)),
            (P::AutoAddTypes, UiPrefVal::Bits(0x20)),
            (P::TelemetryBase, UiPrefVal::Int(3)),
            (P::TelemetryLocation, UiPrefVal::Int(-1)),
            (P::TelemetryEnvironment, UiPrefVal::Int(256)),
            (P::ScreenTimeout, UiPrefVal::Int(4)),
            (P::ScreenTimeout, UiPrefVal::Int(301)),
            (P::ScreenTimeout, UiPrefVal::Int(0)),
            (P::Brightness, UiPrefVal::Int(9)),
            (P::Brightness, UiPrefVal::Int(101)),
            (P::Bluetooth, UiPrefVal::Int(1)),
            (P::DefaultFloodScope, txt(b"x")),
        ] {
            let r = n.pset(p, v.clone());
            assert!(matches!(r, UiPrefReply::Refused(_)), "{p:?} {v:?}: {r:?}");
        }
        assert_eq!(n.prefs_now(), before);
        assert!(!n.step().save.contains(SaveMask::PREFS));
        // The refusal of a PIN never carries the PIN.
        let r = n.pset(P::BlePin, UiPrefVal::Pin(12_345));
        assert!(!std::format!("{r:?}").contains("12345"));
    }

    #[test]
    fn display_prefs_validate_persist_and_default() {
        use UiPref as P;
        let mut n = Node::new(71);
        // Unset (0) prefs read as the defaults.
        assert_eq!(n.pget(P::ScreenTimeout).value, UiPrefVal::Int(60));
        assert_eq!(n.pget(P::Brightness).value, UiPrefVal::Int(100));
        assert_eq!(n.pget(P::WakeOnMessage).value, UiPrefVal::Bool(true));
        for (p, v) in [
            (P::ScreenTimeout, 5),
            (P::ScreenTimeout, 300),
            (P::Brightness, 10),
            (P::Brightness, 100),
        ] {
            assert_eq!(n.pset(p, UiPrefVal::Int(v)), UiPrefReply::Saved);
            assert_eq!(n.pget(p).value, UiPrefVal::Int(v));
            assert!(n.step().save.contains(SaveMask::PREFS));
        }
        assert_eq!(
            n.pset(P::WakeOnMessage, UiPrefVal::Bool(false)),
            UiPrefReply::Saved
        );
        let p = n.prefs_now();
        assert_eq!(
            (p.screen_off_secs, p.display_brightness, p.wake_on_msg),
            (300, 100, 0)
        );
        // They survive the prefs file (the keys `scr_off`, `bright`, `wake`).
        let b = BuildDefaults::default();
        let mut q = NodePrefs::companion(&b);
        let text = crate::prefs::golden::companion_text(&p);
        crate::prefs::json::companion_from_json(&mut q, text.as_bytes(), &b).expect("load");
        assert_eq!(
            (q.screen_off_secs, q.display_brightness, q.wake_on_msg),
            (300, 100, 0)
        );
    }

    #[test]
    fn actions_go_through_the_cli_and_happen_at_the_next_step() {
        use UiPref as P;
        let mut n = Node::new(72);
        assert_eq!(
            n.pset(P::Restart, UiPrefVal::Action),
            UiPrefReply::Restarting
        );
        assert_eq!(n.step().reboot, Some(crate::effects::RebootKind::Normal));
        assert_eq!(n.step().reboot, None, "once");
        assert_eq!(
            n.pset(P::PowerOff, UiPrefVal::Action),
            UiPrefReply::PoweringOff
        );
        let fx = n.step();
        assert!(fx.power_off && fx.reboot.is_none());
        assert!(!n.step().power_off, "once");
        // A wrong value for an action does nothing.
        assert!(matches!(
            n.pset(P::Restart, UiPrefVal::Bool(true)),
            UiPrefReply::Refused(_)
        ));
        assert_eq!(n.step().reboot, None);
    }

    /// The factory reset is the CLI's `erase`: the same effects (erase and restart), at the next
    /// step, and nothing before it.
    #[test]
    fn factory_reset_takes_the_erase_path() {
        let mut n = Node::new(73);
        let mut m = Node::new(73);
        assert_eq!(
            n.pset(UiPref::FactoryReset, UiPrefVal::Action),
            UiPrefReply::Restarting
        );
        // The CLI line, as typed on the console.
        let mut sys = m.rig.sys();
        let mut fx = Effects::NONE;
        let r = m
            .role
            .run_cli(b"erase", 0, super::CliSource::Console, &mut sys, &mut fx);
        assert_eq!(r.as_bytes(), b"File system erase: OK - rebooting");
        let got = n.step();
        assert!(got.factory_reset, "erase at the next step");
        assert_eq!(got.reboot, fx.reboot);
        assert_eq!(got.factory_reset, fx.factory_reset);
        let again = n.step();
        assert!(!again.factory_reset && again.reboot.is_none(), "once");
        // A screen that never asked erases nothing.
        let mut q = Node::new(74);
        assert!(!q.step().factory_reset);
    }

    #[test]
    fn set_location_from_gps_needs_a_fix_and_matches_gps_setloc() {
        use UiPref as P;
        let mut n = Node::with_gps(75);
        let r = n.pset(P::SetLocationFromGps, UiPrefVal::Action);
        assert_eq!(refused(&r), "No GPS fix yet. Try outdoors.");
        assert_eq!(n.prefs_now().node_lat, 0.0);
        let info = crate::cli::GpsInfo {
            state: crate::cli::GpsState::Standby,
            satellites: 7,
            last_fix_age_s: 1,
            next_search_s: 0,
            acquiring_s: 0,
            fix_live: true,
            position_ndeg: Some((-33_854_700_000, 151_209_300_000)),
        };
        let mut m = Node::with_gps(75);
        for x in [&mut n, &mut m] {
            x.rig.board.gps.as_ref().expect("gps").info.set(Some(info));
        }
        assert_eq!(
            n.pset(P::SetLocationFromGps, UiPrefVal::Action),
            UiPrefReply::Saved
        );
        assert!(m.console(b"gps setloc").starts_with("OK"));
        assert_eq!(n.prefs_now(), m.prefs_now());
        assert_eq!(n.pget(P::FixedLat).value, txt(b"-33.854700"));
        assert_eq!(n.pget(P::FixedLon).value, txt(b"151.209300"));
        // No GPS at all: unsupported.
        let mut q = Node::new(76);
        assert!(!q.pget(P::SetLocationFromGps).supported);
        assert!(refused(&q.pset(P::SetLocationFromGps, UiPrefVal::Action)).contains("not found"));
    }

    #[test]
    fn the_find_allow_list_adds_and_removes_by_key_prefix() {
        let mut n = Node::new(77);
        for i in 1..=9u16 {
            n.hear(&peer(i), T0_RTC, T0_RTC + u32::from(i));
        }
        let key = |i: u16| -> [u8; 8] {
            let k = peer(i).identity().pub_key;
            k[..8].try_into().expect("8 bytes")
        };
        assert_eq!(
            n.pget(UiPref::FindAllow).value,
            UiPrefVal::Keys(heapless::Vec::new())
        );
        for i in 1..=8u16 {
            assert_eq!(n.plist(&key(i), true), UiPrefReply::Saved, "peer {i}");
        }
        assert_eq!(refused(&n.plist(&key(9), true)), "Error: list full");
        let UiPrefVal::Keys(k) = n.pget(UiPref::FindAllow).value else {
            panic!("keys");
        };
        assert_eq!(k.len(), 8);
        assert!(
            n.step().save.contains(SaveMask::FIND),
            "the find file is saved"
        );
        // Remove one; removing it again says so.
        assert_eq!(n.plist(&key(3), false), UiPrefReply::Saved);
        assert_eq!(refused(&n.plist(&key(3), false)), "Error: not in list");
        let UiPrefVal::Keys(k) = n.pget(UiPref::FindAllow).value else {
            panic!("keys");
        };
        assert_eq!(k.len(), 7);
        assert!(!k.contains(&key(3)));
        // An unknown contact cannot be allowed.
        assert!(matches!(n.plist(&[0xEE; 8], true), UiPrefReply::Refused(_)));
        // The CLI sees the same list.
        assert!(n.console(b"get find.allow").starts_with("> "));
        assert!(
            n.step().save.contains(SaveMask::FIND),
            "a removal is saved too"
        );
        // Other settings are no lists.
        let mut sys = n.rig.sys();
        assert_eq!(
            n.role.ui_pref_list(UiPref::Name, &key(1), true, &mut sys),
            UiPrefReply::Unsupported
        );
    }

    #[test]
    fn restart_settings_report_what_runs_until_the_restart() {
        let mut n = Node::new(78);
        n.rig.radio.modem_cfg = Some(crate::effects::ModemConfig {
            freq_mhz: n.prefs_now().freq,
            bw_khz: n.prefs_now().bw,
            sf: n.prefs_now().sf,
            cr: n.prefs_now().cr,
        });
        let before = n.pget(UiPref::Radio);
        assert_eq!(before.applied, None, "runs what is saved");
        let new = UiPrefVal::Radio {
            freq_khz: 906_000,
            bw_hz: 250_000,
            sf: 11,
            cr: 5,
        };
        assert_eq!(
            n.pset(UiPref::Radio, new.clone()),
            UiPrefReply::RestartNeeded
        );
        let after = n.pget(UiPref::Radio);
        assert_eq!(after.value, new);
        assert_eq!(
            after.applied,
            Some(before.value),
            "the old preset still runs"
        );
    }

    #[test]
    fn pref_values_never_print_a_pin() {
        let v = UiPrefVal::Pin(246_810);
        let s = std::format!(
            "{v:?} {:?}",
            UiPrefRead {
                value: v.clone(),
                applied: Some(UiPrefVal::Pin(135_791)),
                supported: true,
            }
        );
        assert!(!s.contains("246810") && !s.contains("135791"), "{s}");
        assert!(s.contains("redacted"));
        let long = "é".repeat(50);
        let UiPrefReply::Refused(m) = UiPrefReply::refused(&long) else {
            panic!("refused");
        };
        assert_eq!(m.len(), crate::ui_tap::UI_PREF_MSG_MAX);
        assert_eq!(
            UiPrefReply::refused("Error:\r\nbad\tvalue\u{7f}"),
            UiPrefReply::refused("Error:  bad value ")
        );
        let UiPrefReply::Refused(m) = UiPrefReply::refused("a\nb") else {
            panic!("refused");
        };
        assert_eq!(m.as_str(), "a b");
    }

    #[test]
    fn a_role_without_prefs_offers_none() {
        struct Nothing;
        impl UiRole for Nothing {
            fn ui_drain(&mut self, _: &mut dyn TapSink) {}
            fn ui_command(&mut self, _: &UiCommand<'_>, _: &mut Sys<'_>) -> UiReply {
                UiReply::Refused(UiRefusal::NotFound)
            }
            fn ui_tables_gen(&self) -> u32 {
                0
            }
            fn ui_for_each_contact(&mut self, _: &mut dyn FnMut(&ContactInfo)) {}
            fn ui_for_each_channel(&mut self, _: &mut dyn FnMut(u8, &ChannelDetails)) {}
            fn ui_facts(&mut self, _: &mut NodeFacts, _: u32) {}
            fn sd_root_key(&self) -> Zeroizing<[u8; 32]> {
                Zeroizing::new([0; 32])
            }
        }
        let mut rig = Rig::new();
        let mut sys = rig.sys();
        assert_eq!(Nothing.ui_pref_get(UiPref::Name, &mut sys), None);
        assert_eq!(
            Nothing.ui_pref_set(UiPref::Restart, &UiPrefVal::Action, &mut sys),
            UiPrefReply::Unsupported
        );
        assert_eq!(
            Nothing.ui_pref_list(UiPref::FindAllow, &[0; 8], true, &mut sys),
            UiPrefReply::Unsupported
        );
    }

    /// A contact named like another contact's key prefix must not be picked in its place: the
    /// screen adds and removes by key, never by name (the CLI's `set find.allow <x>` tries names
    /// first).
    #[test]
    fn the_find_list_goes_by_key_not_by_a_name_that_looks_like_one() {
        let target = peer(21);
        let attacker = peer(22);
        let tkey: [u8; 8] = target.identity().pub_key[..8].try_into().expect("8 bytes");
        let akey: [u8; 8] = attacker.identity().pub_key[..8]
            .try_into()
            .expect("8 bytes");
        let hex: std::string::String = tkey.iter().map(|b| std::format!("{b:02x}")).collect();
        let listed = |n: &mut Node| match n.pget(UiPref::FindAllow).value {
            UiPrefVal::Keys(k) => k.to_vec(),
            other => panic!("keys: {other:?}"),
        };
        let mut n = Node::new(79);
        n.hear(&target, T0_RTC, T0_RTC + 1);
        n.hear_named(&attacker, T0_RTC, T0_RTC + 2, hex.as_bytes());
        // The CLI line would pick the attacker by its name (shown here, not changed).
        let mut m = Node::new(79);
        m.hear(&target, T0_RTC, T0_RTC + 1);
        m.hear_named(&attacker, T0_RTC, T0_RTC + 2, hex.as_bytes());
        assert_eq!(
            m.console(std::format!("set find.allow {hex}").as_bytes()),
            "OK"
        );
        assert_eq!(listed(&mut m), [akey], "the CLI's name-first pick");
        // Add: the target, by key.
        assert_eq!(n.plist(&tkey, true), UiPrefReply::Saved);
        assert_eq!(listed(&mut n), [tkey]);
        assert!(n.step().save.contains(SaveMask::FIND));
        // Remove: the target's entry goes although a contact is named like its prefix.
        assert_eq!(n.plist(&akey, true), UiPrefReply::Saved);
        assert_eq!(n.plist(&tkey, false), UiPrefReply::Saved);
        assert_eq!(listed(&mut n), [akey], "only the target's entry went");
        assert_eq!(n.plist(&akey, false), UiPrefReply::Saved);
        assert!(listed(&mut n).is_empty());
        // A prefix that names no contact is refused.
        let mut q = Node::new(80);
        q.hear(&target, T0_RTC, T0_RTC + 1);
        let short = [tkey[0], tkey[1], tkey[2], tkey[3], 0, 0, 0, 0];
        assert!(matches!(q.plist(&short, true), UiPrefReply::Refused(_)));
    }

    // ---- message detail: repeats heard, resend, trace ---------------------------------------

    use crate::ui_tap::TapTrace;
    use meshcore::consts::{MAX_TRANS_UNIT, PAYLOAD_TYPE_TRACE};
    use meshcore::packet::Packet;

    /// Runs `n` alone for `ms` and returns the frames its radio sent.
    fn sent_frames(n: &mut Node, ms: u32) -> Vec<Vec<u8>> {
        for _ in 0..ms / 10 {
            n.t += 10;
            n.step();
        }
        let mut v = Vec::new();
        while let Some(f) = n.role.mesh.radio().tx_log.pop_front() {
            v.push(f.to_vec());
        }
        v
    }

    /// The one packet `frames` are copies of: the role sends a flood again while it has not
    /// heard it repeated (flood retry), so the same bytes may go out more than once.
    fn one_packet(frames: Vec<Vec<u8>>) -> Vec<u8> {
        assert!(!frames.is_empty(), "nothing went out");
        assert!(
            frames.iter().all(|f| *f == frames[0]),
            "different packets went out"
        );
        frames[0].clone()
    }

    fn parse(raw: &[u8]) -> Packet {
        let mut p = Packet::new();
        p.read_from(raw).expect("a frame this node sent parses");
        p
    }

    fn encode(p: &Packet) -> Vec<u8> {
        let mut raw = [0u8; MAX_TRANS_UNIT];
        let n = p.write_to(&mut raw);
        raw[..n].to_vec()
    }

    /// `frame` as a repeater with hop hashes `hops` (each `size` bytes) passed it on.
    fn echoed(frame: &[u8], hops: &[u8], size: u8) -> Vec<u8> {
        let mut p = parse(frame);
        p.path[..hops.len()].copy_from_slice(hops);
        p.path_len = ((size - 1) << 6) | (hops.len() / usize::from(size)) as u8;
        encode(&p)
    }

    fn hear(n: &mut Node, frame: &[u8]) {
        assert!(n.role.mesh.radio().push_rx(frame, 28, -80));
        n.t += 10;
        n.step();
    }

    /// A node that sent one channel message from the screen: its hash and the frame it sent.
    fn channel_sent() -> (Node, [u8; 8], Vec<u8>) {
        let (mut a, _b) = pair();
        a.drain();
        sent_frames(&mut a, 3000);
        let r = a.ui(&UiCommand::SendChannel {
            idx: 0,
            text: b"hello mesh",
        });
        let UiReply::ChannelSent { hash, .. } = r else {
            panic!("not sent: {r:?}");
        };
        assert_ne!(hash, [0; 8], "a flooded chat packet has a hash");
        let f = one_packet(sent_frames(&mut a, 3000));
        (a, hash, f)
    }

    #[test]
    fn a_repeater_passing_our_packet_on_is_tapped_as_heard() {
        let (mut a, hash, f) = channel_sent();
        a.drain();
        hear(&mut a, &echoed(&f, &[0xAB], 1));
        // Two repeaters in a row: the last hop is the one we heard it from.
        hear(&mut a, &echoed(&f, &[0x01, 0xCD], 1));
        // Two-byte hashes.
        hear(&mut a, &echoed(&f, &[0x01, 0x02, 0x03, 0x04], 2));
        let r = a.drain();
        let got: Vec<_> = r.heard.iter().map(|h| (h.hash, h.hop, h.size)).collect();
        assert_eq!(
            got,
            [
                (hash, [0xAB, 0, 0], 1),
                (hash, [0xCD, 0, 0], 1),
                (hash, [0x03, 0x04, 0], 2)
            ]
        );
        assert_eq!(r.heard[0].snr_x4, 28);
        assert!(a.drain().heard.is_empty(), "drained once");
    }

    #[test]
    fn a_copy_with_no_hop_or_another_payload_is_not_a_repeat() {
        let (mut a, _hash, f) = channel_sent();
        a.drain();
        // Our own packet fed back with an empty path: nobody repeated it.
        hear(&mut a, &f);
        // Another packet through a repeater.
        let mut other = parse(&f);
        other.payload[3] ^= 0xFF;
        other.path[0] = 0xAB;
        other.path_len = 1;
        hear(&mut a, &encode(&other));
        assert!(a.drain().heard.is_empty());
    }

    #[test]
    fn a_resend_floods_the_identical_bytes() {
        let (mut a, hash, f) = channel_sent();
        a.drain();
        assert_eq!(a.ui(&UiCommand::Resend { hash }), UiReply::Resent);
        let again = one_packet(sent_frames(&mut a, 3000));
        assert_eq!(again, f, "same bytes, so repeaters drop it as a duplicate");
        // And again: the packet is kept, not used up.
        assert_eq!(a.ui(&UiCommand::Resend { hash }), UiReply::Resent);
        assert_eq!(one_packet(sent_frames(&mut a, 3000)), f);
        // A copy that comes back through a repeater after the resend still counts.
        a.drain();
        let echo = echoed(&again, &[0x77], 1);
        hear(&mut a, &echo);
        assert_eq!(a.drain().heard.len(), 1);
    }

    #[test]
    fn a_received_message_carries_its_path_and_rssi() {
        let (mut a, mut b) = pair();
        sent_frames(&mut b, 3000);
        a.drain();
        b.cmd(&chan_frame(TXT_TYPE_PLAIN, 0, T0_RTC + 9, b"over two hops"));
        let f = one_packet(sent_frames(&mut b, 3000));
        // Heard directly: no hop (the encoded length still says how wide a hash is).
        hear(&mut a, &f);
        let r = a.drain();
        assert_eq!(r.msgs.len(), 1);
        assert_eq!(r.rx[0], (Vec::new(), parse(&f).path_len, -80));

        // A real message that came through repeaters: b's packet with hops added by a relay.
        b.cmd(&chan_frame(TXT_TYPE_PLAIN, 0, T0_RTC + 10, b"relayed"));
        let f = one_packet(sent_frames(&mut b, 3000));
        hear(&mut a, &echoed(&f, &[0xA1, 0xB2, 0xC3], 1));
        let r = a.drain();
        assert_eq!(r.rx.len(), 1);
        assert_eq!(r.rx[0], (vec![0xA1, 0xB2, 0xC3], 3, -80));

        // Two-byte hashes: the encoded length says so.
        b.cmd(&chan_frame(TXT_TYPE_PLAIN, 0, T0_RTC + 11, b"two byte"));
        let f = one_packet(sent_frames(&mut b, 3000));
        hear(&mut a, &echoed(&f, &[1, 2, 3, 4], 2));
        let r = a.drain();
        assert_eq!(r.rx[0], (vec![1, 2, 3, 4], 0x42, -80));
    }

    #[test]
    fn the_key_sort_orders_any_length() {
        for n in [0usize, 1, 2, 9, 10, 11, 58, 300, 800] {
            let mut v: Vec<[u8; 32]> = (0..n as u32)
                .map(|i| {
                    let mut k = [0u8; 32];
                    k[..4].copy_from_slice(&i.wrapping_mul(2_654_435_761).to_be_bytes());
                    k[31] = i as u8;
                    k
                })
                .collect();
            let mut want = v.clone();
            want.sort_unstable();
            sort_keys(&mut v);
            assert_eq!(v, want, "{n}");
        }
    }

    #[test]
    fn a_resend_of_an_unknown_hash_is_refused() {
        let (mut a, hash, _f) = channel_sent();
        let mut bad = hash;
        bad[0] ^= 1;
        assert_eq!(
            a.ui(&UiCommand::Resend { hash: bad }),
            UiReply::Refused(UiRefusal::NotFound)
        );
        assert!(sent_frames(&mut a, 2000).is_empty(), "nothing was sent");
    }

    #[test]
    fn only_the_last_eight_sends_can_be_resent() {
        let (mut a, hash, _f) = channel_sent();
        for i in 0..8u8 {
            a.rig.rtc = ManualRtc(T0_RTC + 100 + u32::from(i));
            let r = a.ui(&UiCommand::SendChannel {
                idx: 0,
                text: &[b'a' + i],
            });
            assert!(matches!(r, UiReply::ChannelSent { .. }), "{r:?}");
            sent_frames(&mut a, 2000);
        }
        assert_eq!(
            a.ui(&UiCommand::Resend { hash }),
            UiReply::Refused(UiRefusal::NotFound),
            "the first is the ninth oldest"
        );
    }

    #[test]
    fn a_resend_is_refused_while_transmit_is_off() {
        let (mut a, hash, _f) = channel_sent();
        a.rig.radio.gate = TxGate::Unconfigured;
        assert_eq!(
            a.ui(&UiCommand::Resend { hash }),
            UiReply::Refused(UiRefusal::TxOff)
        );
    }

    #[test]
    fn app_sends_carry_the_hash_of_the_flooded_packet() {
        let (mut a, _b) = pair();
        a.drain();
        a.cmd(&chan_frame(TXT_TYPE_PLAIN, 0, T0_RTC + 5, b"from the app"));
        let r = a.drain();
        assert_eq!(r.sent.len(), 1);
        let hash = r.sent_hashes[0];
        assert_ne!(hash, [0; 8]);
        // The same hash can be resent from the screen.
        assert_eq!(a.ui(&UiCommand::Resend { hash }), UiReply::Resent);
    }

    #[test]
    fn a_direct_message_sent_along_a_path_has_no_hash() {
        let (mut a, b) = pair();
        a.drain();
        // The pair hear each other directly: a path of 0 hops, so the DM is not flooded.
        let r = a.ui(&UiCommand::SendDm {
            to: b.prefix(),
            attempt: 0,
            ts: None,
            text: b"direct",
        });
        let UiReply::DmSent { flood, hash, .. } = r else {
            panic!("{r:?}");
        };
        assert_eq!(flood, hash != [0; 8], "a hash exactly when it was flooded");
    }

    #[test]
    fn a_flooded_direct_message_can_be_counted_and_resent() {
        let (mut a, b) = pair();
        a.drain();
        {
            let key = b.key();
            let mut t = a.role.zc.inner_mut().tables();
            let c = t.lookup_contact_by_pub_key(&key, 32).expect("b");
            c.out_path_len = meshcore::chat::OUT_PATH_UNKNOWN;
        }
        sent_frames(&mut a, 1000);
        let r = a.ui(&UiCommand::SendDm {
            to: b.prefix(),
            attempt: 0,
            ts: None,
            text: b"flooded",
        });
        let UiReply::DmSent { flood, hash, .. } = r else {
            panic!("{r:?}");
        };
        assert!(flood && hash != [0; 8]);
        let f = one_packet(sent_frames(&mut a, 3000));
        hear(&mut a, &echoed(&f, &[0x42], 1));
        assert_eq!(a.drain().heard.len(), 1);
        assert_eq!(a.ui(&UiCommand::Resend { hash }), UiReply::Resent);
        assert_eq!(one_packet(sent_frames(&mut a, 3000)), f);
    }

    /// Gives `b` (as known to `a`) the out path `path` (`size`-byte hashes).
    fn set_path(a: &mut Node, b: &Node, path: &[u8], size: usize) {
        let key = b.key();
        let mut t = a.role.zc.inner_mut().tables();
        let c = t.lookup_contact_by_pub_key(&key, 32).expect("b");
        c.out_path_len = (((size - 1) << 6) | (path.len() / size)) as u8;
        c.out_path[..path.len()].copy_from_slice(path);
    }

    #[test]
    fn a_trace_goes_out_and_back_along_the_contacts_path() {
        let (mut a, b) = pair();
        a.drain();
        set_path(&mut a, &b, &[0x11, 0x22], 1);
        sent_frames(&mut a, 1000);
        let r = a.ui(&UiCommand::Trace { to: b.prefix() });
        let UiReply::TraceSent { tag, timeout_ms } = r else {
            panic!("{r:?}");
        };
        assert!(tag != 0 && timeout_ms > 0);
        let p = parse(&one_packet(sent_frames(&mut a, 2000)));
        assert_eq!(p.payload_type(), PAYLOAD_TYPE_TRACE);
        let n = usize::from(p.payload_len);
        assert_eq!(&p.payload[..4], &tag.to_le_bytes());
        assert_eq!(p.payload[8], 0, "one-byte hashes");
        // Out through both repeaters and back through the first; this node is not on it.
        assert_eq!(&p.payload[9..n], &[0x11, 0x22, 0x11]);
    }

    #[test]
    fn the_answer_to_our_trace_is_tapped_and_only_ours() {
        let (mut a, b) = pair();
        a.drain();
        set_path(&mut a, &b, &[0x11, 0x22], 1);
        sent_frames(&mut a, 1000);
        let UiReply::TraceSent { tag, .. } = a.ui(&UiCommand::Trace { to: b.prefix() }) else {
            panic!("not sent");
        };
        let sent = parse(&one_packet(sent_frames(&mut a, 2000)));
        // The last repeater's transmission, with the SNR each hop heard it at.
        let answer = |tag: u32| {
            let mut p = sent.clone();
            p.payload[..4].copy_from_slice(&tag.to_le_bytes());
            p.path[..3].copy_from_slice(&[0x08, 0xF0, 0x14]); // 2.0, -4.0, 5.0 dB
            p.path_len = 3;
            encode(&p)
        };
        // Someone else's trace with another tag is not ours.
        hear(&mut a, &answer(tag ^ 1));
        assert!(a.drain().traces.is_empty());
        hear(&mut a, &answer(tag));
        let r = a.drain();
        assert_eq!(r.traces.len(), 1);
        let t: TapTrace = r.traces[0];
        assert_eq!((t.tag, t.size, t.hops), (tag, 1, 3));
        assert_eq!(&t.hashes[..3], &[0x11, 0x22, 0x11]);
        assert_eq!(&t.snrs[..3], &[8, -16, 20]);
        assert_eq!(t.end_snr_x4, 28);
        // Answered once: the same packet again is not tapped.
        hear(&mut a, &answer(tag));
        assert!(a.drain().traces.is_empty());
    }

    #[test]
    fn a_trace_needs_a_known_path_with_a_repeater() {
        let (mut a, b) = pair();
        a.drain();
        // No path known.
        set_path(&mut a, &b, &[], 1);
        {
            let key = b.key();
            let mut t = a.role.zc.inner_mut().tables();
            t.lookup_contact_by_pub_key(&key, 32)
                .expect("b")
                .out_path_len = meshcore::chat::OUT_PATH_UNKNOWN;
        }
        assert_eq!(
            a.ui(&UiCommand::Trace { to: b.prefix() }),
            UiReply::Refused(UiRefusal::NoPath)
        );
        // Direct: nothing between us to trace.
        set_path(&mut a, &b, &[], 1);
        assert_eq!(
            a.ui(&UiCommand::Trace { to: b.prefix() }),
            UiReply::Refused(UiRefusal::NoPath)
        );
        // Unknown contact.
        assert_eq!(
            a.ui(&UiCommand::Trace { to: [9; 6] }),
            UiReply::Refused(UiRefusal::NotFound)
        );
        // Three-byte hashes cannot be named in a trace's flags.
        set_path(&mut a, &b, &[1, 2, 3], 3);
        assert_eq!(
            a.ui(&UiCommand::Trace { to: b.prefix() }),
            UiReply::Refused(UiRefusal::NoPath)
        );
        sent_frames(&mut a, 2000);
        assert!(sent_frames(&mut a, 1000).is_empty(), "nothing went out");
    }

    /// Every path length byte an app can store in a contact gets an answer.
    #[test]
    fn a_trace_survives_any_stored_path_length() {
        for len in 0..=255u8 {
            let (mut a, b) = pair();
            let key = b.key();
            {
                let mut t = a.role.zc.inner_mut().tables();
                t.lookup_contact_by_pub_key(&key, 32)
                    .expect("b")
                    .out_path_len = len;
            }
            let r = a.ui(&UiCommand::Trace { to: b.prefix() });
            if !Packet::is_valid_path_len(len) {
                assert_eq!(r, UiReply::Refused(UiRefusal::NoPath), "{len:#04x}");
            }
        }
    }

    #[test]
    fn a_trace_is_refused_while_transmit_is_off() {
        let (mut a, b) = pair();
        set_path(&mut a, &b, &[0x11], 1);
        a.rig.radio.gate = TxGate::Unconfigured;
        assert_eq!(
            a.ui(&UiCommand::Trace { to: b.prefix() }),
            UiReply::Refused(UiRefusal::TxOff)
        );
    }

    #[test]
    fn the_trace_path_goes_out_and_back_without_its_turning_point_twice() {
        let mut p = [0u8; 64];
        assert_eq!(trace_path(&[1], 1, &mut p), Some(1));
        assert_eq!(&p[..1], &[1]);
        assert_eq!(trace_path(&[1, 2, 3], 1, &mut p), Some(5));
        assert_eq!(&p[..5], &[1, 2, 3, 2, 1]);
        assert_eq!(trace_path(&[1, 2, 3, 4], 2, &mut p), Some(6));
        assert_eq!(&p[..6], &[1, 2, 3, 4, 1, 2]);
        assert_eq!(trace_path(&[], 1, &mut p), None, "no hop, no trace");
        let mut small = [0u8; 4];
        assert_eq!(
            trace_path(&[1, 2, 3], 1, &mut small),
            None,
            "five bytes do not fit in four"
        );
    }

    /// The contact `to`, as the bound command names it.
    fn bound(to: UiBound, attempt: u8, ts: Option<u32>, text: &[u8]) -> UiCommand<'_> {
        UiCommand::SendBound {
            to,
            attempt,
            ts,
            text,
        }
    }

    /// The tag of channel slot `idx` as it is now.
    fn tag_of(n: &mut Node, idx: u8) -> [u8; 32] {
        let mut tag = None;
        n.role.ui_for_each_channel(&mut |i, d| {
            if i == idx {
                tag = Some(channel_tag(d));
            }
        });
        tag.expect("configured")
    }

    #[test]
    fn a_bound_message_is_the_same_packet_as_an_ordinary_one() {
        let (mut a, b) = pair();
        sent_frames(&mut a, 3000);
        for attempt in [0, 1] {
            let ts = Some(T0_RTC + 50);
            let plain = UiCommand::SendDm {
                to: b.prefix(),
                attempt,
                ts,
                text: b"to b",
            };
            assert!(matches!(a.ui(&plain), UiReply::DmSent { .. }));
            let one = one_packet(sent_frames(&mut a, 3000));
            let c = bound(UiBound::Contact(b.key()), attempt, ts, b"to b");
            assert!(matches!(a.ui(&c), UiReply::DmSent { .. }));
            assert!(one == one_packet(sent_frames(&mut a, 3000)));
        }
    }

    #[test]
    fn a_bound_channel_message_goes_to_that_channel_only() {
        let (mut a, _b) = pair();
        sent_frames(&mut a, 3000);
        let tag = tag_of(&mut a, 0);
        let to = UiBound::Channel { idx: 0, tag };
        assert!(matches!(
            a.ui(&bound(to, 0, None, b"all")),
            UiReply::ChannelSent { .. }
        ));
        one_packet(sent_frames(&mut a, 3000));
        let mut other = tag;
        other[31] ^= 1;
        for to in [
            UiBound::Channel { idx: 0, tag: other },
            UiBound::Channel { idx: 1, tag },
            UiBound::Channel { idx: 255, tag },
            UiBound::Channel {
                idx: 1,
                tag: channel_tag(&ChannelDetails::default()),
            },
        ] {
            assert_eq!(
                a.ui(&bound(to, 0, None, b"all")),
                UiReply::Refused(UiRefusal::NotFound)
            );
        }
        // One byte more than fits behind the name: refused, not cut.
        let name = meshcore::txt::c_str(&a.role.prefs().node_name).len();
        let text = [b'x'; MAX_TEXT_LEN];
        let max = MAX_TEXT_LEN - name - 2;
        assert_eq!(
            a.ui(&bound(to, 0, None, &text[..=max])),
            UiReply::Refused(UiRefusal::TooLong)
        );
        assert!(sent_frames(&mut a, 3000).is_empty());
        assert!(matches!(
            a.ui(&bound(to, 0, None, &text[..max])),
            UiReply::ChannelSent { .. }
        ));
    }

    #[test]
    fn a_bound_message_needs_the_whole_key_and_a_prefix_of_its_own() {
        let (mut a, b) = pair();
        sent_frames(&mut a, 3000);
        let mut twin = LocalIdentity::from_seed(&[0x77; 32]).identity().pub_key;
        twin[..6].copy_from_slice(&b.prefix());
        // Same prefix, another key.
        assert_eq!(
            a.ui(&bound(UiBound::Contact(twin), 0, None, b"x")),
            UiReply::Refused(UiRefusal::NotFound)
        );
        assert!(sent_frames(&mut a, 3000).is_empty());
        // The app's request to an unknown key takes a slot that no list shows.
        let mut f = vec![CMD_SEND_ANON_REQ];
        f.extend_from_slice(&twin);
        f.push(1);
        a.cmd(&f);
        let mut listed = 0;
        a.role.ui_for_each_contact(&mut |_| listed += 1);
        assert_eq!(listed, 1);
        sent_frames(&mut a, 3000);
        for key in [b.key(), twin, [0; 32]] {
            assert_eq!(
                a.ui(&bound(UiBound::Contact(key), 0, None, b"x")),
                UiReply::Refused(UiRefusal::NotFound)
            );
        }
        assert!(sent_frames(&mut a, 3000).is_empty());
    }

    #[test]
    fn a_bound_message_is_refused_while_transmit_is_off_and_prints_no_key() {
        let (mut a, b) = pair();
        a.rig.radio.gate = TxGate::Unconfigured;
        let to = UiBound::Contact(b.key());
        assert_eq!(
            a.ui(&bound(to, 0, None, b"x")),
            UiReply::Refused(UiRefusal::TxOff)
        );
        assert_eq!(std::format!("{to:?}"), "Contact(..)");
        let to = UiBound::Channel {
            idx: 2,
            tag: [9; 32],
        };
        assert_eq!(std::format!("{to:?}"), "Channel(2, ..)");
    }
}
