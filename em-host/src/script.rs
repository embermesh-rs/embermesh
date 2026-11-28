//! The text formats: stdin commands, script files and topology files.
//!
//! All of it is untrusted input: sizes are capped and every number is range-checked.
//!
//! ```text
//! # topology
//! node r1 repeater seed=1
//! node c1 companion seed=2 tcp=5000
//! node p1 probe seed=3
//! link r1 c1 snr=8 rssi=-80 loss=0.1 [oneway]
//!
//! # script (the same commands as stdin, each prefixed with an absolute time in ms)
//! @1000 c1: advert
//! @2000 :link r1 c1 loss=0.5
//! @3000 :reboot r1
//! ```

use std::fmt;

use crate::medium::LinkParams;

/// Largest topology or script file read.
pub const MAX_FILE_BYTES: u64 = 1 << 20;
/// Longest raw hex run `:console_bytes` and `:kiss_send` accept, in bytes.
pub const MAX_CONSOLE_HEX: usize = 480;
/// Longest accepted line.
pub const MAX_LINE_BYTES: usize = 1024;
/// Longest node name.
pub const MAX_NAME_LEN: usize = 32;
/// Longest frame `:app` accepts (the companion frame limit).
pub const MAX_APP_FRAME: usize = meshcore::consts::MAX_FRAME_SIZE;

/// A parse failure with the 1-based line it came from (0 for a single command).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// The line number.
    pub line: usize,
    /// What is wrong.
    pub msg: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "line {}: {}", self.line, self.msg)
        } else {
            f.write_str(&self.msg)
        }
    }
}

impl std::error::Error for ParseError {}

fn err<T>(msg: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError {
        line: 0,
        msg: msg.into(),
    })
}

/// The role of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleKind {
    /// The repeater role.
    Repeater,
    /// The companion role.
    Companion,
    /// The room server role (`room`).
    Room,
    /// The sensor role (`sensor`).
    Sensor,
    /// The KISS modem role (`kiss`).
    Kiss,
    /// A bare radio (test double).
    Probe,
}

impl RoleKind {
    /// Parses `repeater`, `companion`, `room`, `sensor`, `kiss` or `probe`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "repeater" => Some(Self::Repeater),
            "companion" => Some(Self::Companion),
            "room" => Some(Self::Room),
            "sensor" => Some(Self::Sensor),
            "kiss" => Some(Self::Kiss),
            "probe" => Some(Self::Probe),
            _ => None,
        }
    }
}

/// A `node` line of a topology.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeDecl {
    /// The name.
    pub name: String,
    /// The role.
    pub role: RoleKind,
    /// The node's seed (the sim default seed plus the node index when absent).
    pub seed: Option<u64>,
    /// The TCP port of the companion link.
    pub tcp: Option<u16>,
    /// The raw TCP port of a KISS node's console.
    pub kiss: Option<u16>,
    /// `radio=unset`: boot with no prefs and no radio preset, so the node does not transmit
    /// until one is set (the default seeds a configured volume).
    pub unprovisioned: bool,
}

/// A `link` line.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkDecl {
    /// Source node.
    pub a: String,
    /// Destination node.
    pub b: String,
    /// Link parameters.
    pub params: LinkParams,
    /// Only `a -> b`.
    pub oneway: bool,
}

/// A parsed topology file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Topology {
    /// Nodes in declaration order.
    pub nodes: Vec<NodeDecl>,
    /// Links in declaration order.
    pub links: Vec<LinkDecl>,
}

