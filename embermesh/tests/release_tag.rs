//! What a build made for a release tag (`EM_RELEASE_TAG`) says, and which tags it refuses.
//!
//! The variable is read when the crate is built, so one test run sees one value of it. This test
//! compiles `src/version.rs` by itself, once for each tag, and reads the texts from the program.

use std::path::Path;
use std::process::Command;

use embermesh::version::{EMBERMESH_REVISION, MESHCORE_BASE, VERSION_SHORT_MAX};

/// Prints each text on its own line.
const MAIN: &str = r#"
mod version;
fn main() {
    println!("{}", version::FIRMWARE_VERSION);
    println!("{}", version::VERSION_SHORT);
    println!("{}", version::VERSION);
    println!("{}", version::device_info_text(version::FIRMWARE_VERSION));
}
"#;

/// The four texts of a build with `tag`, or what the compiler said when it refused.
fn build(name: &str, tag: Option<&str>) -> Result<Vec<String>, String> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("release_tag_{name}"));
    std::fs::create_dir_all(&dir).expect("test directory");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/version.rs");
    std::fs::copy(source, dir.join("version.rs")).expect("copy version.rs");
    std::fs::write(dir.join("main.rs"), MAIN).expect("write main.rs");
    let program = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    let mut rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    rustc
        .args(["--edition", "2024", "--crate-name", "release_tag", "-o"])
        .arg(&program)
        .arg(dir.join("main.rs"))
        .env_remove("EM_RELEASE_TAG");
    if let Some(tag) = tag {
        rustc.env("EM_RELEASE_TAG", tag);
    }
    let built = rustc.output().expect("run rustc");
    if !built.status.success() {
        return Err(String::from_utf8_lossy(&built.stderr).into_owned());
    }
    let out = Command::new(&program).output().expect("run the program");
    let text = String::from_utf8(out.stdout).expect("text");
    Ok(text.lines().map(str::to_owned).collect())
}

/// The version of `src/version.rs` without a tag, as `1.19.0.1`.
fn plain() -> String {
    format!("{MESHCORE_BASE}.{EMBERMESH_REVISION}")
}

#[test]
fn a_plain_build_and_a_final_say_the_same() {
    let v = plain();
    let want = [
        format!("EmberMesh v{v}"),
        format!("v{v}"),
        v.clone(),
        format!("EmberMesh v{v}"),
    ];
    assert_eq!(build("unset", None).expect("builds"), want);
    assert_eq!(build("empty", Some("")).expect("builds"), want);
    let tag = format!("v{v}");
    assert_eq!(build("final", Some(&tag)).expect("builds"), want);
}

#[test]
fn a_candidate_says_its_number_everywhere() {
    for n in [8, 10] {
        let v = format!("{}-rc.{n}", plain());
        let tag = format!("v{v}");
        if tag.len() > VERSION_SHORT_MAX {
            continue; // a longer version has room for fewer candidates
        }
        assert_eq!(
            build(&format!("rc{n}"), Some(&tag)).expect("builds"),
            [
                format!("EmberMesh v{v}"),
                format!("v{v}"),
                v.clone(),
                format!("v{v}"),
            ]
        );
    }
}

#[test]
fn a_tag_that_does_not_fit_or_is_not_of_this_version_fails_the_build() {
    let v = plain();
    for (name, tag, why) in [
        ("long", format!("v{v}-rc.100"), "EM_RELEASE_TAG is too long"),
        ("other", "v0.0.0.1-rc.1".to_owned(), "is not a release tag"),
        ("longer", format!("v{v}1"), "is not a release tag"),
        ("form", format!("v{v}-beta.1"), "is not a release tag"),
        ("zero", format!("v{v}-rc.08"), "is not a release tag"),
        ("no_v", format!("{v}-rc.8"), "is not a release tag"),
    ] {
        let said = build(name, Some(&tag)).expect_err(&tag);
        assert!(said.contains(why), "{tag}: {said}");
    }
}
