//! Contacts, channels and messages, as an app gets them.
//!
//! An app knows a chat by a short text ([`chat_id`]): the first 6 bytes of the contact's public key, or
//! the channel's number. Nothing here gives it more of a key, a channel's secret, or what binds a
//! message to its recipient. Names and texts come from the mesh and are as untrusted as the app; they
//! are only copied.
//!
//! Whether the app may have any of it was asked before. The numbers it sends are compared, never added
//! to without a limit, so none of them can lead outside of what is there.

use core::fmt::Write as _;

use em_appkit::value::{TooBig, Value, Writer};

use crate::model::{
    ChannelSummary, ContactKind, ContactSummary, ConvId, Delivery, Message, MsgId, PathInfo, UiNode,
};

/// The most contacts in one answer.
pub const CONTACTS_MAX: usize = 32;
/// The most messages in one answer.
pub const MESSAGES_MAX: usize = 8;
/// The most ids `messages.since` looks at.
const LOOK_MAX: u32 = 32;

/// The first bytes of a contact's public key.
type Prefix = [u8; 6];

/// What an app calls a chat: `@` and 12 hex digits for a contact, `#` and the number for a channel.
pub(crate) fn chat_id(conv: ConvId) -> heapless::String<13> {
    let mut id = heapless::String::new();
    // 13 bytes are enough for both.
    let _ = match conv {
        ConvId::Dm(prefix) => id
            .push('@')
            .map_err(|_| core::fmt::Error)
            .and_then(|()| prefix.iter().try_for_each(|b| write!(id, "{b:02x}"))),
        ConvId::Channel(n) => write!(id, "#{n}"),
    };
    id
}

/// The chat with this id; `None` when no chat could have it.
pub(crate) fn parse_chat(id: &[u8]) -> Option<ConvId> {
    let digits = |s: &[u8], radix| s.iter().all(|b| char::from(*b).is_digit(radix));
    match id.split_first()? {
        (b'@', hex) if hex.len() == 12 && digits(hex, 16) => {
            let hex = core::str::from_utf8(hex).ok()?;
            let n = u64::from_str_radix(hex, 16).ok()?;
            let [_, _, prefix @ ..] = n.to_be_bytes();
            Some(ConvId::Dm(prefix))
        }
        (b'#', n) if digits(n, 10) => {
            let n = core::str::from_utf8(n).ok()?.parse().ok()?;
            Some(ConvId::Channel(n))
        }
        _ => None,
    }
}

fn map<const N: usize>(w: &mut Writer<'_>, entries: [(&str, Value<'_>); N]) -> Result<(), TooBig> {
    w.value(Value::Map(N as u8))?;
    for (key, value) in entries {
        w.key(key.as_bytes())?;
        w.value(value)?;
    }
    Ok(())
}

fn chat(id: &heapless::String<13>) -> Value<'_> {
    Value::Str(id.as_bytes())
}

fn contact(w: &mut Writer<'_>, c: &ContactSummary) -> Result<(), TooBig> {
    let kind = match c.kind {
        ContactKind::Companion => "companion",
        ContactKind::Repeater => "repeater",
        ContactKind::Room => "room",
        ContactKind::Sensor => "sensor",
        ContactKind::Unknown => "unknown",
    };
    let hops = match c.path {
        PathInfo::Direct => Value::Int(0),
        PathInfo::Hops(n) => Value::Int(n.into()),
        PathInfo::Unknown => Value::Nil,
    };
    let heard = c.last_heard_age_s;
    map(
        w,
        [
            ("chat", chat(&chat_id(ConvId::Dm(c.prefix)))),
            ("name", Value::Str(c.name.as_bytes())),
            ("kind", Value::Str(kind.as_bytes())),
            ("heard", heard.map_or(Value::Nil, |s| Value::Int(s.into()))),
            ("hops", hops),
            ("can_chat", Value::Bool(c.can_chat)),
        ],
    )
}

