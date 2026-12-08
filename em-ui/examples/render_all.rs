//! Writes every simulator screen as a PNG for a human to look at.
//! Run: `cargo run -p em-ui --features sim --example render_all -- <out-dir>`.
//! Each screen is written at 1x and at 3x (`<name>@3x.png`).

fn main() {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "em-ui-sim".into());
    match em_ui::sim::write_all(std::path::Path::new(&dir), true) {
        Ok(names) => println!("wrote {} screens to {dir}", names.len()),
        Err(e) => {
            eprintln!("render_all: {e}");
            std::process::exit(1);
        }
    }
}