/// One executable command (stdin, or a script item).
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `<node>: <cli line>`
    Cli {
        /// Target node.
        node: String,
        /// The line.
        line: String,
    },
    /// `:link a b ...`
    Link(LinkDecl),
    /// `:unlink a b`
    Unlink {
        /// First node.
        a: String,
        /// Second node.
        b: String,
    },
    /// `:nodes`
    Nodes,
    /// `:time`
    Time,
    /// `:run <ms>`
    Run(u64),
    /// `:reboot <node>`
    Reboot(String),
    /// `:app <node> <hex>`: a frame from the companion app (in-memory link).
    App {
        /// Target node.
        node: String,
        /// The frame.
        frame: Vec<u8>,
    },
    /// `:console_bytes <node> <hex>`: raw bytes into the node's console.
    ConsoleBytes {
        /// Target node.
        node: String,
        /// The bytes.
        bytes: Vec<u8>,
    },
    /// `:kiss_send <node> <type hex byte> [<hex data>]`: one KISS frame into the console.
    KissSend {
        /// Target node.
        node: String,
        /// The KISS type byte.
        type_byte: u8,
        /// The frame data.
        data: Vec<u8>,
    },
    /// `:kiss_recv <node>`: the KISS frames the node wrote (type and length are reported).
    KissRecv {
        /// Target node.
        node: String,
    },
    /// `:set_battery_mv <node> <mv|none>`
    SetBatteryMv {
        /// Target node.
        node: String,
        /// The reading; `None` is no battery.
        mv: Option<u16>,
    },
    /// `:quit`
    Quit,
}

/// A script item: a command at an absolute time.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptItem {
    /// Elapsed simulation milliseconds.
    pub at_ms: u64,
    /// The command.
    pub cmd: Command,
}

/// Whether `name` is a valid node name: it starts with an alphanumeric and has only
/// `[A-Za-z0-9_-]` (the name becomes a directory under the state dir, so no `.` or `..`).
pub fn valid_name(name: &str) -> bool {
    name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn name(s: &str) -> Result<String, ParseError> {
    if valid_name(s) {
        Ok(s.to_string())
    } else {
        err(format!("bad node name '{s}'"))
    }
}

fn parse_hex(s: &str) -> Result<Vec<u8>, ParseError> {
    if s.is_empty() || !s.len().is_multiple_of(2) || s.len() / 2 > MAX_APP_FRAME {
        return err("hex frame must be 1..=176 bytes of even-length hex");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).or_else(|_| err("bad hex digit in frame")))
        .collect()
}

fn parse_hex_n(s: &str, max: usize) -> Result<Vec<u8>, ParseError> {
    if s.is_empty() || !s.len().is_multiple_of(2) || s.len() / 2 > max {
        return err(format!("hex must be 1..={max} bytes of even-length hex"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).or_else(|_| err("bad hex digit")))
        .collect()
}

/// Parses `key=value` options of a link line into `p`; returns whether `oneway` was given.
fn link_opts<'a>(
    parts: impl Iterator<Item = &'a str>,
    p: &mut LinkParams,
) -> Result<bool, ParseError> {
    let mut oneway = false;
    for part in parts {
        if part == "oneway" {
            oneway = true;
        } else if let Some(v) = part.strip_prefix("snr=") {
            p.snr_db = v.parse().ok().filter(|x: &f32| x.is_finite()).map_or_else(
                || err("snr must be a finite number"),
                |x| Ok(x.clamp(-32.0, 31.0)),
            )?;
        } else if let Some(v) = part.strip_prefix("rssi=") {
            p.rssi_dbm = v
                .parse()
                .or_else(|_| err("rssi must be an integer in dBm"))?;
        } else if let Some(v) = part.strip_prefix("loss=") {
            p.loss = v
                .parse()
                .ok()
                .filter(|x: &f32| (0.0..=1.0).contains(x))
                .map_or_else(|| err("loss must be in 0..=1"), Ok)?;
        } else {
            return err(format!("unknown option '{part}'"));
        }
    }
    Ok(oneway)
}

fn parse_link<'a>(mut parts: impl Iterator<Item = &'a str>) -> Result<LinkDecl, ParseError> {
    let (Some(a), Some(b)) = (parts.next(), parts.next()) else {
        return err("link needs two node names");
    };
    let mut params = LinkParams::default();
    let oneway = link_opts(parts, &mut params)?;
    Ok(LinkDecl {
        a: name(a)?,
        b: name(b)?,
        params,
        oneway,
    })
}

