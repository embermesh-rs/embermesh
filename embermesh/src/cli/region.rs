//! The `region` sub-CLI (`CommonCLI::handleRegionCmd`) and the `region load` line reader.

use meshcore::region::{REGION_DENY_FLOOD, RegionMap};

use super::util::{Buf, parse_text_parts, utf8_prefix};
use super::{Cx, reply};
use crate::effects::SaveMask;

/// Indent levels a loaded region tree may have (`load_stack` has 8 slots).
const LOAD_DEPTH: usize = 8;

/// A `region load` in progress: the map being built and the parent at each indent level.
#[derive(Clone, Debug)]
pub struct RegionLoad {
    active: bool,
    temp: RegionMap,
    stack: [Option<u16>; LOAD_DEPTH],
}

impl RegionLoad {
    /// No load in progress.
    pub fn new() -> Self {
        let mut l = Self::blank();
        l.init();
        l
    }

    /// All zero, for a blank role in `.bss` (P4-DESIGN section 3); [`init`](Self::init) makes it
    /// equal to [`new`](Self::new).
    pub const fn blank() -> Self {
        Self {
            active: false,
            temp: RegionMap::blank(),
            stack: [None; LOAD_DEPTH],
        }
    }

    /// The non-zero state of [`new`](Self::new), in place.
    pub fn init(&mut self) {
        self.temp.init();
    }

    /// Whether the next lines are region rows.
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// `startRegionsLoad`: rebuild the regions in a temporary map.
    pub fn start(&mut self, live: &RegionMap) {
        self.temp.reset_from(live);
        self.stack = [None; LOAD_DEPTH];
        self.stack[0] = Some(0);
        self.active = true;
    }
}

impl Default for RegionLoad {
    fn default() -> Self {
        Self::new()
    }
}

/// The region map and its load state, owned by a server role.
#[derive(Clone, Debug, Default)]
pub struct RegionState {
    /// The live map.
    pub map: RegionMap,
    /// The `region load` state.
    pub load: RegionLoad,
}

impl RegionState {
    /// An empty map and no load in progress.
    pub fn new() -> Self {
        Self::default()
    }

    /// All zero, for a blank role in `.bss` (P4-DESIGN section 3).
    pub const fn blank() -> Self {
        Self {
            map: RegionMap::blank(),
            load: RegionLoad::blank(),
        }
    }

    /// The non-zero state of [`new`](Self::new), in place.
    pub fn init(&mut self) {
        self.map.init();
        self.load.init();
    }
}

/// A continuation line while a `region load` is active (`handleRegionLoadLine`). Returns the
/// command to run when an unindented name-like line aborts the load.
pub(crate) fn load_line<'c>(cx: &mut Cx<'_>, command: &'c [u8]) -> Option<&'c [u8]> {
    let blank = super::is_blank_line(command);
    let st = cx.host.regions()?;
    if blank {
        st.map = st.load.temp.clone();
        st.load.active = false;
        let n = st.map.count();
        reply!(cx, "OK - loaded {n} regions");
        return None;
    }
    let np = command.iter().take_while(|&&b| b == b' ').count();
    let rest = &command[np..];
    let indent = np;
    if indent == 0
        && rest
            .first()
            .is_some_and(|&b| RegionMap::<1>::is_name_char(b))
    {
        st.load.active = false;
        return Some(command);
    }
    let name_len = rest
        .iter()
        .take_while(|&&b| RegionMap::<1>::is_name_char(b))
        .count();
    let name = &rest[..name_len];
    let tail = rest.get(name_len + 1..).unwrap_or_default();
    let flood = tail.contains(&b'F');
    let parent = if indent > 0 && indent < LOAD_DEPTH && !name.is_empty() {
        st.load.stack[indent - 1]
    } else {
        None
    };
    if let Some(parent) = parent {
        let (old_id, old_flags) = match st.map.find_by_name(name) {
            Some(o) => (o.id, Some(o.flags)),
            None => (0, None),
        };
        if let Some(nw) = st.load.temp.put_region(name, parent, old_id) {
            nw.flags = old_flags.unwrap_or(if flood { 0 } else { REGION_DENY_FLOOD });
            st.load.stack[indent] = Some(nw.id);
        }
    }
    cx.r.truncate(cx.base);
    None
}

