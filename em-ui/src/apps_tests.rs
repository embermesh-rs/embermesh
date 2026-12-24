//! Tests of the Apps section and the System info app: the list, navigation by keyboard,
//! trackball and touch, the read schedule, repainting, and the drawn page at 320 x 240.

use std::string::{String, ToString};
use std::vec::Vec;

use crate::app::{Screen, Section, Ui};
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::model::*;
use crate::screens::apps::{self, BuiltIn, Open};
use crate::screens::sysinfo::{self, REFRESH_MS, Row};
use crate::sim::*;
use crate::theme::{self, BACK_HIT, BG, CONTENT, FOCUS};

const T: u32 = 2000;
/// Well after the key lockout of the keys that set a test up.
const T0: u32 = 3000;

fn settled(n: &mut FakeNode) -> Ui {
    let mut ui = booted(n);
    let _ = ui.take_dirty();
    ui
}

/// A UI on the Apps list.
fn on_list(n: &mut FakeNode) -> Ui {
    let mut ui = settled(n);
    key(&mut ui, n, b'a', T);
    let _ = ui.take_dirty();
    ui
}

/// A UI on the open System info page, `T` ms into the run.
fn on_page(n: &mut FakeNode) -> Ui {
    let mut ui = on_list(n);
    key(&mut ui, n, 13, T);
    let _ = ui.take_dirty();
    ui
}

fn page(ui: &Ui) -> &sysinfo::State {
    match ui.apps.open.as_ref() {
        Some(Open::SystemInfo(st)) => st,
        _ => panic!("the System info page is not open"),
    }
}

fn row_text(ui: &Ui, label: &str) -> Option<String> {
    page(ui).rows.iter().find_map(|r| match r {
        Row::Line {
            label: l, value, ..
        } if *l == label => Some(value.to_string()),
        _ => None,
    })
}

fn pixel(ui: &Ui, x: u16, y: u16) -> embedded_graphics_core::pixelcolor::Rgb565 {
    let mut buf = std::vec![0u8; 320 * 240 * 2];
    let mut c = crate::Canvas::new(Rect::SCREEN, &mut buf);
    ui.draw(&mut c);
    c.pixel(x, y)
}

// ---- the list ------------------------------------------------------------------------------------

#[test]
fn the_list_shows_system_info_only_when_the_node_offers_it() {
    let mut n = FakeNode::sample();
    let ui = on_list(&mut n);
    assert_eq!(ui.apps.offered, [BuiltIn::SystemInfo]);
    assert_eq!(ui.section(), Some(Section::Apps));
    // The row is drawn: the focused row's accent bar is at its left edge.
    let r = apps::row_rect(0);
    assert_eq!(
        pixel(&ui, 0, r.y + 5),
        theme::APPS,
        "a focused row has the accent bar"
    );

    // A node with none: no row, and a sentence instead.
    let mut none = FakeNode::empty();
    assert!(none.system.is_none());
    let ui = on_list(&mut none);
    assert!(ui.apps.offered.is_empty());
    assert_eq!(pixel(&ui, 0, r.y + 5), BG, "no row");
    // Enter and a click on the empty list do nothing.
    let mut ui = ui;
    key(&mut ui, &mut none, 13, T);
    ui.input(InputEvent::Click, &mut none, T + 10);
    assert!(ui.apps.open.is_none());
    assert_eq!(ui.section(), Some(Section::Apps));
}

#[test]
fn the_list_follows_the_node_when_the_section_is_opened_again() {
    let mut n = FakeNode::sample();
    let mut ui = on_list(&mut n);
    assert_eq!(ui.apps.offered.len(), 1);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.screen(), Screen::Home);
    n.system = None;
    key(&mut ui, &mut n, b'a', T);
    assert!(ui.apps.offered.is_empty(), "asked again on opening");
    // And back.
    key(&mut ui, &mut n, 8, T);
    n.system = Some(sample_system());
    key(&mut ui, &mut n, b'a', T);
    assert_eq!(ui.apps.offered, [BuiltIn::SystemInfo]);
}