/// Parses one stdin command (also the body of a script item). Returns `None` for a blank line
/// or a comment.
///
/// # Errors
///
/// [`ParseError`] (line 0) for anything malformed.
pub fn parse_command(line: &str) -> Result<Option<Command>, ParseError> {
    let line = line.trim();
    if line.len() > MAX_LINE_BYTES {
        return err("line too long");
    }
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    if let Some(meta) = line.strip_prefix(':') {
        let mut p = meta.split_whitespace();
        let cmd = match p.next() {
            Some("link") => Command::Link(parse_link(p)?),
            Some("unlink") => {
                let (Some(a), Some(b), None) = (p.next(), p.next(), p.next()) else {
                    return err("usage: :unlink <a> <b>");
                };
                Command::Unlink {
                    a: name(a)?,
                    b: name(b)?,
                }
            }
            Some("nodes") => Command::Nodes,
            Some("time") => Command::Time,
            Some("quit") => Command::Quit,
            Some("run") => {
                let ms = p.next().and_then(|v| v.parse().ok());
                match (ms, p.next()) {
                    (Some(ms), None) => Command::Run(ms),
                    _ => return err("usage: :run <ms>"),
                }
            }
            Some("reboot") => match (p.next(), p.next()) {
                (Some(n), None) => Command::Reboot(name(n)?),
                _ => return err("usage: :reboot <node>"),
            },
            Some("app") => match (p.next(), p.next(), p.next()) {
                (Some(n), Some(h), None) => Command::App {
                    node: name(n)?,
                    frame: parse_hex(h)?,
                },
                _ => return err("usage: :app <node> <hex>"),
            },
            Some("console_bytes") => match (p.next(), p.next(), p.next()) {
                (Some(n), Some(h), None) => Command::ConsoleBytes {
                    node: name(n)?,
                    bytes: parse_hex_n(h, MAX_CONSOLE_HEX)?,
                },
                _ => return err("usage: :console_bytes <node> <hex>"),
            },
            Some("kiss_send") => {
                let (Some(n), Some(t)) = (p.next(), p.next()) else {
                    return err("usage: :kiss_send <node> <type hex> [<hex data>]");
                };
                let type_byte = u8::from_str_radix(t.trim_start_matches("0x"), 16)
                    .or_else(|_| err("type must be one hex byte"))?;
                let data = match (p.next(), p.next()) {
                    (None, _) => Vec::new(),
                    (Some(h), None) => parse_hex_n(h, MAX_CONSOLE_HEX)?,
                    _ => return err("usage: :kiss_send <node> <type hex> [<hex data>]"),
                };
                Command::KissSend {
                    node: name(n)?,
                    type_byte,
                    data,
                }
            }
            Some("kiss_recv") => match (p.next(), p.next()) {
                (Some(n), None) => Command::KissRecv { node: name(n)? },
                _ => return err("usage: :kiss_recv <node>"),
            },
            Some("set_battery_mv") => match (p.next(), p.next(), p.next()) {
                (Some(n), Some(v), None) => Command::SetBatteryMv {
                    node: name(n)?,
                    mv: if v == "none" {
                        None
                    } else {
                        Some(
                            v.parse()
                                .or_else(|_| err("battery must be millivolts or 'none'"))?,
                        )
                    },
                },
                _ => return err("usage: :set_battery_mv <node> <mv|none>"),
            },
            Some(other) => return err(format!("unknown meta command ':{other}'")),
            None => return err("empty meta command"),
        };
        return Ok(Some(cmd));
    }
    match line.split_once(':') {
        Some((node, cli)) if valid_name(node.trim()) => Ok(Some(Command::Cli {
            node: node.trim().to_string(),
            line: cli.trim_start().to_string(),
        })),
        _ => err("expected '<node>: <cli line>' or ':<meta command>'"),
    }
}

fn read_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines().enumerate().map(|(i, l)| (i + 1, l))
}

fn at(line: usize, e: ParseError) -> ParseError {
    ParseError { line, msg: e.msg }
}

