//! Sensor transcript replay: one `sensor_session` input into `embermesh::roles::sensor::RoomServerRole`
//! over the testkit doubles, with the oracle's tick schedule (every 1000 ms plus every ms of each
//! `hot` range; queued inputs applied before the tick, local CLI lines first).

use embermesh::cli::CliCaps;
use embermesh::effects::SaveMask;
use embermesh::prefs::BuildDefaults;
use embermesh::role::{BootCfg, MeshEvent, Persist, Role, Sys};
use embermesh::roles::room::RoomServerRole;
use embermesh::storage::ram::{RamStorage, block_on};
use embermesh::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
use meshcore::dispatcher::Env;
use meshcore::identity::LocalIdentity;
use meshcore::rng::Rng;
use serde_json::{Value, json};

use super::kiss::{hex, unhex};

use super::sensor::{TBoard, TestCrypto, echoed};

type Store = RamStorage<12, 8192>;

/// Replay options.
#[derive(Clone, Copy, Default)]
pub struct Opts {
    /// Anchor the clock floor (`trust_clock`) at boot, as a platform with a retained clock does.
    pub trust_clock: bool,
}

fn cfg(build_epoch: u32) -> BootCfg {
    BootCfg {
        firmware_version: "1.18.2-zephcore",
        build_date: "2026 Nov 24",
        manufacturer: "mcx-oracle",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        build_epoch,
        adv_blob_slots: 20,
    }
}

/// Replays the oracle's RNG bytes (zeros after the end), as `ScriptRng` does.
struct SeqRng {
    bytes: Vec<u8>,
    pos: usize,
}
impl Rng for SeqRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for d in dest {
            *d = self.bytes.get(self.pos).copied().unwrap_or(0);
            self.pos += 1;
        }
    }
}

/// The result of a replay.
pub struct Run {
    /// `{t, ev: "tx", bytes}` and `{t, ev: "cli", reply}` (reply hex) in order.
    pub out: Vec<Value>,
    /// Files in the role's storage after the run: `(path, bytes)`.
    pub files: Vec<(String, Vec<u8>)>,
    /// Console text written during boot (the default-password warning).
    pub boot_console: String,
}