#[test]
fn the_list_is_not_read_again_by_a_draw_or_a_tick() {
    let mut n = FakeNode::sample();
    let mut ui = on_list(&mut n);
    let before = n.system_reads.get();
    for t in [T + 100, T + 6_000, T + 12_000] {
        ui.tick(&mut n, t);
    }
    let _ = render_full(&ui);
    assert_eq!(n.system_reads.get(), before);
}

// ---- navigation ----------------------------------------------------------------------------------

#[test]
fn keys_open_the_app_and_back_out_one_step_at_a_time() {
    let mut n = FakeNode::sample();
    let mut ui = on_list(&mut n);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(
        ui.apps.open.as_ref().map(Open::id),
        Some(BuiltIn::SystemInfo)
    );
    key(&mut ui, &mut n, 8, T);
    assert!(ui.apps.open.is_none());
    assert_eq!(ui.section(), Some(Section::Apps), "the list, not Home");
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.screen(), Screen::Home);
    // The trackball: right opens, left goes back, left again goes Home.
    key(&mut ui, &mut n, b'a', T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert!(ui.apps.open.is_some());
    ball(&mut ui, &mut n, -1, 0, T);
    assert!(ui.apps.open.is_none());
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.screen(), Screen::Home);
    // A click opens it.
    key(&mut ui, &mut n, b'a', T);
    ui.input(InputEvent::Click, &mut n, T);
    assert!(ui.apps.open.is_some());
    // Going Home from inside (the header's back target) forgets the app.
    tap(&mut ui, &mut n, 20, 30, T0 + 1_000);
    assert!(ui.apps.open.is_none());
    tap(&mut ui, &mut n, 20, 30, T0 + 2_000);
    assert_eq!(ui.screen(), Screen::Home);
    key(&mut ui, &mut n, b'a', T0 + 3_000);
    assert!(ui.apps.open.is_none(), "the section opens on its list");
}

#[test]
fn up_and_down_on_the_list_stay_on_the_only_row() {
    let mut n = FakeNode::sample();
    let mut ui = on_list(&mut n);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, -1, T);
    assert_eq!(ui.apps.sel, 0);
    assert!(ui.take_dirty().is_empty(), "nothing moved");
}

#[test]
fn opening_the_page_redraws_and_leaving_it_restores_the_list() {
    let mut n = FakeNode::sample();
    let mut ui = on_list(&mut n);
    // Open: the header title, the back target and the hint change.
    let list = render_full(&ui);
    key(&mut ui, &mut n, 13, T);
    let open = render_full(&ui);
    assert_ne!(list, open);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(
        render_full(&ui),
        list,
        "back to the list is the same picture"
    );
}

// ---- the read schedule ---------------------------------------------------------------------------

#[test]
fn the_page_reads_once_on_open_then_every_five_seconds() {
    let mut n = FakeNode::sample();
    let mut ui = on_list(&mut n);
    let base = n.system_reads.get();
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.system_reads.get(), base + 1, "read on open");
    assert!(!page(&ui).rows.is_empty(), "the first frame has data");
    assert_eq!(
        ui.next_deadline().map(|d| d.wrapping_sub(T)),
        Some(REFRESH_MS)
    );
    // Nothing before the period, a read at it, and the next a period later.
    ui.tick(&mut n, T + REFRESH_MS - 1);
    assert_eq!(n.system_reads.get(), base + 1);
    ui.tick(&mut n, T + REFRESH_MS);
    assert_eq!(n.system_reads.get(), base + 2);
    ui.tick(&mut n, T + REFRESH_MS + 4_999);
    assert_eq!(n.system_reads.get(), base + 2);
    ui.tick(&mut n, T + 2 * REFRESH_MS);
    assert_eq!(n.system_reads.get(), base + 3);
    // Status changes (one a second on the real node) do not read it.
    for k in 1..4 {
        n.status.uptime_s += 1;
        n.touch_status();
        ui.sync(&mut n, T + 2 * REFRESH_MS + k * 1000);
    }
    assert_eq!(n.system_reads.get(), base + 3);
    // Drawing never reads.
    let _ = render_full(&ui);
    assert_eq!(n.system_reads.get(), base + 3);
}

