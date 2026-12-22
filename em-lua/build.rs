//! Compiles Lua (`../vendor/lua/src`) and the C layer (`csrc`).
//!
//! For the chip, the compiler and its flags come from `fw-esp/.cargo/config.toml` (run cargo in
//! `fw-esp/`). `EMLUA_CFLAGS` adds flags, for the fuzzer's instrumentation.

use std::path::PathBuf;
use std::{env, fs};

const LUA: &str = "../vendor/lua/src";

fn main() {
    for dir in [LUA, "csrc"] {
        println!("cargo:rerun-if-changed={dir}");
    }
    println!("cargo:rerun-if-env-changed=EMLUA_CFLAGS");
    let chip = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none");

    let mut files: Vec<PathBuf> = fs::read_dir(LUA)
        .expect("vendor/lua/src exists")
        .map(|f| f.expect("readable").path())
        .filter(|p| p.extension().is_some_and(|e| e == "c"))
        .collect();
    files.sort();
    let mut c = cc::Build::new();
    c.files(files)
        .file("csrc/emlua.c")
        .file("csrc/api.c")
        .file("csrc/value.c")
        .include("csrc")
        .include(LUA)
        .define("EMLUA", None)
        // For speed, not size: the interpreter loop runs from flash.
        .opt_level(2);
    if chip {
        c.file("csrc/setjmp.S");
    } else if env::var("DEBUG").as_deref() != Ok("false") {
        // Lua's own consistency checks, in host debug builds (the tests).
        c.define("LUAI_ASSERT", None);
    }
    for flag in env::var("EMLUA_CFLAGS")
        .unwrap_or_default()
        .split_whitespace()
    {
        c.flag(flag);
    }
    c.compile("emlua");
}
