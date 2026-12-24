//! Writes what the bench console would send for `ui shot`, for simulator screens: the transcript
//! (`<name>.txt`, the lines as the device writes them) and, to compare with, the simulator's own
//! picture (`<name>.ref.png`). A refused screen gets the line that says so.
//! Run: `cargo run -p em-ui --features sim --example shot_dump -- <out-dir> [screen-name ...]`
//! (without names: every screen).

use em_ui::shot;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next() else {
        eprintln!("usage: shot_dump <out-dir> [screen-name ...]");
        std::process::exit(2);
    };
    let wanted: Vec<String> = args.collect();
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).expect("create the output directory");
    let mut n = 0;
    for (name, ui) in em_ui::sim::scenarios() {
        if !wanted.is_empty() && !wanted.iter().any(|w| w == name) {
            continue;
        }
        let mut text = String::new();
        match shot::render(&ui) {
            Ok(pic) => {
                for seq in 0..=pic.last_seq() {
                    text.push_str(pic.line(seq).expect("a line of the picture").as_str());
                }
                let png = em_ui::sim::to_png(&em_ui::sim::render_full(&ui), 1);
                std::fs::write(dir.join(format!("{name}.ref.png")), png).expect("write the png");
            }
            Err(shot::ShotError::Refused(r)) => text.push_str(r.line().as_str()),
            Err(e) => panic!("{name}: {e:?}"),
        }
        std::fs::write(dir.join(format!("{name}.txt")), text).expect("write the transcript");
        n += 1;
    }
    println!("wrote {n} transcripts to {}", dir.display());
}