#[test]
fn enter_reads_the_node_again_now() {
    let mut n = FakeNode::sample();
    let mut ui = on_page(&mut n);
    let base = n.system_reads.get();
    n.system.as_mut().unwrap().heap_internal = Some(HeapUse {
        size: 147_456,
        used: 100_000,
    });
    key(&mut ui, &mut n, 13, T + 1000);
    assert_eq!(n.system_reads.get(), base + 1);
    let used = page(&ui).rows.iter().find_map(|r| match r {
        Row::Bar {
            label: "Internal heap",
            heap,
        } => Some(heap.used),
        _ => None,
    });
    assert_eq!(used, Some(100_000));
    ui.input(InputEvent::Click, &mut n, T + 2000);
    assert_eq!(n.system_reads.get(), base + 2);
}

#[test]
fn no_deadline_and_no_read_when_the_page_is_not_on_screen() {
    let mut n = FakeNode::sample();
    // On the list the page has no deadline: only the screen timeout.
    let mut ui = on_list(&mut n);
    let timeout = ui.next_deadline().expect("the screen timeout");
    assert!(timeout.wrapping_sub(T) > REFRESH_MS);
    // On the page the refresh comes first.
    key(&mut ui, &mut n, 13, T);
    assert_eq!(ui.next_deadline(), Some(T + REFRESH_MS));
    // Back to the list: the timeout again.
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.next_deadline(), Some(timeout));

    // Screen off: no refresh while it is dark.
    let mut ui = on_page(&mut n);
    let dark = T + 70_000;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on());
    let reads = n.system_reads.get();
    ui.tick(&mut n, dark + 30_000);
    assert_eq!(n.system_reads.get(), reads, "no read while dark");
    assert_eq!(ui.next_deadline(), None, "nothing to wake for");
    // Waking reads again at once (the picture is old).
    key(&mut ui, &mut n, b'x', dark + 40_000);
    assert!(ui.screen_on());
    assert_eq!(n.system_reads.get(), reads + 1);
}

#[test]
fn a_chat_over_the_page_pauses_the_reads() {
    let mut n = FakeNode::sample();
    let mut ui = on_page(&mut n);
    let base = n.system_reads.get();
    let conv = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
    n.arrive(conv, "Amelie", "hi", SAMPLE_NOW);
    ui.sync(&mut n, T + 100);
    // A toast opens the chat on Enter.
    if ui.toast_open() {
        key(&mut ui, &mut n, 13, T + 200);
    }
    assert!(ui.open_conversation().is_some());
    ui.tick(&mut n, T + 3 * REFRESH_MS);
    assert_eq!(n.system_reads.get(), base, "covered by the chat");
    // Closing the chat brings the page back, read at the next event.
    key(&mut ui, &mut n, 8, T + 3 * REFRESH_MS + 100);
    assert!(ui.open_conversation().is_none());
    ui.tick(&mut n, T + 3 * REFRESH_MS + 200);
    assert_eq!(n.system_reads.get(), base + 1);
}

#[test]
fn a_node_that_stops_offering_the_app_sends_the_user_back_to_the_list() {
    let mut n = FakeNode::sample();
    let mut ui = on_page(&mut n);
    n.system = None;
    ui.tick(&mut n, T + REFRESH_MS);
    assert!(ui.apps.open.is_none());
    assert_eq!(ui.section(), Some(Section::Apps));
    assert!(ui.apps.probe || ui.apps.offered.is_empty());
    // The list catches up at the next event, and the app is not reopened by itself.
    ball(&mut ui, &mut n, 0, 1, T + REFRESH_MS + 10);
    assert!(ui.apps.offered.is_empty());
    assert!(ui.apps.open.is_none());
}

