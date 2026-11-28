//! The `em-host` binary's logic: flags, the stdin reader and the two time modes.

use std::fs;
use std::io::{self, BufRead, Read};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::script::{MAX_FILE_BYTES, MAX_LINE_BYTES, parse_command, parse_script, parse_topology};
use crate::sim::{Mode, Sim, SimConfig};

/// The usage text.
pub const USAGE: &str = "\
usage: em-host [options] [topology-file]

  --net              give companion nodes a TCP link (ports from 5000 up)
  --script FILE      run a script file ('@<ms> <command>' lines)
  --virtual          run as fast as possible instead of in real time
  --seed N           seed of the run (default 1)
  --state-dir DIR    keep each node's files in DIR/<node> (default: RAM)
  --bind ADDR        address of the TCP links (default 127.0.0.1; anything else exposes the
                     unauthenticated companion protocol to that network)
  -h, --help         this text

Realtime mode (the default): virtual time follows the wall clock. ':run <ms>' there does not
wait: it runs the nodes <ms> ahead at once, and real time carries on from that point.

stdin: '<node>: <cli line>', ':link a b snr= rssi= loss= [oneway]', ':unlink a b', ':nodes',
       ':time', ':run <ms>', ':reboot <node>', ':app <node> <hex>', ':quit',
       ':console_bytes <node> <hex>', ':kiss_send <node> <type> [<hex>]', ':kiss_recv <node>',
       ':set_battery_mv <node> <mv|none>'

topology: 'node <name> <repeater|companion|room|sensor|kiss|probe> [seed=N] [tcp=P] [kiss=P]'
  (kiss=P: raw TCP port of a KISS node's host console, loopback unless --bind)
";

/// Parsed command-line flags.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Args {
    /// `--net`
    pub net: bool,
    /// `--script`
    pub script: Option<PathBuf>,
    /// `--virtual`
    pub virtual_time: bool,
    /// `--seed`
    pub seed: Option<u64>,
    /// `--state-dir`
    pub state_dir: Option<PathBuf>,
    /// `--bind`
    pub bind: Option<IpAddr>,
    /// The topology file.
    pub topology: Option<PathBuf>,
    /// `--help`
    pub help: bool,
}

impl Args {
    /// Parses the arguments after the program name.
    ///
    /// # Errors
    ///
    /// A message for an unknown flag, a missing or bad value, or a second topology file.
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Self, String> {
        let mut a = Self::default();
        let mut it = args.into_iter();
        while let Some(arg) = it.next() {
            let mut value = |flag: &str| it.next().ok_or_else(|| format!("{flag} needs a value"));
            match arg.as_str() {
                "--net" => a.net = true,
                "--virtual" => a.virtual_time = true,
                "-h" | "--help" => a.help = true,
                "--script" => a.script = Some(value("--script")?.into()),
                "--state-dir" => a.state_dir = Some(value("--state-dir")?.into()),
                "--seed" => {
                    a.seed = Some(
                        value("--seed")?
                            .parse()
                            .map_err(|_| "--seed must be an unsigned integer".to_string())?,
                    );
                }
                "--bind" => {
                    a.bind = Some(
                        value("--bind")?
                            .parse()
                            .map_err(|_| "--bind must be an IP address".to_string())?,
                    );
                }
                f if f.starts_with('-') => return Err(format!("unknown flag '{f}'")),
                _ => {
                    if a.topology.replace(arg.into()).is_some() {
                        return Err("only one topology file".into());
                    }
                }
            }
        }
        Ok(a)
    }
}

fn read_capped(path: &PathBuf) -> Result<String, String> {
    let f = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut s = String::new();
    f.take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut s)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if s.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("{}: file too large", path.display()));
    }
    Ok(s)
}

/// Messages from the helper threads of the realtime loop.
enum Msg {
    Wake,
    Line(String),
    Eof,
}

