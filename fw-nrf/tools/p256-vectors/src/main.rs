//! Regenerates `fw-nrf/src/bin/p256_selftest/vectors.rs`:
//! `cargo run --manifest-path fw-nrf/tools/p256-vectors/Cargo.toml > fw-nrf/src/bin/p256_selftest/vectors.rs`
//! (or with `-- <path>` to write a file). `cargo test` checks that the checked-in table is current.

fn main() {
    let text = p256_vectors::generate();
    match std::env::args().nth(1) {
        Some(path) => std::fs::write(path, text).expect("write the vectors file"),
        None => print!("{text}"),
    }
}