// ---- what the page shows -------------------------------------------------------------------------

#[test]
fn the_page_shows_the_nodes_numbers() {
    let mut n = FakeNode::sample();
    n.status.uptime_s = 7_500;
    n.touch_status();
    let ui = on_page(&mut n);
    assert_eq!(row_text(&ui, "Version").as_deref(), Some("v1.19.0.1"));
    assert_eq!(
        row_text(&ui, "Build").as_deref(),
        Some("tdeck-ui 2026-12-08")
    );
    assert_eq!(row_text(&ui, "Running slot").as_deref(), Some("ota_0"));
    assert_eq!(
        row_text(&ui, "Image").as_deref(),
        Some("1.37 MiB of 3.00 MiB (45%)")
    );
    assert_eq!(row_text(&ui, "Static, no heap").as_deref(), Some("147 KiB"));
    assert_eq!(
        row_text(&ui, "Stack free").as_deref(),
        Some("88.0 KiB of 145 KiB at worst")
    );
    assert_eq!(row_text(&ui, "Last reset").as_deref(), Some("Power on"));
    assert_eq!(row_text(&ui, "SD card").as_deref(), Some("No card"));
    // The uptime is the status's, aged by the time since it was read.
    assert!(
        row_text(&ui, "Uptime").is_some_and(|u| u.starts_with("2h 05m")),
        "{:?}",
        row_text(&ui, "Uptime")
    );
}

#[test]
fn the_card_row_reads_the_card_when_the_page_reads() {
    let mut n = FakeNode::with_card();
    n.system = Some(sample_system());
    let mut ui = on_page(&mut n);
    let used = row_text(&ui, "SD card").expect("card row");
    assert!(used.contains("used"), "{used}");
    // The card changes: the page keeps its reading until its next one.
    n.set_storage(|s| s.state = StorageState::Lost);
    ui.sync(&mut n, T + 100);
    assert_eq!(row_text(&ui, "SD card"), Some(used));
    ui.tick(&mut n, T + REFRESH_MS);
    assert_eq!(row_text(&ui, "SD card").as_deref(), Some("Card lost"));
}

#[test]
fn a_refresh_repaints_only_the_rows_that_changed() {
    let mut n = FakeNode::sample();
    let mut ui = on_page(&mut n);
    // Only the internal heap and (through the clock) the uptime change.
    n.system.as_mut().unwrap().heap_internal = Some(HeapUse {
        size: 147_456,
        used: 70_000,
    });
    ui.tick(&mut n, T + REFRESH_MS);
    let d = ui.take_dirty();
    assert!(!d.is_empty());
    let st = page(&ui);
    let allowed: Vec<Rect> = sysinfo::layout(&st.rows, st.top, sysinfo::AREA)
        .into_iter()
        .filter(|&(i, _)| {
            matches!(
                &st.rows[i],
                Row::Bar {
                    label: "Internal heap",
                    ..
                } | Row::Line {
                    label: "Uptime",
                    ..
                }
            )
        })
        .map(|(_, r)| r)
        .collect();
    for r in d.rects() {
        assert!(
            allowed.iter().any(|a| r.union(a) == *a),
            "{r:?} is outside the changed rows {allowed:?}"
        );
    }
    // A refresh that reads the same numbers (and the same uptime) repaints nothing.
    let mut same = FakeNode::sample();
    let mut ui2 = on_page(&mut same);
    ui2.tick(&mut same, T + REFRESH_MS);
    // The uptime row ages with the clock, nothing else may be dirty.
    let d2 = ui2.take_dirty();
    let st2 = page(&ui2);
    let uptime_row: Vec<Rect> = sysinfo::layout(&st2.rows, st2.top, sysinfo::AREA)
        .into_iter()
        .filter(|&(i, _)| {
            matches!(
                &st2.rows[i],
                Row::Line {
                    label: "Uptime",
                    ..
                }
            )
        })
        .map(|(_, r)| r)
        .collect();
    for r in d2.rects() {
        assert!(uptime_row.iter().any(|a| r.union(a) == *a), "{r:?}");
    }
}

