//! Regenerates `fonts/gen/*.emf` from `fonts/src/*.ttf`.
//! Run: `cargo run -p em-ui --features fontgen --bin fontgen`.

fn main() {
    let tables = match em_ui::fontgen::generate_all(&em_ui::fontgen::src_dir()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("fontgen: {e}");
            std::process::exit(1);
        }
    };
    let dir = em_ui::fontgen::gen_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("fontgen: {}: {e}", dir.display());
        std::process::exit(1);
    }
    let mut total = 0;
    for (name, bytes) in tables {
        total += bytes.len();
        if let Err(e) = std::fs::write(dir.join(name), &bytes) {
            eprintln!("fontgen: {name}: {e}");
            std::process::exit(1);
        }
        println!("{name}: {} bytes", bytes.len());
    }
    println!("total: {total} bytes");
}
