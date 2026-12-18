//! Regenerates `logo/gen/*.emi` (the boot splash logo) from `assets/logo/png/*.png`.
//! Run: `cargo run -p em-ui --features logogen --bin logogen`.

fn main() {
    let images = match em_ui::logogen::generate_all(&em_ui::logogen::src_dir()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("logogen: {e}");
            std::process::exit(1);
        }
    };
    let dir = em_ui::logogen::gen_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("logogen: {}: {e}", dir.display());
        std::process::exit(1);
    }
    for (name, bytes) in images {
        if let Err(e) = std::fs::write(dir.join(name), &bytes) {
            eprintln!("logogen: {name}: {e}");
            std::process::exit(1);
        }
        println!("{name}: {} bytes", bytes.len());
    }
}