// ---- scrolling -----------------------------------------------------------------------------------

#[test]
fn the_trackball_and_space_scroll_the_page() {
    let mut n = FakeNode::sample();
    let mut ui = on_page(&mut n);
    assert_eq!(page(&ui).top, 0);
    ball(&mut ui, &mut n, 0, -1, T);
    assert_eq!(page(&ui).top, 0, "no scrolling above the first row");
    assert!(ui.take_dirty().is_empty());
    ball(&mut ui, &mut n, 0, 1, T);
    assert_eq!(page(&ui).top, 1);
    assert!(!ui.take_dirty().is_empty());
    key(&mut ui, &mut n, b' ', T);
    let after_page = page(&ui).top;
    assert!(after_page > 1);
    for _ in 0..40 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    let max = sysinfo::max_top(&page(&ui).rows, sysinfo::AREA);
    assert_eq!(page(&ui).top, max);
    let _ = ui.take_dirty();
    ball(&mut ui, &mut n, 0, 1, T);
    assert!(ui.take_dirty().is_empty(), "the end of the page is quiet");
    // A refresh keeps the place.
    ui.tick(&mut n, T + REFRESH_MS);
    assert_eq!(page(&ui).top, max);
}

#[test]
fn a_drag_scrolls_the_page_and_a_tap_on_it_does_nothing() {
    let mut n = FakeNode::sample();
    let mut ui = on_page(&mut n);
    // A finger moving up 3 rows pulls the content up 3 rows.
    drag(&mut ui, &mut n, (160, 180), (160, 120), T0, 200);
    assert_eq!(page(&ui).top, 3);
    // And down again.
    drag(&mut ui, &mut n, (160, 100), (160, 160), T0 + 2_000, 200);
    assert_eq!(page(&ui).top, 0);
    let _ = ui.take_dirty();
    tap(&mut ui, &mut n, 200, 100, T0 + 4_000);
    assert!(ui.take_dirty().is_empty());
    assert!(ui.apps.open.is_some());
}

#[test]
fn touch_opens_the_app_and_the_back_target_leaves_it() {
    let mut n = FakeNode::sample();
    let mut ui = on_list(&mut n);
    // A tap below the only row does nothing.
    tap(&mut ui, &mut n, 160, 150, T0);
    assert!(ui.apps.open.is_none());
    assert!(ui.take_dirty().is_empty());
    let r = apps::row_rect(0);
    tap(&mut ui, &mut n, 160, r.y + r.h / 2, T0 + 1_000);
    assert!(ui.apps.open.is_some());
    assert!(page(&ui).at_ms.is_some(), "read on open by touch too");
    tap(
        &mut ui,
        &mut n,
        BACK_HIT.x + 20,
        BACK_HIT.y + 10,
        T0 + 2_000,
    );
    assert!(ui.apps.open.is_none());
    assert_eq!(ui.section(), Some(Section::Apps));
}

#[test]
fn other_keys_are_ignored_on_the_page() {
    let mut n = FakeNode::sample();
    let mut ui = on_page(&mut n);
    for ev in [
        InputEvent::Key(Key::Char(b'x')),
        InputEvent::Key(Key::Char(b'c')),
        InputEvent::Ball { dx: 1, dy: 0 },
        InputEvent::Key(Key::Other(0x09)),
    ] {
        ui.input(ev, &mut n, T + 10);
        assert_eq!(ui.section(), Some(Section::Apps));
        assert!(ui.apps.open.is_some());
    }
}

// ---- the drawn page ------------------------------------------------------------------------------

