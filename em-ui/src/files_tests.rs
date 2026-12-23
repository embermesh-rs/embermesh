//! Tests of the Files page behind Storage > "Browse files": what it asks of the node, what it
//! shows for each answer, how it moves between folders and what it never does.

use std::string::String;
use std::vec;
use std::vec::Vec;

use crate::app::Ui;
use crate::input::TouchPhase;
use crate::model::*;
use crate::screens::files::{self, Body, MAX_DEPTH, MAX_ROWS};
use crate::sim::sample_ids::*;
use crate::sim::*;

const ESC: u8 = 0x1B;
const BKSP: u8 = 8;
const ENTER: u8 = 13;

fn list(f: FolderId) -> StorageCommand {
    StorageCommand::ListFolder(f)
}

fn id(n: u32) -> FolderId {
    FolderId(Some(n))
}

fn page(ui: &Ui) -> &files::Files {
    ui.files.as_ref().expect("the Files page is open")
}

fn names(ui: &Ui) -> Vec<String> {
    page(ui)
        .entries()
        .iter()
        .map(|r| String::from(r.name.as_str()))
        .collect()
}

fn toast_text(ui: &Ui) -> String {
    ui.toast
        .as_ref()
        .map(|t| std::format!("{} {}", t.title, t.text))
        .unwrap_or_default()
}

/// Moves the focus to the entry called `name`.
fn focus(ui: &mut Ui, n: &mut FakeNode, name: &str, now: u32) {
    let at = names(ui).iter().position(|s| s == name).expect("entry");
    let sel = page(ui).sel;
    for k in 0..at.abs_diff(sel) {
        ball(ui, n, 0, if at > sel { 1 } else { -1 }, now + k as u32);
    }
    assert_eq!(page(ui).sel, at);
}

#[test]
fn browse_files_opens_the_root_and_asks_for_it() {
    let (n, ui) = files_page();
    assert_eq!(n.storage_cmds, [list(FolderId(None))]);
    let f = page(&ui);
    assert!(f.at_root());
    assert_eq!(f.title(), "SD card");
    assert_eq!(f.back_label(), "Storage");
    assert_eq!(f.position().as_str(), "1/10");
    // Folders first, then files, as the node sorted them; hidden ones are listed too.
    assert_eq!(
        names(&ui),
        [
            "APPS",
            "BAD",
            "EMBER",
            "EMPTY",
            "MANY",
            "SYSTEM~1",
            "BIG.BIN",
            "DESKTOP.INI",
            "NOTES.TXT",
            "README.MD"
        ]
    );
    // Opening the page does not ask the node for anything else, ever.
    assert_eq!(n.storage_cmds.len(), 1);
}

#[test]
fn a_folder_opens_a_file_does_nothing_and_back_goes_up() {
    let (mut n, mut ui) = files_page();
    focus(&mut ui, &mut n, "APPS", 2400);
    key(&mut ui, &mut n, ENTER, 2500);
    ui.sync(&mut n, 2510);
    assert_eq!(n.storage_cmds.last(), Some(&list(id(APPS))));
    assert_eq!(page(&ui).title(), "APPS");
    assert_eq!(page(&ui).back_label(), "SD card");
    assert_eq!(names(&ui), ["NOTES"]);
    key(&mut ui, &mut n, ENTER, 2600);
    ui.sync(&mut n, 2610);
    assert_eq!(page(&ui).title(), "NOTES");
    assert_eq!(page(&ui).back_label(), "APPS");
    assert_eq!(names(&ui), ["ICON.BMP", "INFO.TXT", "MAIN.LUA"]);
    // A file: Enter does nothing and asks for nothing.
    let sent = n.storage_cmds.len();
    key(&mut ui, &mut n, ENTER, 2700);
    ui.sync(&mut n, 2710);
    assert_eq!(n.storage_cmds.len(), sent);
    assert_eq!(page(&ui).title(), "NOTES");
    // Back, back, and the focus is on the folder just left each time.
    key(&mut ui, &mut n, BKSP, 2800);
    ui.sync(&mut n, 2810);
    assert_eq!(page(&ui).title(), "APPS");
    assert_eq!(page(&ui).selected().map(|r| r.name.as_str()), Some("NOTES"));
    key(&mut ui, &mut n, BKSP, 2900);
    ui.sync(&mut n, 2910);
    assert!(page(&ui).at_root());
    assert_eq!(page(&ui).selected().map(|r| r.name.as_str()), Some("APPS"));
    // From the root, back leaves the page for Storage.
    key(&mut ui, &mut n, BKSP, 3000);
    assert!(ui.files.is_none());
    assert!(ui.storage_open());
    // Nothing but folder lists was asked for.
    assert!(
        n.storage_cmds
            .iter()
            .all(|c| matches!(c, StorageCommand::ListFolder(_)))
    );
}

