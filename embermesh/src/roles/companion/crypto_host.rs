//! The crypto policy CLI and its glue on the role (experimental `crypto-v2` feature).
//!
//! Local only (the USB console and the app's CLI): a remote contact never reaches these
//! commands, and an image without the feature answers them as any unknown command.
//!
//! - `get crypto`: `> none`, or `<peer>=<policy>` for every stored entry, separated by commas
//!   (a channel shows as `#<name>`), cut with `,...` where the next one would not fit.
//! - `get crypto <contact>`, `get crypto.ch <channel name|index>`: `> legacy|v2|v2only`.
//! - `set crypto <contact> legacy|v2|v2only`, `set crypto.ch <channel name|index> ...`: `OK`
//!   or `Error: ...`. A contact set to legacy is pinned there: it is not upgraded again
//!   automatically. Only a chat contact takes `v2` or `v2only`: a repeater, room server or sensor
//!   is always legacy (`Error: not a chat contact`; `legacy` is `OK` and stores nothing).
//!
//! Contacts resolve as the find-me commands do (an exact name, else a hex key prefix).

use core::fmt::Write as _;

use heapless::String;
use meshcore::envelope::CryptoPolicy;
use meshcore::radio::Radio;

use super::crypto_pol::{PeerKind, PolFull, channel_key, contact_key};
use super::find::FIND_KEY_PREFIX;
use super::{CliReply, CliSource, CompanionRole, Pick, cli_line, find_arg, hex_prefix, split_tag};
use crate::cli::{self, LOCAL_REPLY_MAX};

/// The reply to a policy argument that is none of the three.
const BAD_POLICY: &str = "Error: policy is legacy, v2 or v2only";
/// `get crypto` while the file is damaged.
const DAMAGED: &str = "> damaged file: set crypto reset starts empty";
/// Any `set crypto*` but `reset` while the file is damaged.
const DAMAGED_SET: &str = "Error: policy file damaged, set crypto reset first";
/// `clear` for a peer without an entry.
const NOT_LISTED: &str = "Error: not in list";
/// The reply to `v2` or `v2only` for a repeater, room server or sensor.
const NOT_CHAT: &str = "Error: not a chat contact";
/// The reply when no channel has that name or index.
const NO_CHANNEL: &str = "Error: channel not found";

fn parse_policy(s: &str) -> Option<CryptoPolicy> {
    match s {
        "legacy" => Some(CryptoPolicy::Legacy),
        "v2" => Some(CryptoPolicy::V2),
        "v2only" => Some(CryptoPolicy::V2Only),
        _ => None,
    }
}

fn policy_name(p: CryptoPolicy) -> &'static str {
    match p {
        CryptoPolicy::Legacy => "legacy",
        CryptoPolicy::V2 => "v2",
        CryptoPolicy::V2Only => "v2only",
    }
}

fn policy_reply(p: CryptoPolicy) -> &'static str {
    match p {
        CryptoPolicy::Legacy => "> legacy",
        CryptoPolicy::V2 => "> v2",
        CryptoPolicy::V2Only => "> v2only",
    }
}

/// Writes `tag` and `text` into `reply`; true (the line was handled).
fn crypto_reply(reply: &mut CliReply, tag: &str, text: &str) -> bool {
    let _ = reply.0.push_str(tag);
    let _ = reply.0.push_str(text);
    true
}

/// `<peer> clear`: the peer.
fn strip_clear(arg: &str) -> Option<&str> {
    let (peer, w) = arg.rsplit_once(' ')?;
    (w == "clear").then(|| peer.trim_end())
}