fn spawn_stdin(tx: mpsc::Sender<Msg>) {
    let _ = thread::Builder::new().name("stdin".into()).spawn(move || {
        let mut input = io::stdin().lock();
        let cap = (MAX_LINE_BYTES + 2) as u64;
        loop {
            let mut buf = Vec::new();
            match input.by_ref().take(cap).read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if buf.last() != Some(&b'\n') && buf.len() as u64 >= cap {
                        // Overlong: drop the rest of the line, send something the parser refuses.
                        let mut skip = Vec::new();
                        let _ = input.read_until(b'\n', &mut skip);
                        buf = "x".repeat(MAX_LINE_BYTES + 1).into_bytes();
                    }
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if tx.send(Msg::Line(line)).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = tx.send(Msg::Eof);
    });
}

fn flush(sim: &mut Sim) {
    for m in sim.take_messages() {
        println!("{m}");
    }
}

fn run_line(sim: &mut Sim, line: &str) {
    match parse_command(line) {
        Ok(Some(cmd)) => sim.exec(&cmd),
        Ok(None) => {}
        Err(e) => println!("error: {e}"),
    }
    flush(sim);
}

/// Runs the host with `args`; returns the process exit code.
pub fn run(args: &Args) -> i32 {
    if args.help {
        print!("{USAGE}");
        return 0;
    }
    // A booted role is tens of kilobytes and moves by value while it is built, so the
    // simulation runs on a thread with a generous stack.
    let args = args.clone();
    let worker = thread::Builder::new()
        .name("sim".into())
        .stack_size(256 << 20)
        .spawn(move || run_inner(&args));
    match worker.map(thread::JoinHandle::join) {
        Ok(Ok(Ok(()))) => 0,
        Ok(Ok(Err(e))) => {
            eprintln!("em-host: {e}");
            1
        }
        _ => {
            eprintln!("em-host: the simulation thread failed");
            1
        }
    }
}

fn run_inner(args: &Args) -> Result<(), String> {
    let mut cfg = SimConfig {
        net: args.net,
        state_dir: args.state_dir.clone(),
        echo: true,
        mode: if args.virtual_time {
            Mode::Virtual
        } else {
            Mode::Realtime
        },
        ..SimConfig::default()
    };
    if let Some(s) = args.seed {
        cfg.seed = s;
    }
    if let Some(b) = args.bind {
        cfg.bind = b;
        if !b.is_loopback() {
            eprintln!(
                "em-host: WARNING: binding companion links to {b}: the companion protocol has no \
                 authentication, anyone who can reach the port controls the node"
            );
        }
    }
    let topo = match &args.topology {
        Some(p) => parse_topology(&read_capped(p)?).map_err(|e| format!("{}: {e}", p.display()))?,
        None => Default::default(),
    };
    let script = match &args.script {
        Some(p) => parse_script(&read_capped(p)?).map_err(|e| format!("{}: {e}", p.display()))?,
        None => Vec::new(),
    };
    let mode = cfg.mode;
    let mut sim = Sim::from_topology(cfg, &topo).map_err(|e| e.to_string())?;
    flush(&mut sim);
    for n in 0..sim.node_count() {
        if let Some(a) = sim.tcp_addr(n) {
            println!("{}: companion link on {a}", sim.node_name(n).unwrap_or("?"));
        }
        if let Some(a) = sim.kiss_addr(n) {
            println!("{}: KISS console on {a}", sim.node_name(n).unwrap_or("?"));
        }
    }
    let last = script.last().map_or(0, |i| i.at_ms);
    sim.schedule(script);
    match mode {
        Mode::Virtual => run_virtual(&mut sim, last),
        Mode::Realtime => run_realtime(
            &mut sim,
            args.net
                || topo
                    .nodes
                    .iter()
                    .any(|n| n.tcp.is_some() || n.kiss.is_some()),
        ),
    }
    Ok(())
}

fn run_virtual(sim: &mut Sim, last_ms: u64) {
    sim.run_for(last_ms);
    flush(sim);
    let stdin = io::stdin();
    for line in stdin.lock().lines().map_while(Result::ok) {
        run_line(sim, &line);
        if sim.quit_requested() {
            break;
        }
    }
}

fn run_realtime(sim: &mut Sim, has_net: bool) {
    let (tx, rx): (_, Receiver<Msg>) = mpsc::channel();
    let (wtx, wrx) = mpsc::channel::<()>();
    sim.set_wake(Some(wtx));
    let wake_tx = tx.clone();
    let _ = thread::Builder::new().name("wake".into()).spawn(move || {
        while wrx.recv().is_ok() {
            if wake_tx.send(Msg::Wake).is_err() {
                break;
            }
        }
    });
    spawn_stdin(tx);
    let start = Instant::now();
    let mut skew = 0u64;
    loop {
        let target = start.elapsed().as_millis() as u64 + skew;
        let now = sim.now_ms();
        sim.run_for(target.saturating_sub(now));
        flush(sim);
        if sim.quit_requested() {
            return;
        }
        let wait = sim.next_event_in_ms().unwrap_or(100).clamp(1, 100);
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(Msg::Line(l)) => {
                let before = sim.now_ms();
                run_line(sim, &l);
                skew += sim.now_ms() - before;
            }
            Ok(Msg::Eof) if !has_net => return,
            Ok(Msg::Eof | Msg::Wake) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Result<Args, String> {
        Args::parse(s.split_whitespace().map(String::from))
    }

    #[test]
    fn flags() {
        let a = args("--net --virtual --seed 7 --bind 0.0.0.0 --state-dir d --script s t.topo")
            .unwrap();
        assert!(a.net && a.virtual_time);
        assert_eq!(a.seed, Some(7));
        assert_eq!(a.bind, Some("0.0.0.0".parse().unwrap()));
        assert_eq!(a.topology, Some("t.topo".into()));
        assert!(args("--seed x").is_err());
        assert!(args("--bind nope").is_err());
        assert!(args("--seed").is_err());
        assert!(args("--wat").is_err());
        assert!(args("a b").is_err());
        assert!(args("-h").unwrap().help);
    }
}