fn rtrim_spaces(mut s: &[u8]) -> &[u8] {
    while let Some((&b' ', rest)) = s.split_last() {
        s = rest;
    }
    s
}

fn skip_spaces(s: &[u8]) -> &[u8] {
    super::util::skip_space(s)
}

/// Exports the tree into the reply, within the region-command cap (`exportTo(reply, cap)`).
fn export_tree(cx: &mut Cx<'_>, cap: usize) {
    let mut buf = [0u8; 160];
    let n = cap.min(buf.len());
    let Some(st) = cx.host.regions() else {
        return;
    };
    st.map.export_to(&mut buf[..n]);
    cx.r.truncate(cx.base);
    cx.r.push_bytes(&buf[..n]);
}

/// `region ...`: `command` starts with `region`.
pub(crate) fn handle_region_cmd(cx: &mut Cx<'_>, command: &[u8]) {
    cx.r.truncate(cx.base);
    // ZephCore: a reply behind a reflected tag is shorter, and the text never exceeds 160 bytes.
    let cap = cx.reply_cap().min(160);

    let cmd = skip_spaces(command);
    if cmd.starts_with(b"region def") && matches!(cmd.get(10), None | Some(b' ')) {
        let payload = rtrim_spaces(skip_spaces(&cmd[10..]));
        if payload.is_empty() {
            reply!(cx, "Err - empty def");
            return;
        }
        let mut cursor = 0u16;
        for tok in payload.split(|&b| b == b' ').filter(|t| !t.is_empty()) {
            if !def_segment(cx, tok, &mut cursor) {
                return;
            }
        }
        export_tree(cx, cap);
        return;
    }

    let (parts, n) = parse_text_parts::<4>(command, b' ');
    let Some(st) = cx.host.regions() else {
        return;
    };
    let cmdw = if n >= 2 { parts[1] } else { &[][..] };
    if n == 1 {
        export_tree(cx, cap);
    } else if n >= 2 && cmdw == b"load" {
        let StateRef { map, load } = split(st);
        load.start(map);
    } else if n >= 2 && cmdw == b"save" {
        let now = cx.host.clock_now();
        cx.host.prefs_mut().discovery_mod_timestamp = now;
        cx.save_prefs();
        cx.fx.save |= SaveMask::REGIONS;
        reply!(cx, "OK");
    } else if n >= 3 && (cmdw == b"allowf" || cmdw == b"denyf") {
        match st.map.find_by_name_prefix_mut(parts[2]) {
            Some(r) => {
                if cmdw == b"allowf" {
                    r.flags &= !REGION_DENY_FLOOD;
                } else {
                    r.flags |= REGION_DENY_FLOOD;
                }
                reply!(cx, "OK");
            }
            None => reply!(cx, "Err - unknown region"),
        }
    } else if n >= 3 && cmdw == b"get" {
        match st.map.find_by_name_prefix(parts[2]) {
            Some(r) => {
                let parent = st.map.find_by_id(r.parent).filter(|p| p.id != 0);
                let flag = if r.flags & REGION_DENY_FLOOD != 0 {
                    ""
                } else {
                    "F"
                };
                let name = utf8_prefix(r.name_bytes());
                match parent {
                    Some(p) => {
                        let pn = utf8_prefix(p.name_bytes());
                        reply!(cx, " {name} ({pn}) {flag}");
                    }
                    None => reply!(cx, " {name} {flag}"),
                }
            }
            None => reply!(cx, "Err - unknown region"),
        }
    } else if n >= 3 && cmdw == b"home" {
        match st.map.find_by_name_prefix(parts[2]).map(|h| h.id) {
            Some(id) => {
                st.map.set_home_region(Some(id));
                let name = st.map.find_by_id(id).map_or(&b""[..], |h| h.name_bytes());
                reply!(cx, " home is now {}", utf8_prefix(name));
            }
            None => reply!(cx, "Err - unknown region"),
        }
    } else if n == 2 && cmdw == b"home" {
        let name = st.map.home_region().map_or(&b"*"[..], |h| h.name_bytes());
        reply!(cx, " home is {}", utf8_prefix(name));
    } else if n >= 3 && cmdw == b"default" {
        if parts[2] == b"<null>" {
            st.map.set_default_region(None);
            cx.host.default_region_changed();
            cx.fx.save |= SaveMask::REGIONS;
            reply!(cx, " default scope is now <null>");
        } else {
            let found = st.map.find_by_name_prefix(parts[2]).map(|d| d.id);
            let id = match found {
                Some(id) => Some(id),
                None => st.map.put_region(parts[2], 0, 0).map(|d| d.id),
            };
            match id {
                Some(id) => {
                    if let Some(d) = st.map.find_by_id_mut(id) {
                        d.flags = 0;
                    }
                    st.map.set_default_region(Some(id));
                    let name = st.map.find_by_id(id).map_or(&b""[..], |d| d.name_bytes());
                    let mut text = Buf::<40>::new(40);
                    let _ = core::fmt::Write::write_str(&mut text, utf8_prefix(name));
                    cx.host.default_region_changed();
                    cx.fx.save |= SaveMask::REGIONS;
                    reply!(cx, " default scope is now {}", text.as_str());
                }
                None => reply!(cx, "Err - region table full"),
            }
        }
    } else if n == 2 && cmdw == b"default" {
        let name = st
            .map
            .default_region()
            .map_or(&b"<null>"[..], |d| d.name_bytes());
        reply!(cx, " default scope is {}", utf8_prefix(name));
    } else if n >= 3 && cmdw == b"put" {
        let parent = if n >= 4 {
            st.map.find_by_name_prefix(parts[3]).map(|p| p.id)
        } else {
            Some(0)
        };
        match parent {
            None => reply!(cx, "Err - unknown parent"),
            Some(pid) => match st.map.put_region(parts[2], pid, 0) {
                None => reply!(cx, "Err - unable to put"),
                Some(r) => {
                    r.flags = 0;
                    reply!(cx, "OK - (flood allowed)");
                }
            },
        }
    } else if n >= 3 && cmdw == b"remove" {
        match st.map.find_by_name(parts[2]).map(|r| r.id) {
            Some(id) => {
                if st.map.remove_region(id) {
                    reply!(cx, "OK");
                } else {
                    reply!(cx, "Err - not empty");
                }
            }
            None => reply!(cx, "Err - not found"),
        }
    } else if n >= 3 && cmdw == b"list" {
        let invert = match parts[2] {
            b"allowed" => false,
            b"denied" => true,
            _ => {
                reply!(cx, "Err - use 'allowed' or 'denied'");
                return;
            }
        };
        let mut buf = [0u8; 160];
        let k = cap.min(buf.len());
        let len = st
            .map
            .export_names_to(&mut buf[..k], REGION_DENY_FLOOD, invert);
        if len == 0 {
            reply!(cx, "-none-");
        } else {
            cx.r.truncate(cx.base);
            cx.r.push_bytes(&buf[..len]);
        }
    } else {
        reply!(cx, "Err - ??");
    }
}