#[test]
fn esc_and_the_trackball_go_back_one_folder_at_a_time() {
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 0, 2400);
    assert_eq!(page(&ui).title(), "APPS");
    key(&mut ui, &mut n, ESC, 2600);
    ui.sync(&mut n, 2610);
    assert!(page(&ui).at_root());
    files_enter(&mut ui, &mut n, 0, 2800);
    ball(&mut ui, &mut n, -1, 0, 3000);
    ui.sync(&mut n, 3010);
    assert!(page(&ui).at_root());
    key(&mut ui, &mut n, ESC, 3200);
    assert!(ui.files.is_none() && ui.storage_open());
}

#[test]
fn rows_say_folder_size_and_hidden() {
    let (_n, ui) = files_page();
    let rows = page(&ui).entries();
    let said: Vec<_> = rows.iter().map(files::detail).collect();
    assert_eq!(said[0].as_str(), "Folder");
    assert_eq!(said[5].as_str(), "hidden, Folder");
    assert_eq!(said[6].as_str(), "3.43 MiB");
    assert_eq!(said[7].as_str(), "hidden, 62 B");
    assert_eq!(said[9].as_str(), "512 B");
}

#[test]
fn an_empty_folder_says_so() {
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 3, 2400);
    assert_eq!(page(&ui).title(), "EMPTY");
    assert!(page(&ui).entries().is_empty());
    assert!(matches!(page(&ui).body(), Body::Rows(r) if r.rows.is_empty() && !r.more));
    assert_eq!(page(&ui).position().as_str(), "");
    render_full(&ui);
    // Enter on nothing does nothing.
    let sent = n.storage_cmds.len();
    key(&mut ui, &mut n, ENTER, 2700);
    assert_eq!(n.storage_cmds.len(), sent);
}

#[test]
fn a_damaged_folder_says_so_and_the_page_stays_usable() {
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 1, 2400);
    assert_eq!(page(&ui).body(), &Body::Failed(FolderError::Damaged));
    assert!(ui.storage_open() && ui.files.is_some());
    render_full(&ui);
    key(&mut ui, &mut n, BKSP, 2700);
    ui.sync(&mut n, 2710);
    assert!(page(&ui).at_root());
    assert_eq!(page(&ui).selected().map(|r| r.name.as_str()), Some("BAD"));
}

#[test]
fn a_card_that_did_not_answer_is_said_in_its_own_words() {
    let (mut n, mut ui) = files_page();
    n.folders.push((id(APPS), Err(FolderError::Card)));
    // The first entry for APPS is the sample's; the new one comes later, so take it first.
    n.folders.retain(|(f, _)| *f != id(APPS));
    n.folders.push((id(APPS), Err(FolderError::Card)));
    files_enter(&mut ui, &mut n, 0, 2400);
    assert_eq!(page(&ui).body(), &Body::Failed(FolderError::Card));
    render_full(&ui);
}

#[test]
fn reading_shows_until_the_list_comes() {
    let (mut n, mut ui) = files_page();
    n.folder_hold = true;
    files_enter(&mut ui, &mut n, 0, 2400);
    assert_eq!(page(&ui).body(), &Body::Reading);
    assert!(page(&ui).entries().is_empty());
    render_full(&ui);
    // Keys on the empty page do nothing harmful.
    ball(&mut ui, &mut n, 0, 1, 2700);
    key(&mut ui, &mut n, ENTER, 2800);
    assert_eq!(page(&ui).body(), &Body::Reading);
    n.release_folder();
    ui.sync(&mut n, 2900);
    assert_eq!(names(&ui), ["NOTES"]);
}

