//! Running an app in one line.
#![allow(dead_code, unused_imports)] // each test program uses a part of it

use std::sync::Arc;

pub use em_lua::host::{Event, Phase, PresentErr};
pub use em_lua::std_run::{Answer, Options, Ran, Script, run, run_serving};
pub use em_lua::vm::{End, LoadErr, Permissions, Source, StopFlag};

/// Runs the sources with what `set` changes about the host.
pub fn app(src: &[(&str, &str)], options: &Options, set: impl FnOnce(&mut Script)) -> Ran<Script> {
    let src: Vec<_> = src
        .iter()
        .map(|&(name, text)| Source {
            name,
            text: text.as_bytes(),
        })
        .collect();
    let stop = Arc::new(StopFlag::new());
    let mut host = Script::new(&stop);
    set(&mut host);
    run(&src, options, &stop, host).expect("the app loads")
}

/// Runs `main.lua` with a firmware that gives these answers.
pub fn asking(main: &str, answers: &[Answer], set: impl FnOnce(&mut Script)) -> Ran<Script> {
    let stop = Arc::new(StopFlag::new());
    let mut host = Script::new(&stop);
    host.answers = answers.iter().cloned().collect();
    set(&mut host);
    let src = [Source {
        name: "main.lua",
        text: main.as_bytes(),
    }];
    let options = Options {
        // Room for a request that is too long.
        block: 1024 * 1024,
        ..Options::default()
    };
    run_serving(&src, &options, &stop, host).expect("the app loads")
}

/// Runs one source until it ends and returns the end and the output.
pub fn script(text: &str) -> (End, String) {
    let mut ran = app(&[("main.lua", text)], &Options::default(), |_| {});
    (ran.end, ran.host.take_log())
}

/// The output of a source that ends by itself.
pub fn output(text: &str) -> String {
    let (end, log) = script(text);
    assert_eq!(end, End::Finished, "{log}");
    log
}

/// The error a source ends with.
pub fn error(text: &str) -> String {
    match script(text) {
        (End::Error(e), _) => e.as_str().into(),
        other => panic!("no error: {other:?}"),
    }
}