struct StateRef<'a> {
    map: &'a RegionMap,
    load: &'a mut RegionLoad,
}

fn split(st: &mut RegionState) -> StateRef<'_> {
    StateRef {
        map: &st.map,
        load: &mut st.load,
    }
}

/// One `region def` token; false after an error reply.
fn def_segment(cx: &mut Cx<'_>, tok: &[u8], cursor: &mut u16) -> bool {
    let (name, jump) = match tok.iter().position(|&b| b == b'|' || b == b',') {
        Some(q) => (&tok[..q], Some(rtrim_spaces(skip_spaces(&tok[q + 1..])))),
        None => (tok, None),
    };
    let name = skip_spaces(name);
    if name.is_empty() {
        reply!(cx, "Err - empty name");
        return false;
    }
    if jump.is_some_and(<[u8]>::is_empty) {
        reply!(cx, "Err - empty jump");
        return false;
    }
    let Some(st) = cx.host.regions() else {
        return false;
    };
    let Some(r) = st.map.put_region(name, *cursor, 0) else {
        reply!(cx, "Err - put failed: {}", utf8_prefix(name));
        return false;
    };
    r.flags = 0;
    let rid = r.id;
    match jump {
        Some(j) => match st.map.find_by_name_prefix(j).map(|e| e.id) {
            Some(id) => *cursor = id,
            None => {
                reply!(cx, "Err - unknown jump: {}", utf8_prefix(j));
                return false;
            }
        },
        None => *cursor = rid,
    }
    true
}