/// Splits `<peer> <policy>` at the last space (a contact or channel name can hold spaces).
fn split_policy(arg: &str) -> Option<(&str, CryptoPolicy)> {
    let (peer, p) = arg.rsplit_once(' ')?;
    Some((peer.trim_end(), parse_policy(p)?))
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Runs a crypto policy line into `reply`. False, with `reply` untouched, for any other
    /// line and for every line from a remote contact.
    pub(super) fn crypto_cli(
        &mut self,
        line: &[u8],
        source: CliSource,
        reply: &mut CliReply,
    ) -> bool {
        if source == CliSource::Remote {
            return false;
        }
        let (tag, cmd) = split_tag(cli_line(line));
        let cmd = cmd.trim_end();
        let cap = match source {
            CliSource::App => meshcore::consts::MAX_FRAME_SIZE - 1,
            _ => LOCAL_REPLY_MAX,
        };
        let damaged = self.h().crypto_damaged;
        let text = if cmd == "get crypto" {
            let r = &mut reply.0;
            let _ = r.push_str(tag);
            if damaged {
                let _ = r.push_str(DAMAGED);
            } else {
                self.crypto_write_all(r, cap);
            }
            return true;
        } else if cmd == "set crypto reset" {
            // Every entry goes; a damaged file is replaced by an empty one at the next save.
            let h = self.h();
            h.crypto.clear();
            h.crypto_damaged = false;
            "OK"
        } else if damaged && (cmd.starts_with("set crypto ") || cmd.starts_with("set crypto.ch ")) {
            DAMAGED_SET
        } else if let Some(arg) = find_arg(cmd, "get crypto.ch") {
            match self.crypto_channel(arg) {
                Ok(k) => policy_reply(self.h().crypto.get(PeerKind::Channel, &k)),
                Err(e) => e,
            }
        } else if let Some(arg) = find_arg(cmd, "set crypto.ch") {
            if let Some(ch) = strip_clear(arg) {
                return crypto_reply(reply, tag, self.crypto_clear_channel(ch));
            }
            match split_policy(arg) {
                None => BAD_POLICY,
                Some((ch, p)) => match self.crypto_channel(ch) {
                    Ok(k) => self.crypto_set(PeerKind::Channel, &k, p),
                    Err(e) => e,
                },
            }
        } else if let Some(arg) = find_arg(cmd, "get crypto") {
            match self.find_pick(arg) {
                // The policy in effect: a server is always legacy.
                Pick::One(k) if !self.is_chat_contact(&k) => policy_reply(CryptoPolicy::Legacy),
                Pick::One(k) => {
                    let k = contact_key(&k);
                    policy_reply(self.h().crypto.get(PeerKind::Contact, &k))
                }
                p => p.error(),
            }
        } else if let Some(arg) = find_arg(cmd, "set crypto") {
            if let Some(who) = strip_clear(arg) {
                return crypto_reply(reply, tag, self.crypto_clear_contact(who));
            }
            match split_policy(arg) {
                None => BAD_POLICY,
                Some((name, p)) => match self.find_pick(name) {
                    Pick::One(k) if self.is_chat_contact(&k) => {
                        self.crypto_set(PeerKind::Contact, &contact_key(&k), p)
                    }
                    // A repeater, room server or sensor is always legacy: nothing is stored
                    // (an entry left in the file is dropped).
                    Pick::One(k) if p == CryptoPolicy::Legacy => {
                        self.h().crypto.remove(PeerKind::Contact, &contact_key(&k));
                        "OK"
                    }
                    Pick::One(_) => NOT_CHAT,
                    e => e.error(),
                },
            }
        } else {
            return false;
        };
        crypto_reply(reply, tag, text)
    }

    /// `set crypto <contact|hex> clear`: drops the contact's entry (it is then legacy, not
    /// pinned). A hex key prefix (8 to 64 digits) that names no contact drops the entries whose
    /// key starts with it, so an entry whose contact was deleted can still go.
    fn crypto_clear_contact(&mut self, who: &str) -> &'static str {
        match self.find_pick(who) {
            Pick::One(k) => {
                self.h().crypto.remove(PeerKind::Contact, &contact_key(&k));
                return "OK";
            }
            Pick::Ambiguous => return Pick::Ambiguous.error(),
            Pick::NotFound => {}
        }
        match hex_prefix(who) {
            Some(p) if self.h().crypto.remove_prefix(PeerKind::Contact, &p) => "OK",
            _ => NOT_LISTED,
        }
    }

    /// `set crypto.ch <channel|#hex> clear`: drops a channel's entry; `#` and the 16 hex digits
    /// `get crypto` shows drop an entry whose channel was deleted.
    fn crypto_clear_channel(&mut self, ch: &str) -> &'static str {
        if let Ok(k) = self.crypto_channel(ch) {
            self.h().crypto.remove(PeerKind::Channel, &k);
            return "OK";
        }
        let hex = ch.strip_prefix('#').unwrap_or(ch);
        match hex_prefix(hex) {
            Some(p) if p.len() == 8 => {
                let mut k = [0u8; 8];
                k.copy_from_slice(&p);
                if self.h().crypto.remove(PeerKind::Channel, &k) {
                    "OK"
                } else {
                    NOT_LISTED
                }
            }
            _ => NO_CHANNEL,
        }
    }

    /// Whether the live contact with this key is a chat contact (not a server or sensor).
    fn is_chat_contact(&mut self, key: &[u8; 32]) -> bool {
        use meshcore::advert::ADV_TYPE_CHAT;
        self.zc
            .inner_mut()
            .tables()
            .contacts()
            .iter()
            .any(|c| c.id.pub_key == *key && c.adv_type == ADV_TYPE_CHAT)
    }

    fn crypto_set(&mut self, kind: PeerKind, key: &[u8; 8], p: CryptoPolicy) -> &'static str {
        match self.h().crypto.set(kind, key, p) {
            Ok(()) => "OK",
            Err(PolFull) => "Error: list full",
        }
    }

    /// The table key of the channel named `arg` exactly, else the one at index `arg`.
    fn crypto_channel(&mut self, arg: &str) -> Result<[u8; 8], &'static str> {
        if arg.is_empty() {
            return Err(NO_CHANNEL);
        }
        let t = self.zc.inner_mut().tables();
        let live = || t.channels().iter().filter(|c| !c.is_empty_slot());
        let mut named = live().filter(|c| c.name_bytes() == arg.as_bytes());
        match (named.next(), named.next()) {
            (Some(c), None) => return Ok(channel_key(&c.channel.secret)),
            (Some(_), Some(_)) => return Err("Error: ambiguous name"),
            (None, _) => {}
        }
        let idx = arg
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| arg.parse::<usize>().ok())
            .flatten();
        idx.and_then(|i| t.channels().get(i))
            .filter(|c| !c.is_empty_slot())
            .map(|c| channel_key(&c.channel.secret))
            .ok_or(NO_CHANNEL)
    }

    /// A channel entry's label: `#<name>`, or `#<key hex>` when no channel has that key.
    fn crypto_channel_label(&mut self, key: &[u8; 8]) -> String<40> {
        let mut out: String<40> = String::new();
        let _ = out.push('#');
        let t = self.zc.inner_mut().tables();
        let name = t
            .channels()
            .iter()
            .filter(|c| !c.is_empty_slot())
            .find(|c| channel_key(&c.channel.secret) == *key)
            .map(|c| cli::util::utf8_prefix(c.name_bytes()));
        match name {
            Some(n) if !n.is_empty() => {
                let _ = out.push_str(n);
            }
            _ => cli::util::write_hex(&mut out, key),
        }
        out
    }

    /// `get crypto`: every stored entry as `<peer>=<policy>`.
    fn crypto_write_all(&mut self, r: &mut String<{ LOCAL_REPLY_MAX + 3 }>, cap: usize) {
        let entries: heapless::Vec<_, { super::crypto_pol::CRYPTO_POL_MAX }> =
            self.h().crypto.entries().iter().copied().collect();
        if entries.is_empty() {
            let _ = r.push_str("> none");
            return;
        }
        let _ = r.push_str("> ");
        for (i, e) in entries.iter().enumerate() {
            let mut item: String<56> = String::new();
            match e.kind {
                PeerKind::Contact => {
                    let k: &[u8; FIND_KEY_PREFIX] = &e.key;
                    let _ = item.push_str(&self.find_name(k));
                }
                PeerKind::Channel => {
                    let _ = item.push_str(&self.crypto_channel_label(&e.key));
                }
            }
            // A pinned contact shows as legacy.
            let _ = write!(item, "={}", policy_name(e.stored.policy()));
            let sep = if i == 0 { "" } else { "," };
            // Room for `,...` unless this is the last entry.
            let room = if i + 1 == entries.len() { cap } else { cap - 4 };
            if r.len() + sep.len() + item.len() > room {
                let _ = r.push_str(sep);
                let _ = r.push_str("...");
                return;
            }
            let _ = r.push_str(sep);
            let _ = r.push_str(&item);
        }
    }
}