#[test]
fn a_list_for_another_folder_is_dropped() {
    let (mut n, mut ui) = files_page();
    n.folder_hold = true;
    files_enter(&mut ui, &mut n, 0, 2400);
    // The user goes back before the answer comes; then an answer for APPS arrives late.
    key(&mut ui, &mut n, BKSP, 2700);
    ui.sync(&mut n, 2710);
    let late = FolderList {
        folder: id(APPS),
        result: Ok(FolderRows {
            rows: vec![file_row("LATE.TXT", 1, false)],
            more: false,
        }),
    };
    n.folder_out = Some(late);
    n.set_storage(|_| {});
    ui.sync(&mut n, 2800);
    // Still reading the root (held), not showing APPS' entries.
    assert!(page(&ui).at_root());
    assert_eq!(page(&ui).body(), &Body::Reading);
    n.release_folder();
    ui.sync(&mut n, 2900);
    assert_eq!(names(&ui).len(), 10);
}

#[test]
fn more_than_200_shows_the_first_200_and_says_so() {
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 4, 2400);
    let f = page(&ui);
    assert_eq!(f.entries().len(), 200);
    assert!(f.more());
    assert_eq!(f.lines(), 201);
    assert_eq!(f.position().as_str(), "1/200+");
    // At the last entry the note under it is on the page.
    for _ in 0..250 {
        ball(&mut ui, &mut n, 0, 1, 2600);
    }
    let f = page(&ui);
    assert_eq!((f.sel, f.top), (199, 196));
    render_full(&ui);
    // A node that sends more than it should is cut to the same.
    let many: Vec<FileRow> = (0..300)
        .map(|i| file_row(&std::format!("F{i}"), i, false))
        .collect();
    let mut f = files::Files::new();
    f.accept(FolderList {
        folder: FolderId(None),
        result: Ok(FolderRows {
            rows: many,
            more: false,
        }),
    });
    assert_eq!(f.entries().len(), MAX_ROWS);
    assert!(f.more());
}

#[test]
fn names_from_the_card_are_drawn_as_printable_ascii_only() {
    assert_eq!(files::clean_name("OK 1.TXT").as_str(), "OK 1.TXT");
    assert_eq!(files::clean_name("A\u{7}B\u{1b}[C").as_str(), "A?B?[C");
    assert_eq!(files::clean_name("\u{e9}\u{202e}X\u{7f}").as_str(), "??X?");
    assert_eq!(files::clean_name("\n\r\t\0").as_str(), "????");
    // Whatever the node hands over is cleaned when the page takes it.
    let (mut n, mut ui) = files_page();
    n.folders = vec![(
        FolderId(None),
        Ok(FolderRows {
            rows: vec![
                folder_row("A\u{202e}\u{1b}[2J", 20, false),
                file_row("\u{e9}\u{7}.TXT", 1, true),
            ],
            more: false,
        }),
    )];
    key(&mut ui, &mut n, BKSP, 2400);
    key(&mut ui, &mut n, ENTER, 2700);
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, 1, 2800);
    }
    key(&mut ui, &mut n, ENTER, 3200);
    ui.sync(&mut n, 3210);
    assert_eq!(names(&ui), ["A??[2J", "??.TXT"]);
    render_full(&ui);
}

#[test]
fn nesting_stops_at_eight_levels() {
    let (mut n, mut ui) = files_page();
    // A chain of folders, each holding the next.
    n.folders = (0..=MAX_DEPTH as u32 + 1)
        .map(|i| {
            let f = if i == 0 { FolderId(None) } else { id(100 + i) };
            let next = folder_row("DEEP", 101 + i, false);
            (
                f,
                Ok(FolderRows {
                    rows: vec![next],
                    more: false,
                }),
            )
        })
        .collect();
    key(&mut ui, &mut n, BKSP, 2400);
    key(&mut ui, &mut n, ENTER, 2700);
    ui.sync(&mut n, 2710);
    for k in 0..MAX_DEPTH {
        key(&mut ui, &mut n, ENTER, 3000 + k as u32 * 300);
        ui.sync(&mut n, 3010 + k as u32 * 300);
    }
    let sent = n.storage_cmds.len();
    // The eighth level is open; the ninth is refused with a word, and nothing is asked.
    key(&mut ui, &mut n, ENTER, 6000);
    ui.sync(&mut n, 6010);
    assert!(
        toast_text(&ui).contains(files::TOO_DEEP),
        "{}",
        toast_text(&ui)
    );
    assert_eq!(n.storage_cmds.len(), sent);
    assert_eq!(page(&ui).title(), "DEEP");
    assert!(!page(&ui).entries().is_empty());
}