/// `contacts.list`: those after `from`, and the `from` for the next ones.
///
/// The node has its contacts in the order they were heard, which changes between two calls. So the
/// pages go by key: whatever changes, each contact that is there all the time is on exactly one page.
/// Within a page the order is the node's. Two contacts with the same chat id are one here.
pub(super) fn contacts(
    w: &mut Writer<'_>,
    node: &dyn UiNode,
    from: Option<Prefix>,
) -> Result<(), TooBig> {
    // The lowest keys after `from`, in order: a page, and one to see whether there are more.
    let mut page: heapless::Vec<Prefix, { CONTACTS_MAX + 1 }> = heapless::Vec::new();
    node.for_each_contact(&mut |c| {
        if from.is_some_and(|from| c.prefix <= from) {
            return;
        }
        if let Err(at) = page.binary_search(&c.prefix) {
            if page.is_full() && at < page.len() {
                page.pop();
            }
            // Refused when it is full, which is then with lower ones.
            let _ = page.insert(at, c.prefix);
        }
    });
    let more = page.len() > CONTACTS_MAX;
    page.truncate(CONTACTS_MAX);
    let next = page
        .last()
        .filter(|_| more)
        .map(|p| chat_id(ConvId::Dm(*p)));

    w.value(Value::Array(2))?;
    let list = w.begin_array()?;
    let (mut count, mut written) = (0, Ok(()));
    node.for_each_contact(&mut |c| {
        if written.is_ok()
            && let Some(at) = page.iter().position(|p| *p == c.prefix)
        {
            page.swap_remove(at);
            written = contact(w, c);
            count += 1;
        }
    });
    written?;
    w.end_array(list, count);
    w.value(next.as_ref().map_or(Value::Nil, chat))
}

/// `channels.list`.
pub(super) fn channels(w: &mut Writer<'_>, node: &dyn UiNode) -> Result<(), TooBig> {
    let list = w.begin_array()?;
    let (mut count, mut written) = (0, Ok(()));
    node.for_each_channel(&mut |c: &ChannelSummary| {
        if written.is_ok() {
            let id = chat_id(ConvId::Channel(c.idx));
            let name = Value::Str(c.name.as_bytes());
            written = map(w, [("chat", chat(&id)), ("name", name)]);
            count += 1;
        }
    });
    written?;
    w.end_array(list, count);
    Ok(())
}

fn message(w: &mut Writer<'_>, m: &Message) -> Result<(), TooBig> {
    let state = m.delivery.map(|d| match d {
        Delivery::Sending => "sending",
        Delivery::Sent | Delivery::Repeated => "sent",
        Delivery::Acked => "acked",
        Delivery::Failed => "failed",
    });
    map(
        w,
        [
            ("id", Value::Int(m.id.0.into())),
            ("chat", chat(&chat_id(m.conv))),
            ("from", Value::Str(m.sender.as_bytes())),
            ("out", Value::Bool(m.outgoing)),
            ("time", Value::Int(m.time.into())),
            ("text", Value::Str(m.text.as_bytes())),
            (
                "state",
                state.map_or(Value::Nil, |s| Value::Str(s.as_bytes())),
            ),
        ],
    )
}

/// `messages.list`: the last ones of a chat before the id `before`, or of all. A chat that is not there
/// has none: that must not be told apart from one without messages.
pub(super) fn messages(
    w: &mut Writer<'_>,
    node: &dyn UiNode,
    conv: ConvId,
    before: Option<i64>,
) -> Result<(), TooBig> {
    let list = w.begin_array()?;
    let (mut count, mut written) = (0, Ok(()));
    if let Some((oldest, newest)) = node.message_range()
        && before.is_none_or(|b| b > oldest.0.into())
    {
        // Beyond the newest it is as good as none.
        let before = before
            .filter(|b| *b <= newest.0.into())
            .and_then(|b| u32::try_from(b).ok());
        node.messages(conv, before.map(MsgId), MESSAGES_MAX, &mut |m| {
            if written.is_ok() {
                written = message(w, m);
                count += 1;
            }
        });
    }
    written?;
    w.end_array(list, count);
    Ok(())
}

/// The newest message's id, 0 when there is none.
pub(super) fn newest(node: &dyn UiNode) -> u32 {
    node.message_range().map_or(0, |(_, newest)| newest.0)
}

/// `messages.since`: those of all chats after the id `after`, the id for the next call, and whether
/// there were others that are gone. Without `after` none, and the id of the newest.
pub(super) fn since(
    w: &mut Writer<'_>,
    node: &dyn UiNode,
    after: Option<i64>,
) -> Result<(), TooBig> {
    w.value(Value::Array(3))?;
    let list = w.begin_array()?;
    // An id that no message has yet is of no use: such as one from before a restart.
    let newest = newest(node);
    let after = after
        .and_then(|a| u32::try_from(a.max(0)).ok())
        .map_or(newest, |a| a.min(newest));
    let next = after.saturating_add(1);
    let first = node
        .message_range()
        .map_or(next, |(oldest, _)| next.max(oldest.0));
    let (mut last, mut count, mut lost) = (after, 0, first > next);
    if after < newest {
        for id in (first..=newest).take(LOOK_MAX as usize) {
            match node.message(MsgId(id)) {
                Some(m) => {
                    message(w, &m)?;
                    count += 1;
                }
                // It was the oldest, and made room for a new one just now.
                None => lost = true,
            }
            last = id;
            if usize::from(count) == MESSAGES_MAX {
                break;
            }
        }
    }
    w.end_array(list, count);
    w.value(Value::Int(last.into()))?;
    w.value(Value::Bool(lost))
}
