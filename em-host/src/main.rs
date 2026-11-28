//! `em-host`: run ZephCore nodes on a PC. See `--help`.

fn main() {
    let args = match em_host::app::Args::parse(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("em-host: {e}\n\n{}", em_host::app::USAGE);
            std::process::exit(2);
        }
    };
    std::process::exit(em_host::app::run(&args));
}
