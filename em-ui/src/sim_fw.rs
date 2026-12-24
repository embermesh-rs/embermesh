//! Simulator scenarios and builders for the firmware-update screens.

use std::vec::Vec;

use crate::app::Ui;
use crate::sim::*;
use crate::update::*;

/// The time scenarios start at.
pub const T: u32 = 5000;

/// A SHA-256 whose first bytes are `a1 b2`: the code to type is `a1b2`.
pub const SHA: [u8; 32] = [
    0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6, 0x07, 0x18, 0x9a, 0x0b, 0x1c, 0x2d, 0x3e, 0x4f, 0x50, 0x61,
    0x72, 0x83, 0x94, 0xa5, 0xb6, 0xc7, 0xd8, 0xe9, 0xfa, 0x0b, 0x1c, 0x2d, 0x3e, 0x4f, 0x50, 0x61,
];

fn ver(s: &str) -> Version {
    let mut v = Version::new();
    for ch in s.chars() {
        let _ = v.push(ch);
    }
    v
}

fn label(s: &str) -> Label {
    let mut v = Label::new();
    for ch in s.chars() {
        let _ = v.push(ch);
    }
    v
}

/// A signed, newer image that arrived through the web page.
pub fn signed_image() -> PendingImage {
    PendingImage {
        version: ver("0.9.3"),
        trust: Trust::Signed,
        key_prefix: None,
        sha256: SHA,
        no_key: false,
        https_unverified: false,
        plain_http: false,
        downgrade_from: None,
        same_version: false,
        source: UpdateSource {
            via: Via::Web,
            label: label("192.168.1.23"),
        },
        custom: false,
        // A signed, newer image waits without a deadline.
        left_s: None,
    }
}

/// An unsigned image from the update URL.
pub fn unsigned_image() -> PendingImage {
    PendingImage {
        version: ver("0.9.3-dev"),
        trust: Trust::Unsigned,
        custom: true,
        source: UpdateSource {
            via: Via::Url,
            label: label("updates.example.org"),
        },
        left_s: Some(112),
        ..signed_image()
    }
}

/// The worst case for the layout: a foreign key, a downgrade, both warnings, a long version and
/// host, and a countdown.
pub fn tightest_image() -> PendingImage {
    PendingImage {
        version: ver("0.9.1-experimental-build-7"),
        trust: Trust::ForeignKey,
        key_prefix: Some([0x3f, 0xa9, 0xc1, 0xd2]),
        no_key: true,
        https_unverified: true,
        downgrade_from: Some(ver("0.9.2")),
        custom: true,
        source: UpdateSource {
            via: Via::Url,
            label: label("firmware-mirror.very-long-host-name.example.org"),
        },
        left_s: Some(112),
        ..signed_image()
    }
}

/// A booted UI over a node with the update flow in `state`.
pub fn node_with(state: UpdateState) -> FakeNode {
    let mut n = FakeNode::with_update();
    n.set_update(|v| v.state = state);
    n
}

/// A booted UI that has read the node, on Home.
pub fn home_ui(n: &mut FakeNode) -> Ui {
    let mut ui = booted(n);
    ui.sync(n, T);
    ui
}

/// Opens the update app from Home through the Apps list.
pub fn open_update(ui: &mut Ui, n: &mut FakeNode, now: u32) {
    key(ui, n, b'a', now);
    ball(ui, n, 0, 1, now);
    key(ui, n, 13, now);
}

/// A UI on the update page.
pub fn update_page(n: &mut FakeNode) -> Ui {
    let mut ui = home_ui(n);
    open_update(&mut ui, n, T);
    ui
}

/// Gives the sheet's input guard time to pass.
pub fn after_guard(ui: &mut Ui, n: &mut FakeNode) -> u32 {
    let t = T + 2000;
    ui.tick(n, t);
    t
}

fn receiving(via: Via, who: &str, got: u32, resumes: u8, resuming: bool) -> UpdateState {
    UpdateState::Receiving {
        source: UpdateSource {
            via,
            label: label(who),
        },
        got,
        total: 1_100_000,
        resumes,
        resuming,
    }
}

fn checked(version: &str, trust: Trust, cmp: VersionCmp) -> UpdateState {
    UpdateState::Checked {
        version: ver(version),
        trust,
        cmp,
        size: Some(1_153_434),
    }
}