/// Replays one session.
pub fn replay(input: &Value, opts: Opts) -> Run {
    let u = |k: &str| input[k].as_u64().unwrap_or_else(|| panic!("{k}"));
    let rtc_base = u("rtc_base") as u32;
    let mut prv = unhex(&input["self_prv"]);
    prv.extend(unhex(&input["self_pub"]));
    let id = LocalIdentity::import(&prv).expect("identity");
    let mut store = Store::new();
    store
        .put("/repeater/_main.id", &id.to_storage()[..])
        .unwrap();
    let mut rig = Rig::new();
    rig.rtc = ManualRtc(rtc_base);
    let mut board = TBoard {
        battery_mv: Some(3987),
        temp: Some(23.5),
        gpio: 0,
    };
    let mut role: Box<RoomServerRole<QueueRadio<32>>> = {
        let mut sys = Sys {
            env: Env {
                ms: &rig.clock,
                rtc: &mut rig.rtc,
                rng: &mut rig.rng,
            },
            link: &mut rig.link,
            console: &mut rig.console,
            board: &mut board,
            radio: &mut rig.radio,
        };
        let (role, _) = block_on(RoomServerRole::boot(
            QueueRadio::new(),
            &mut store,
            &cfg(if opts.trust_clock {
                rtc_base - 86_400
            } else {
                0
            }),
            &mut sys,
            &mut TestCrypto(XorShiftRng(7)),
        ))
        .expect("boot");
        Box::new(role)
    };
    let boot_console = String::from_utf8_lossy(&rig.console.output).to_string();
    rig.console.output.clear();
    if opts.trust_clock {
        role.trust_clock(rtc_base, 0);
    }
    let mut seq = SeqRng {
        bytes: unhex(&input["rng"]),
        pos: 0,
    };
    let hot: Vec<(u64, u64)> = input["hot"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r[0].as_u64().unwrap(), r[1].as_u64().unwrap()))
        .collect();
    let events = input["events"].as_array().unwrap();
    let grid = input["grid"].as_u64().unwrap_or(1000);
    let mut console_all = String::new();
    let read_hot = input["read_hot"] == true;
    let mut out = Vec::new();
    for t in 0..=u("t_end") {
        let due = t % grid == 0
            || (read_hot && t % 60_000 < 40_000)
            || hot.iter().any(|&(a, b)| t >= a && t <= b);
        if !due {
            continue;
        }
        let now = t as u32;
        rig.clock.set(now);
        rig.rtc = ManualRtc(rtc_base + now / 1000);
        for e in events.iter().filter(|e| e["t"] == t) {
            match e["ev"].as_str().unwrap() {
                "rx" => {
                    assert!(
                        role.mesh_mut()
                            .radio()
                            .push_rx(&unhex(&e["frame"]), 20, -70)
                    );
                }
                "cli" => {
                    rig.console
                        .push_input(e["cmd"].as_str().unwrap().as_bytes());
                    rig.console.push_input(b"\r");
                }
                other => panic!("{other}"),
            }
        }
        {
            let mut sys = Sys {
                env: Env {
                    ms: &rig.clock,
                    rtc: &mut rig.rtc,
                    rng: &mut seq,
                },
                link: &mut rig.link,
                console: &mut rig.console,
                board: &mut board,
                radio: &mut rig.radio,
            };
            let fx = role.on_event(MeshEvent::TIMER, &mut sys);
            if fx.save != SaveMask::NONE {
                block_on(role.save(fx.save, &mut store)).expect("save");
            }
        }
        // The console keeps 512 bytes: take what is there at every tick.
        console_all.push_str(&String::from_utf8_lossy(&rig.console.output));
        rig.console.output.clear();
        while let Some(f) = role.mesh_mut().radio().tx_log.pop_front() {
            let f: Vec<u8> = f.to_vec();
            out.push(json!({"t": t, "ev": "tx", "bytes": hex(&f)}));
        }
    }
    // "<echo>\r\n  -> <reply>\r\n" per command, in order: the reply is what the oracle's
    // `handleCommand` wrote.
    let mut at = 0;
    let cmds: Vec<(u64, &str)> = events
        .iter()
        .filter(|e| e["ev"] == "cli")
        .map(|e| (e["t"].as_u64().unwrap(), e["cmd"].as_str().unwrap()))
        .collect();
    // (t, start of the reply segment, start of this command's echo)
    let mut echoes = Vec::new();
    for (t, cmd) in &cmds {
        let echo = format!("{}\r\n", echoed(cmd));
        // The echo starts a line: a reply that merely contains the next command's text
        // (`??: neighbors` before `neighbors`) must not be taken for its echo.
        let pos = console_all[at..]
            .match_indices(&echo)
            .map(|(p, _)| p + at)
            .find(|&p| p == 0 || console_all.as_bytes()[p - 1] == b'\n');
        echoes.push((*t, pos.map(|p| p + echo.len()), pos));
        if let Some(p) = pos {
            at = p + echo.len();
        }
    }
    for (k, (t, start, _)) in echoes.iter().enumerate() {
        let end = echoes[k + 1..]
            .iter()
            .find_map(|e| e.2)
            .unwrap_or(console_all.len());
        let seg = start.map_or("", |s0| &console_all[s0..end.max(s0)]);
        // A reply is `  -> <text>`; text the command printed straight to the console (`get acl`) is not one.
        let reply = seg
            .strip_prefix("  -> ")
            .map_or("", |r| r.trim_end_matches(['\r', '\n']));
        out.push(json!({"t": t, "ev": "cli", "reply": hex(reply.as_bytes())}));
    }
    let files = [
        "/repeater/acl",
        "/repeater/acl_ts",
        "/repeater/prefs.json",
        "/repeater/_main.id",
    ]
    .iter()
    .filter_map(|p| store.get(p).map(|b| ((*p).to_string(), b.to_vec())))
    .collect();
    Run {
        out,
        files,
        boot_console,
    }
}
