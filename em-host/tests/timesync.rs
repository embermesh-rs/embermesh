//! Mesh time sync across nodes: nodes with wrong clocks listen to the signed
//! adverts of six repeaters over an hour and converge on the real time.

mod common;

use common::good;
use em_host::sim::DEFAULT_EPOCH;
use em_host::{NodeSpec, RoleKind, Sim, SimConfig};

/// Runs on a thread with a big stack (a booted role is large).
fn big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test thread panicked");
}

fn true_time(sim: &Sim) -> u32 {
    DEFAULT_EPOCH + (sim.now_ms() / 1000) as u32
}

struct World {
    sim: Sim,
    senders: Vec<usize>,
}

/// Six repeaters that advertise (zero-hop, 10 s apart) at the start and again an hour later.
fn world() -> World {
    let mut sim = Sim::new(SimConfig::default());
    let senders: Vec<usize> = (0..6)
        .map(|i| {
            sim.add_node(NodeSpec::new(&format!("s{i}"), RoleKind::Repeater).seed(10 + i))
                .expect("sender")
        })
        .collect();
    World { sim, senders }
}

impl World {
    fn listener(&mut self, name: &str, kind: RoleKind, seed: u64, offset: i64, on: bool) -> usize {
        let id = self
            .sim
            .add_node(NodeSpec::new(name, kind).seed(seed))
            .expect("listener");
        for &s in &self.senders {
            self.sim.link(id, s, good()).expect("link");
        }
        let wrong = i64::from(DEFAULT_EPOCH) + offset;
        self.sim.set_wall_secs(id, wrong as u32).expect("set wall");
        if on {
            self.sim.cli(id, "set meshtimesync on").expect("cli");
        }
        id
    }

    fn advert_round(&mut self) {
        for i in 0..self.senders.len() {
            let s = self.senders[i];
            self.sim.cli(s, "advert.zerohop").expect("advert");
            self.sim.run_for(10_000);
        }
    }

    /// Two rounds an hour apart, then until `until_ms`.
    fn run(&mut self, until_ms: u64) {
        self.sim.run_for(30_000);
        self.advert_round();
        self.sim
            .run_until(3_600_000 + 30_000 - self.sim.now_ms(), |_| false);
        self.advert_round();
        let left = until_ms.saturating_sub(self.sim.now_ms());
        self.sim.run_for(left);
    }
}

fn err(sim: &Sim, node: usize) -> i64 {
    i64::from(sim.wall_secs(node).expect("wall")) - i64::from(true_time(sim))
}

#[test]
fn repeaters_and_companions_with_wrong_clocks_converge_on_the_senders() {
    big_stack(|| {
        let mut w = world();
        let ahead_rep = w.listener("ahead-rep", RoleKind::Repeater, 31, 1000, true);
        let behind_rep = w.listener("behind-rep", RoleKind::Repeater, 32, -1000, true);
        let behind_comp = w.listener("behind-comp", RoleKind::Companion, 33, -1000, true);
        // Forward-only: a companion that is ahead is told so and left alone.
        let ahead_comp = w.listener("ahead-comp", RoleKind::Companion, 34, 1000, true);
        // The pref is off: dry run only.
        let off_rep = w.listener("off-rep", RoleKind::Repeater, 35, 1000, false);
        // A manual set arms 7 days of suppression: no step.
        let manual = w.listener("manual-rep", RoleKind::Repeater, 36, 0, true);
        let before = [
            err(&w.sim, ahead_rep),
            err(&w.sim, behind_rep),
            err(&w.sim, behind_comp),
            err(&w.sim, ahead_comp),
        ];
        assert_eq!(before, [1000, -1000, -1000, 1000]);

        w.sim.run_for(1_000);
        let t = w.sim.wall_secs(manual).expect("wall") + 2000;
        w.sim.cli(manual, &format!("time {t}")).expect("time");
        w.run(4_700_000);

        // Forward (repeater, companion): within a few seconds of true.
        for n in [behind_rep, behind_comp] {
            let e = err(&w.sim, n);
            assert!(e.abs() <= 5, "node {n} is {e} s off");
        }
        // Backward (repeater): slewed, not stepped. The clock runs at 11/12 until it matches, so
        // it has lost one twelfth of the time since the set (about 4 700 s) of its 1 000 s lead.
        let e = err(&w.sim, ahead_rep);
        assert!(
            (1..1000).contains(&e),
            "the repeater is still slewing back: {e} s ahead"
        );
        // Forward-only companion, pref-off repeater and the manually set one did not step.
        assert_eq!(err(&w.sim, ahead_comp), 1000);
        assert_eq!(err(&w.sim, off_rep), 1000);
        assert!((err(&w.sim, manual) - 2000).abs() <= 2);

        // The status shows why.
        w.sim.console_output(ahead_comp);
        w.sim.cli(ahead_comp, "get meshtimesync").expect("cli");
        w.sim.run_for(100);
        let out = w.sim.console_output(ahead_comp);
        assert!(out.contains("skipped: forward-only"), "{out}");
        w.sim.console_output(manual);
        w.sim.cli(manual, "get meshtimesync").expect("cli");
        w.sim.run_for(100);
        let out = w.sim.console_output(manual);
        assert!(out.contains("hold (suppressed)"), "{out}");
    });
}
