//! The log lines of the running test.

extern crate std;

use std::cell::RefCell;
use std::string::{String, ToString};
use std::vec::Vec;

std::thread_local! {
    static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

struct Lines;

impl log::Log for Lines {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        LINES.with_borrow_mut(|l| l.push(record.args().to_string()));
    }
    fn flush(&self) {}
}

/// Counts the lines with `what` that this thread logs while `run` runs.
pub fn count(what: &str, run: impl FnOnce()) -> usize {
    // Fails from the second test on, which finds it in place.
    let _ = log::set_logger(&Lines);
    log::set_max_level(log::LevelFilter::Warn);
    LINES.take();
    run();
    LINES.take().iter().filter(|l| l.contains(what)).count()
}