#[test]
fn a_refused_request_opens_nothing_and_says_why() {
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |_| {});
    n.folders = sample_folders();
    n.storage_error = Some(StorageError::Busy);
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, 1, 2400);
    }
    key(&mut ui, &mut n, ENTER, 2700);
    assert!(ui.files.is_none());
    assert!(toast_text(&ui).contains("Busy"), "{}", toast_text(&ui));
    n.storage_error = Some(StorageError::Unavailable);
    key(&mut ui, &mut n, ENTER, 3200);
    assert!(ui.files.is_none());
}

#[test]
fn the_page_closes_when_the_card_is_not_ready_any_more() {
    for state in [
        StorageState::Lost,
        StorageState::NoCard,
        StorageState::NotWritable,
        StorageState::Working {
            what: StorageJob::Backup,
            pct: 1,
        },
    ] {
        let (mut n, mut ui) = files_page();
        files_enter(&mut ui, &mut n, 0, 2400);
        assert!(ui.files.is_some());
        n.set_storage(|s| s.state = state);
        ui.sync(&mut n, 2800);
        assert!(ui.files.is_none(), "{state:?}");
        assert!(ui.storage_open(), "the Storage screen says why");
        render_full(&ui);
    }
}

#[test]
fn leaving_storage_by_any_way_closes_the_page() {
    let (_n, mut ui) = files_page();
    ui.open_section(crate::app::Section::Storage);
    assert!(
        ui.files.is_none(),
        "opened again from outside: the root, not the folder"
    );
    // Opened again later, it starts at the root.
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 0, 2400);
    tap(&mut ui, &mut n, 30, 30, 3000);
    assert!(page(&ui).at_root(), "the back arrow goes up one folder");
    tap(&mut ui, &mut n, 30, 30, 4000);
    assert!(ui.files.is_none() && ui.storage_open());
    tap(&mut ui, &mut n, 30, 30, 5000);
    assert!(!ui.storage_open());
}

#[test]
fn touch_opens_a_folder_scrolls_and_a_tap_on_a_file_does_nothing() {
    let (mut n, mut ui) = files_page();
    // A tap on the first row.
    tap(&mut ui, &mut n, 100, 60, 2600);
    ui.sync(&mut n, 2610);
    assert_eq!(page(&ui).title(), "APPS");
    tap(&mut ui, &mut n, 30, 30, 3000);
    ui.sync(&mut n, 3010);
    assert!(page(&ui).at_root());
    // A drag up scrolls the long list by rows.
    drag(&mut ui, &mut n, (160, 180), (160, 60), 3500, 200);
    assert!(page(&ui).top > 0, "scrolled");
    // A tap on a file (BIG.BIN is entry 6) does nothing.
    let sent = n.storage_cmds.len();
    let top = page(&ui).top;
    let row = 6 - top;
    assert!(row < 5, "BIG.BIN is on the page after the drag");
    tap(&mut ui, &mut n, 100, 44 + 36 * row as u16 + 10, 4200);
    ui.sync(&mut n, 4210);
    assert_eq!(n.storage_cmds.len(), sent);
    assert!(page(&ui).at_root());
    // Pressing a row moves the focus.
    touch(&mut ui, &mut n, 100, 62, TouchPhase::Down, 5000);
    assert_eq!(page(&ui).sel, page(&ui).top);
    touch(&mut ui, &mut n, 100, 62, TouchPhase::Up, 5100);
}

#[test]
fn the_files_page_is_read_only() {
    // Every key does something harmless: no command but ListFolder is ever sent.
    let (mut n, mut ui) = files_page();
    for (i, b) in [b'd', b'x', b'a', b' ', ENTER, b'q', BKSP, ENTER, b'z']
        .into_iter()
        .enumerate()
    {
        key(&mut ui, &mut n, b, 2500 + i as u32 * 300);
        ui.sync(&mut n, 2510 + i as u32 * 300);
    }
    assert!(
        n.storage_cmds
            .iter()
            .all(|c| matches!(c, StorageCommand::ListFolder(_))),
        "{:?}",
        n.storage_cmds
    );
}

#[test]
fn the_pages_render_in_strips_like_in_full() {
    for (name, ui) in scenarios()
        .into_iter()
        .filter(|(n, _)| n.starts_with("files-"))
    {
        assert_eq!(render_via_strips(&ui, 320 * 12), render_full(&ui), "{name}");
    }
}