/// Parses a script file: `@<ms> <command>` lines, `#` comments. Items are returned sorted by
/// time (stable, so equal times keep file order).
///
/// # Errors
///
/// [`ParseError`] with the offending line.
pub fn parse_script(text: &str) -> Result<Vec<ScriptItem>, ParseError> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return err("script file too large");
    }
    let mut items = Vec::new();
    for (n, raw) in read_lines(text) {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some(rest) = l.strip_prefix('@') else {
            return Err(at(
                n,
                ParseError {
                    line: 0,
                    msg: "script lines start with @<ms>".into(),
                },
            ));
        };
        let (ms, cmd) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let at_ms: u64 = ms.parse().map_err(|_| {
            at(
                n,
                ParseError {
                    line: 0,
                    msg: format!("bad time '{ms}'"),
                },
            )
        })?;
        match parse_command(cmd).map_err(|e| at(n, e))? {
            Some(Command::Run(_)) => {
                return Err(at(
                    n,
                    ParseError {
                        line: 0,
                        msg: ":run is not allowed in a script".into(),
                    },
                ));
            }
            Some(cmd) => items.push(ScriptItem { at_ms, cmd }),
            None => {
                return Err(at(
                    n,
                    ParseError {
                        line: 0,
                        msg: "missing command".into(),
                    },
                ));
            }
        }
    }
    items.sort_by_key(|i| i.at_ms);
    Ok(items)
}

/// Parses a topology file.
///
/// # Errors
///
/// [`ParseError`] with the offending line; duplicate names and links to unknown nodes are
/// errors.
pub fn parse_topology(text: &str) -> Result<Topology, ParseError> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return err("topology file too large");
    }
    let mut topo = Topology::default();
    for (n, raw) in read_lines(text) {
        let l = raw.trim();
        if raw.len() > MAX_LINE_BYTES {
            return Err(at(
                n,
                ParseError {
                    line: 0,
                    msg: "line too long".into(),
                },
            ));
        }
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let mut p = l.split_whitespace();
        let res = match p.next() {
            Some("node") => parse_node(p, &topo).map(|d| topo.nodes.push(d)),
            Some("link") => parse_link(p).and_then(|d| {
                for end in [&d.a, &d.b] {
                    if !topo.nodes.iter().any(|x| &x.name == end) {
                        return err(format!("link to unknown node '{end}'"));
                    }
                }
                topo.links.push(d);
                Ok(())
            }),
            Some(other) => err(format!("unknown directive '{other}'")),
            None => Ok(()),
        };
        res.map_err(|e| at(n, e))?;
    }
    Ok(topo)
}

