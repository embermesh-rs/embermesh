//! Find-me end to end on the simulated medium: a finder companion makes a lost companion on
//! whose allow list it is sound its alert, and reads the reply's signal readings and trend.

pub mod qa_support;

use em_host::RoleKind;
use em_host::medium::NodeId;
use meshcore::companion::ContactMsg;
use meshcore::txt::{TXT_TYPE_CLI_COMMAND, TXT_TYPE_CLI_DATA};
use qa_support::{Net, big_stack, exchange_adverts, good};

/// Runs a console command and returns the reply line (without the echo and the arrow).
fn cli(net: &mut Net, n: NodeId, line: &str) -> String {
    net.sim.console_output(n);
    net.sim.cli(n, line).expect("cli");
    net.run(5);
    let out = net.sim.console_output(n);
    let reply = out.split("-> ").nth(1).unwrap_or(&out);
    reply.trim_end().to_string()
}

/// The first 8 key bytes in hex, as the CLI takes and prints them.
fn hex8(key: &[u8; 32]) -> String {
    key[..8].iter().map(|b| format!("{b:02X}")).collect()
}

/// Every contact message queued for `n`'s app, as (txt_type, text).
fn messages(net: &mut Net, n: NodeId) -> Vec<(u8, Vec<u8>)> {
    net.sync_all(n, 20)
        .iter()
        .filter_map(|m| ContactMsg::decode(m))
        .map(|m| (m.txt_type, m.data.to_vec()))
        .collect()
}

/// Lets `finder` find `lost`: puts the finder on the lost node's allow list.
fn allow(net: &mut Net, lost: NodeId, finder: NodeId) {
    let k = hex8(&net.key(finder));
    assert_eq!(cli(net, lost, &format!("set find.allow {k}")), "OK");
    assert_eq!(cli(net, lost, "get find"), "> off allow=1");
}

/// `find beep` from `finder` to `lost`, then time for the round trip.
fn beep(net: &mut Net, finder: NodeId, lost: NodeId, verb: &str) {
    let k = hex8(&net.key(lost));
    assert_eq!(cli(net, finder, &format!("find {verb} {k}")), "OK");
    net.run(15_000);
}

#[test]
fn direct_find_reports_readings_and_a_trend() {
    big_stack(|| {
        let mut net = Net::new(21);
        let finder = net.add("f", RoleKind::Companion, 71);
        let lost = net.add("l", RoleKind::Companion, 72);
        net.link(finder, lost, good());
        net.connect(finder);
        net.connect(lost);
        exchange_adverts(&mut net, &[finder, lost]);
        messages(&mut net, finder);
        messages(&mut net, lost);
        allow(&mut net, lost, finder);

        beep(&mut net, finder, lost, "beep");
        assert!(
            cli(&mut net, lost, "get find").starts_with("> on left="),
            "the alert is on"
        );
        // The request ran on the lost node; its app saw nothing.
        assert!(messages(&mut net, lost).is_empty());
        let last = cli(&mut net, finder, "get find.last");
        assert!(last.contains(" on left="), "{last}");
        assert!(last.contains(" hops=0/0 trend=first "), "{last}");
        let m = messages(&mut net, finder);
        assert_eq!(m.len(), 1, "the reply also reaches the finder's app");
        assert_eq!(m[0].0, TXT_TYPE_CLI_DATA);
        assert!(m[0].1.starts_with(b"> on left="), "{:?}", m[0].1);
        assert!(m[0].1.ends_with(b" hops=0"), "{:?}", m[0].1);

        // Nothing moved: the next reading is steady.
        beep(&mut net, finder, lost, "beep");
        let last = cli(&mut net, finder, "get find.last");
        assert!(last.contains(" trend=steady "), "{last}");

        beep(&mut net, finder, lost, "stop");
        assert!(cli(&mut net, lost, "get find").starts_with("> off"));
        let last = cli(&mut net, finder, "get find.last");
        assert!(last.contains(" off left=0s "), "{last}");
    });
}

#[test]
fn find_through_a_repeater_has_no_trend() {
    big_stack(|| {
        let mut net = Net::new(22);
        let finder = net.add("f", RoleKind::Companion, 81);
        let r = net.add("r", RoleKind::Repeater, 82);
        let lost = net.add("l", RoleKind::Companion, 83);
        net.link(finder, r, good());
        net.link(r, lost, good());
        net.connect(finder);
        net.connect(lost);
        exchange_adverts(&mut net, &[finder, lost]);
        messages(&mut net, finder);
        messages(&mut net, lost);
        allow(&mut net, lost, finder);

        for _ in 0..2 {
            beep(&mut net, finder, lost, "beep");
            assert!(cli(&mut net, lost, "get find").starts_with("> on left="));
            let last = cli(&mut net, finder, "get find.last");
            assert!(last.contains(" trend=n/a "), "{last}");
            assert!(!last.contains(" hops=0/0 "), "{last}");
        }
        assert!(messages(&mut net, lost).is_empty());
    });
}

#[test]
fn an_unlisted_finder_gets_no_alert() {
    big_stack(|| {
        let mut net = Net::new(23);
        let finder = net.add("f", RoleKind::Companion, 91);
        let lost = net.add("l", RoleKind::Companion, 92);
        net.link(finder, lost, good());
        net.connect(finder);
        net.connect(lost);
        exchange_adverts(&mut net, &[finder, lost]);
        messages(&mut net, finder);
        messages(&mut net, lost);

        beep(&mut net, finder, lost, "beep");
        assert_eq!(cli(&mut net, lost, "get find"), "> off allow=0");
        assert_eq!(
            messages(&mut net, lost),
            [(TXT_TYPE_CLI_COMMAND, b"find me".to_vec())],
            "the request is an ordinary CLI message for the app"
        );
        assert_eq!(cli(&mut net, finder, "get find.last"), "> none");
    });
}