/// Every pixel of the content band between the values' right edge and the scrollbar is the
/// background: nothing runs past its column.
fn assert_no_overflow(ui: &Ui, name: &str) {
    let px = render_full(ui);
    let at = |x: usize, y: usize| {
        let i = (y * 320 + x) * 2;
        u16::from_be_bytes([px[i], px[i + 1]])
    };
    // The renderer's own background word, from the left margin, where no row paints.
    let corner = at(2, 100);
    for y in CONTENT.y as usize..CONTENT.bottom() as usize {
        for x in 313..317 {
            assert_eq!(
                at(x, y),
                corner,
                "{name}: pixel at {x},{y} past the text column"
            );
        }
    }
}

#[test]
fn every_position_of_every_page_fits_the_screen() {
    let tight = {
        let mut t = FakeNode::sample();
        t.system = Some(SystemInfo {
            reset_reason: heapless::String::try_from(
                "Panic: a very long reason that cannot possibly fit on one line of this screen",
            )
            .unwrap(),
            ..sample_system()
        });
        t
    };
    let mut nodes = [FakeNode::sample(), tight];
    for (k, n) in nodes.iter_mut().enumerate() {
        let mut ui = on_page(n);
        let max = sysinfo::max_top(&page(&ui).rows, sysinfo::AREA);
        for top in 0..=max {
            assert_no_overflow(&ui, &std::format!("node {k} top {top}"));
            for &(_, r) in &sysinfo::layout(&page(&ui).rows, page(&ui).top, sysinfo::AREA) {
                assert!(r.bottom() <= CONTENT.bottom() && r.right() <= 317, "{r:?}");
            }
            ball(&mut ui, n, 0, 1, T);
        }
    }
}

#[test]
fn a_heap_bar_is_filled_in_proportion() {
    let mut n = FakeNode::sample();
    let ui = on_page(&mut n);
    let st = page(&ui);
    let (i, r) = sysinfo::layout(&st.rows, 0, sysinfo::AREA)
        .into_iter()
        .find(|&(i, _)| {
            matches!(
                &st.rows[i],
                Row::Bar {
                    label: "Internal heap",
                    ..
                }
            )
        })
        .expect("the internal heap is on the first screen of the sample");
    let Row::Bar { heap, .. } = &st.rows[i] else {
        unreachable!()
    };
    let w = sysinfo::filled(264, *heap);
    assert_eq!(w, 110, "61440 of 147456 over 264 px");
    let y = r.y + 22 + 3;
    assert_eq!(pixel(&ui, 8 + w - 1, y), theme::INFO);
    assert_eq!(pixel(&ui, 8 + w, y), FOCUS);
    assert_eq!(pixel(&ui, 8 + 263, y), FOCUS);
    assert_eq!(pixel(&ui, 7, y), BG);
}

#[test]
fn a_nearly_full_heap_turns_the_bar_red() {
    let mut n = FakeNode::sample();
    n.system.as_mut().unwrap().heap_internal = Some(HeapUse {
        size: 100_000,
        used: 99_000,
    });
    let ui = on_page(&mut n);
    let st = page(&ui);
    let (_, r) = sysinfo::layout(&st.rows, 0, sysinfo::AREA)
        .into_iter()
        .find(|&(i, _)| {
            matches!(
                &st.rows[i],
                Row::Bar {
                    label: "Internal heap",
                    ..
                }
            )
        })
        .expect("on the first screen");
    assert_eq!(pixel(&ui, 20, r.y + 25), theme::ERROR);
}

#[test]
fn the_page_has_the_expected_number_of_screens() {
    let mut n = FakeNode::sample();
    let ui = on_page(&mut n);
    let st = page(&ui);
    let max = sysinfo::max_top(&st.rows, sysinfo::AREA);
    assert!(max >= 1 && max < st.rows.len());
    let shown = sysinfo::layout(&st.rows, 0, sysinfo::AREA).len();
    assert!(shown >= 5, "{shown} rows on the first screen");
}