/// Every update scenario.
pub fn scenarios(out: &mut Vec<(&'static str, Ui)>) {
    let t = T;
    // The Apps list with the update row, quiet and with a newer image found.
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'a', t);
    out.push(("fw-apps-list", ui));
    let mut n = node_with(checked("0.9.3", Trust::Signed, VersionCmp::Newer));
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'a', t);
    ball(&mut ui, &mut n, 0, 1, t);
    out.push(("fw-apps-list-new", ui));

    // The page in each state.
    let mut n = FakeNode::with_update();
    out.push(("fw-idle", update_page(&mut n)));
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("fw-idle-scrolled", ui));
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.wifi = WifiView::Station {
            ip: [192, 168, 1, 50],
        };
        v.web = Some(WebWindow {
            left_s: 581,
            url: Secret::from_str_lossy("http://192.168.1.50/u#K7QM-2XPA"),
        });
        v.ble_upload = BleUpload::Ready;
    });
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    out.push(("fw-idle-web-on", ui));
    // The Bluetooth row locked, and with the PIN still the default.
    for (name, b) in [
        ("fw-idle-ble-locked", BleUpload::Locked),
        ("fw-idle-ble-pin-default", BleUpload::PinDefault),
    ] {
        let mut n = FakeNode::with_update();
        n.set_update(|v| v.ble_upload = b);
        let mut ui = update_page(&mut n);
        for _ in 0..4 {
            ball(&mut ui, &mut n, 0, 1, t);
        }
        out.push((name, ui));
    }
    // The address's Show QR row focused, and the code it opens.
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    out.push(("fw-idle-web-qr-row", ui));
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-web-qr", ui));
    // The longest address there is.
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.wifi = WifiView::Station {
            ip: [255, 255, 255, 255],
        };
        v.web = Some(WebWindow {
            left_s: 581,
            url: Secret::from_str_lossy("http://255.255.255.255/u#WWWW-WWWW"),
        });
    });
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-web-qr-longest", ui));
    // The window closed itself after too many wrong codes: the page says why.
    let mut n = FakeNode::with_update();
    n.set_update(|v| v.web_closed = Some(WebClosed::WrongCodes));
    out.push(("fw-web-closed-wrong-codes", update_page(&mut n)));
    // It closes while the page is up: a toast says why.
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    n.set_update(|v| {
        v.web = None;
        v.web_closed = Some(WebClosed::WrongCodes);
    });
    ui.sync(&mut n, t + 10);
    out.push(("fw-web-closed-toast", ui));
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-idle-hotspot-unavailable", ui));
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.wifi = WifiView::Hotspot {
            ssid: heapless::String::try_from("EmberMesh-4F2A").unwrap_or_default(),
            key: Secret::from_str_lossy("k7m2-9qpd-x4tw"),
        };
    });
    let mut ui = update_page(&mut n);
    for _ in 0..2 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("fw-idle-hotspot-on", ui));
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.confirmed = false;
        v.confirm_left_s = Some(42);
        v.wifi = WifiView::Error(WifiErr::NotFound);
    });
    out.push(("fw-unconfirmed", update_page(&mut n)));
    let mut n = node_with(UpdateState::Checking);
    out.push(("fw-checking", update_page(&mut n)));
    let mut n = node_with(checked("0.9.3", Trust::Signed, VersionCmp::Newer));
    out.push(("fw-checked-newer", update_page(&mut n)));
    let mut n = node_with(checked("0.9.1", Trust::Signed, VersionCmp::Older));
    out.push(("fw-checked-older", update_page(&mut n)));
    let mut n = node_with(checked("0.9.1", Trust::Signed, VersionCmp::Older));
    let mut ui = update_page(&mut n);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-ask-older", ui));
    let mut n = node_with(checked("0.9.2", Trust::Signed, VersionCmp::Same));
    out.push(("fw-checked-same", update_page(&mut n)));
    let mut n = node_with(checked("0.9.2", Trust::Signed, VersionCmp::Same));
    let mut ui = update_page(&mut n);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-ask-same", ui));
    let mut n = node_with(checked("", Trust::Unsigned, VersionCmp::Unknown));
    out.push(("fw-checked-unknown", update_page(&mut n)));
    let mut n = node_with(receiving(
        Via::Url,
        "updates.example.org",
        680_000,
        0,
        false,
    ));
    out.push(("fw-receiving-url", update_page(&mut n)));
    let mut n = node_with(receiving(Via::Url, "updates.example.org", 680_000, 2, true));
    out.push(("fw-receiving-resuming", update_page(&mut n)));
    let mut n = node_with(receiving(Via::Web, "192.168.1.23", 330_000, 1, false));
    out.push(("fw-receiving-web", update_page(&mut n)));
    let mut n = node_with(UpdateState::Verifying);
    out.push(("fw-verifying", update_page(&mut n)));
    let mut n = node_with(UpdateState::Activated {
        version: ver("0.9.3"),
    });
    out.push(("fw-activated", update_page(&mut n)));
    let mut n = node_with(UpdateState::Activated {
        version: ver("0.9.3"),
    });
    let mut ui = update_page(&mut n);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-ask-restart", ui));
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-ask-discard-staged", ui));
    for (name, reason, status) in [
        ("fw-failed-http", FailReason::Http, Some(404)),
        ("fw-failed-hash", FailReason::Hash, None),
        ("fw-failed-no-wifi", FailReason::NoWifi, None),
    ] {
        let mut n = FakeNode::with_update();
        let mut ui = update_page(&mut n);
        n.set_update(|v| {
            v.state = UpdateState::Failed {
                reason,
                http_status: status,
            }
        });
        ui.sync(&mut n, t + 10);
        out.push((name, ui));
    }
    // The failure on another screen: a toast, no page.
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    n.set_update(|v| {
        v.state = UpdateState::Failed {
            reason: FailReason::Hash,
            http_status: None,
        }
    });
    ui.sync(&mut n, t + 10);
    out.push(("fw-toast-failed", ui));

    // The decision sheets.
    for (name, img) in [
        ("fw-sheet-signed", signed_image()),
        ("fw-sheet-unsigned", unsigned_image()),
        (
            "fw-sheet-foreign-key",
            PendingImage {
                trust: Trust::ForeignKey,
                key_prefix: Some([0x3f, 0xa9, 0xc1, 0xd2]),
                ..unsigned_image()
            },
        ),
        (
            "fw-sheet-downgrade",
            PendingImage {
                version: ver("0.9.1"),
                trust: Trust::Signed,
                downgrade_from: Some(ver("0.9.2")),
                custom: true,
                left_s: Some(112),
                ..signed_image()
            },
        ),
        // Both versions as long as they get: a candidate, and the one before it.
        (
            "fw-sheet-downgrade-candidate",
            PendingImage {
                version: ver("v1.19.0.1-rc.10"),
                trust: Trust::Signed,
                downgrade_from: Some(ver("EmberMesh v1.19.0.1-rc.11")),
                custom: true,
                left_s: Some(112),
                ..signed_image()
            },
        ),
        (
            "fw-sheet-same-version",
            PendingImage {
                version: ver("0.9.2"),
                trust: Trust::Signed,
                same_version: true,
                custom: true,
                left_s: Some(112),
                ..signed_image()
            },
        ),
        (
            "fw-sheet-no-key-https",
            PendingImage {
                no_key: true,
                https_unverified: true,
                ..unsigned_image()
            },
        ),
        (
            "fw-sheet-http",
            PendingImage {
                plain_http: true,
                ..unsigned_image()
            },
        ),
        ("fw-sheet-tightest", tightest_image()),
    ] {
        let mut n = node_with(UpdateState::AwaitDecision(img));
        let ui = home_ui(&mut n);
        out.push((name, ui));
    }
    // Typing the code: partway, right, wrong.
    for (name, code) in [
        ("fw-sheet-code-partial", "a1b"),
        ("fw-sheet-code-ok", "a1b2"),
        ("fw-sheet-code-wrong", "a1b3"),
    ] {
        let mut n = node_with(UpdateState::AwaitDecision(tightest_image()));
        let mut ui = home_ui(&mut n);
        let t2 = after_guard(&mut ui, &mut n);
        type_str(&mut ui, &mut n, code, t2);
        out.push((name, ui));
    }
    // The image arrives while the user types: the sheet waits, the bar says FW!.
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    type_str(&mut ui, &mut n, "On my way", t);
    n.set_update(|v| v.state = UpdateState::AwaitDecision(unsigned_image()));
    ui.sync(&mut n, t + 500);
    out.push(("fw-await-waits-for-typing", ui));

    // Progress elsewhere: the status bar, and the shade rows.
    let mut n = node_with(receiving(
        Via::Url,
        "updates.example.org",
        680_000,
        0,
        false,
    ));
    let mut ui = home_ui(&mut n);
    ui.sync(&mut n, t + 10);
    out.push(("fw-bar-receiving", ui));
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'q', t);
    out.push(("fw-shade-receiving", ui));
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'q', t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    out.push(("fw-shade-receiving-focus", ui));
    // The decision was refused once (the node was busy): the sheet is gone, the image waits,
    // and the shade row brings it back.
    let mut n = node_with(UpdateState::AwaitDecision(unsigned_image()));
    let mut ui = home_ui(&mut n);
    let t2 = after_guard(&mut ui, &mut n);
    n.update_error = Some(UpdateErr::Busy);
    ui.input(
        crate::input::InputEvent::Key(crate::input::Key::Other(0x1B)),
        &mut n,
        t2,
    );
    n.update_error = None;
    key(&mut ui, &mut n, b'q', t2 + 100);
    out.push(("fw-shade-confirm", ui));

    // The settings form.
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-form-empty", ui));
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.settings = UpdateSettings {
            ssid: heapless::String::try_from("Home-2G").unwrap_or_default(),
            pwd_saved: true,
            url: Secret::from_str_lossy("https://updates.example.org/embermesh/tdeck-latest.bin"),
            has_expected_sha: true,
        }
    });
    let mut ui = update_page(&mut n);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-form-saved", ui));
    // A password typed (shown as dots), a bad hash.
    let mut ui = update_page(&mut n);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    ball(&mut ui, &mut n, 0, 1, t);
    type_str(&mut ui, &mut n, "hunter22pw", t);
    // The Clear row goes while a password is typed: the URL and the hash follow.
    for _ in 0..2 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    type_str(&mut ui, &mut n, "a1b2c3zz", t);
    out.push(("fw-form-typed", ui));
    let mut ui = update_page(&mut n);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "x", t);
    key(&mut ui, &mut n, 0x1B, t);
    out.push(("fw-ask-discard-changes", ui));
    let mut ui = update_page(&mut n);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    for _ in 0..9 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("fw-form-bottom", ui));

    // System info with the link row.
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'a', t);
    key(&mut ui, &mut n, 13, t);
    out.push(("fw-sysinfo-link", ui));
}