fn parse_node<'a>(
    mut p: impl Iterator<Item = &'a str>,
    topo: &Topology,
) -> Result<NodeDecl, ParseError> {
    let (Some(n), Some(r)) = (p.next(), p.next()) else {
        return err("usage: node <name> <role> [seed=N] [tcp=P] [kiss=P] [radio=unset]");
    };
    let n = name(n)?;
    if topo.nodes.iter().any(|x| x.name == n) {
        return err(format!("duplicate node '{n}'"));
    }
    let Some(role) = RoleKind::parse(r) else {
        return err(format!("unknown role '{r}'"));
    };
    let (mut seed, mut tcp, mut kiss, mut unprovisioned) = (None, None, None, false);
    for opt in p {
        if let Some(v) = opt.strip_prefix("seed=") {
            seed = Some(
                v.parse()
                    .or_else(|_| err("seed must be an unsigned integer"))?,
            );
        } else if let Some(v) = opt.strip_prefix("tcp=") {
            let port: u16 = v.parse().or_else(|_| err("tcp must be a port number"))?;
            if port == 0 {
                return err("tcp port must not be 0");
            }
            tcp = Some(port);
        } else if let Some(v) = opt.strip_prefix("kiss=") {
            let port: u16 = v.parse().or_else(|_| err("kiss must be a port number"))?;
            if port == 0 || role != RoleKind::Kiss {
                return err("kiss=PORT needs a kiss node and a nonzero port");
            }
            kiss = Some(port);
        } else if opt == "radio=unset" {
            unprovisioned = true;
        } else {
            return err(format!("unknown option '{opt}'"));
        }
    }
    Ok(NodeDecl {
        name: n,
        role,
        seed,
        tcp,
        kiss,
        unprovisioned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_names_parse() {
        for (name, kind) in [
            ("repeater", RoleKind::Repeater),
            ("companion", RoleKind::Companion),
            ("room", RoleKind::Room),
            ("sensor", RoleKind::Sensor),
            ("kiss", RoleKind::Kiss),
            ("probe", RoleKind::Probe),
        ] {
            assert_eq!(RoleKind::parse(name), Some(kind));
        }
        assert_eq!(RoleKind::parse("rooms"), None);
        assert_eq!(RoleKind::parse(""), None);
    }

    #[test]
    fn commands() {
        assert_eq!(parse_command("  # hi").unwrap(), None);
        assert_eq!(
            parse_command("r1: set name a:b").unwrap(),
            Some(Command::Cli {
                node: "r1".into(),
                line: "set name a:b".into()
            })
        );
        assert_eq!(parse_command(":run 50").unwrap(), Some(Command::Run(50)));
        assert!(parse_command(":run -1").is_err());
        assert!(parse_command(":link a").is_err());
        assert!(parse_command(":link a b loss=2").is_err());
        assert!(parse_command(":link a b snr=nan").is_err());
        assert!(parse_command("bad name: x").is_err());
        for bad in [".", "..", ".a", "a.b", "-a", "_a", "a/b", ""] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(parse_command("..: ver").is_err());
        assert!(parse_topology("node .. repeater").is_err());
        assert!(valid_name("r1") && valid_name("a_b-c"));
        assert!(parse_command(":app a 0").is_err());
        assert!(parse_command(":app a zz").is_err());
        assert_eq!(
            parse_command(":app a 01ff").unwrap(),
            Some(Command::App {
                node: "a".into(),
                frame: vec![1, 255]
            })
        );
        assert!(parse_command(&"x".repeat(MAX_LINE_BYTES + 1)).is_err());
    }

    #[test]
    fn script_and_topology() {
        let s = parse_script("@20 :time\n# c\n@10 a: ver\n").unwrap();
        assert_eq!(s[0].at_ms, 10);
        assert_eq!(s[1].cmd, Command::Time);
        assert_eq!(parse_script("@x :time").unwrap_err().line, 1);
        assert!(parse_script(":time").is_err());
        assert!(parse_script("@1 :run 5").is_err());

        let t = parse_topology(
            "node a repeater seed=1\nnode b companion tcp=5001\nlink a b snr=5 rssi=-90 loss=0.25 oneway\n",
        )
        .unwrap();
        assert_eq!(t.nodes.len(), 2);
        assert_eq!(t.nodes[1].tcp, Some(5001));
        assert!(t.links[0].oneway && t.links[0].params.rssi_dbm == -90);
        assert!(parse_topology("node a repeater\nnode a repeater").is_err());
        assert!(parse_topology("link a b").is_err());
        assert!(parse_topology("node a wizard").is_err());
        assert!(parse_topology("node a repeater tcp=0").is_err());
        assert!(parse_topology("bogus").is_err());
        let k = parse_topology("node k kiss kiss=5100\n").unwrap();
        assert_eq!(k.nodes[0].kiss, Some(5100));
        assert!(parse_topology("node k repeater kiss=5100").is_err());
        assert!(parse_topology("node k kiss kiss=0").is_err());
    }

    #[test]
    fn p5_verbs() {
        assert_eq!(
            parse_command(":console_bytes k c0").unwrap(),
            Some(Command::ConsoleBytes {
                node: "k".into(),
                bytes: vec![0xC0]
            })
        );
        assert_eq!(
            parse_command(":kiss_send k 06 11").unwrap(),
            Some(Command::KissSend {
                node: "k".into(),
                type_byte: 6,
                data: vec![0x11]
            })
        );
        assert!(parse_command(":kiss_send k 06").is_ok());
        assert!(parse_command(":kiss_send k zz").is_err());
        assert!(parse_command(":kiss_send k 06 1").is_err());
        assert!(parse_command(":console_bytes k").is_err());
        assert!(parse_command(&format!(":console_bytes k {}", "ab".repeat(481))).is_err());
        assert_eq!(
            parse_command(":kiss_recv k").unwrap(),
            Some(Command::KissRecv { node: "k".into() })
        );
        assert_eq!(
            parse_command(":set_battery_mv s none").unwrap(),
            Some(Command::SetBatteryMv {
                node: "s".into(),
                mv: None
            })
        );
        assert!(parse_command(":set_battery_mv s 3300").is_ok());
        assert!(parse_command(":set_battery_mv s 70000").is_err());
    }
}
