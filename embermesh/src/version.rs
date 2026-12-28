//! The one source of truth for the firmware version.
//!
//! The displayed version is `<upstream MeshCore version>.<EmberMesh revision>`, so a user sees
//! which MeshCore release EmberMesh is based on. Cargo package versions stay at three-part semver
//! and are not used for display.
//!
//! A build made for a release gets the release's tag in the environment variable `EM_RELEASE_TAG`
//! (the Release workflow sets it). The tag of a pre-release, `v1.19.0.1-rc.8`, adds its `-rc.8`
//! to every text below, so its images say which candidate they are and the final counts as newer.
//! The tag of a final adds nothing, and neither does a build without the variable. The build fails
//! for a tag of another version, and for one that a reader's field would cut. rustc records the
//! variable for cargo, which builds again when it changes.

/// Upstream MeshCore version this firmware is based on (`FIRMWARE_VERSION` without the `v`).
pub const MESHCORE_BASE: &str = "1.19.0";

/// EmberMesh revision on top of [`MESHCORE_BASE`]; bump it for each EmberMesh release.
pub const EMBERMESH_REVISION: u32 = 1;

/// The release tag this build is made for (`EM_RELEASE_TAG`), `None` for any other build.
pub const RELEASE_TAG: Option<&str> = match option_env!("EM_RELEASE_TAG") {
    Some(tag) if !tag.is_empty() => Some(tag),
    _ => None,
};

/// Longest [`VERSION_SHORT`], and so the longest release tag: the OTA header's version field
/// (`ota_image::TEXT_LEN`, 16 bytes) with a closing NUL.
pub const VERSION_SHORT_MAX: usize = 15;

/// Longest [`FIRMWARE_VERSION`].
pub const FIRMWARE_VERSION_MAX: usize = PRODUCT.len() + VERSION_SHORT_MAX;

/// What stands before [`VERSION_SHORT`] in [`FIRMWARE_VERSION`].
const PRODUCT: &str = "EmberMesh ";

/// [`FIRMWARE_VERSION`] without a candidate number: [`MESHCORE_BASE`] and [`EMBERMESH_REVISION`].
const PLAIN: &str = concat!("EmberMesh v", "1.19.0", ".", "1");

/// What the release tag adds to [`PLAIN`]: `-rc.8`, or nothing.
const CANDIDATE: &str = match RELEASE_TAG {
    Some(tag) => match candidate(tag, PLAIN.split_at(PRODUCT.len()).1) {
        Ok(suffix) => suffix,
        Err(why) => panic!("{}", why),
    },
    None => "",
};

/// [`FIRMWARE_VERSION`] and a NUL. The NUL is in the image too: the release check
/// (`.github/scripts/check-image-versions.py`) sees where the text ends, whatever comes after it.
const TEXT: &[u8; PLAIN.len() + CANDIDATE.len() + 1] = &{
    let mut text = [0; PLAIN.len() + CANDIDATE.len() + 1];
    let (plain, rest) = text.split_at_mut(PLAIN.len());
    plain.copy_from_slice(PLAIN.as_bytes());
    rest.split_at_mut(CANDIDATE.len())
        .0
        .copy_from_slice(CANDIDATE.as_bytes());
    text
};

/// Full version, `EmberMesh v1.19.0.1` or `EmberMesh v1.19.0.1-rc.8` (`ver` reply, boot banner,
/// Bluetooth Device Information, MQTT status; DEVICE_INFO shows [`device_info_text`] of it).
pub const FIRMWARE_VERSION: &str = match core::str::from_utf8(TEXT.split_at(TEXT.len() - 1).0) {
    Ok(text) => text,
    Err(_) => panic!("the version is not UTF-8"),
};

/// Short version, `v1.19.0.1` or `v1.19.0.1-rc.8`: the release's tag (boot UI line, OTA header).
pub const VERSION_SHORT: &str = FIRMWARE_VERSION.split_at(PRODUCT.len()).1;

/// Bare version, `1.19.0.1` or `1.19.0.1-rc.8` (the ESP32-S3 app descriptor's `version`, which
/// holds 31 bytes, and what the T-Deck compares an update with).
pub const VERSION: &str = VERSION_SHORT.split_at(1).1;

const _: () = assert!(
    VERSION_SHORT.len() <= VERSION_SHORT_MAX,
    "the version is too long: the OTA header's version field would cut it"
);

/// The candidate suffix of the release tag `tag` (`-rc.8`; empty for a final) of the version
/// `short` (`v1.19.0.1`), or why the build cannot carry that tag.
const fn candidate<'t>(tag: &'t str, short: &str) -> Result<&'t str, &'static str> {
    const NOT_THIS_VERSION: &str = "EM_RELEASE_TAG is not a release tag of the version in \
        embermesh/src/version.rs. It must be v<version> for a final, or v<version>-rc.<n> for a \
        pre-release, with <n> from 1 and no leading zero";
    const TOO_LONG: &str = "EM_RELEASE_TAG is too long: a release tag has at most 15 characters \
        (v1.19.0.1-rc.99), or the OTA header's version field would cut it. Bump \
        EMBERMESH_REVISION in embermesh/src/version.rs and start again at rc.1";

    let (bytes, start) = (tag.as_bytes(), short.as_bytes());
    let mut i = 0;
    while i < start.len() {
        if i == bytes.len() || bytes[i] != start[i] {
            return Err(NOT_THIS_VERSION);
        }
        i += 1;
    }
    let suffix = tag.split_at(start.len()).1;
    match suffix.as_bytes() {
        [] => {}
        [b'-', b'r', b'c', b'.', b'1'..=b'9', digits @ ..] => {
            let mut i = 0;
            while i < digits.len() {
                if !digits[i].is_ascii_digit() {
                    return Err(NOT_THIS_VERSION);
                }
                i += 1;
            }
        }
        _ => return Err(NOT_THIS_VERSION),
    }
    if tag.len() > VERSION_SHORT_MAX {
        return Err(TOO_LONG);
    }
    Ok(suffix)
}

/// `full` ([`FIRMWARE_VERSION`]) as the `version` field of the companion's DEVICE_INFO shows it.
///
/// The field has 20 bytes. A text that does not fit loses the name in front, not its end: cut,
/// `EmberMesh v1.19.0.1-rc.8` would read as the final. So a final shows `EmberMesh v1.19.0.1` and
/// a candidate `v1.19.0.1-rc.8`.
///
/// The owner info reply of a repeater and a room server falls back to this text when it is too
/// long with `full`.
pub fn device_info_text(full: &str) -> &str {
    const FIELD: usize = 20;
    if full.len() <= FIELD {
        return full;
    }
    full.strip_prefix(PRODUCT).unwrap_or(full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    /// Holds for a build with a release tag too (`EM_RELEASE_TAG=... cargo test`).
    #[test]
    fn constants_agree() {
        let plain = format!("{MESHCORE_BASE}.{EMBERMESH_REVISION}");
        assert_eq!(PLAIN, format!("EmberMesh v{plain}"));
        assert_eq!(VERSION, format!("{plain}{CANDIDATE}"));
        assert_eq!(VERSION_SHORT, format!("v{VERSION}"));
        assert_eq!(FIRMWARE_VERSION, format!("EmberMesh {VERSION_SHORT}"));
        assert_eq!(
            RELEASE_TAG.unwrap_or(VERSION_SHORT),
            VERSION_SHORT,
            "a release's images say its tag"
        );
        assert_eq!(TEXT.last(), Some(&0));
        assert!(FIRMWARE_VERSION.len() <= FIRMWARE_VERSION_MAX);
        const { assert!(VERSION_SHORT_MAX < crate::ota_image::TEXT_LEN) };
    }

    #[test]
    fn a_tag_adds_only_its_candidate_number() {
        for (tag, suffix) in [
            ("v1.19.0.1", ""),
            ("v1.19.0.1-rc.1", "-rc.1"),
            ("v1.19.0.1-rc.8", "-rc.8"),
            ("v1.19.0.1-rc.10", "-rc.10"),
            ("v1.19.0.1-rc.99", "-rc.99"),
        ] {
            assert_eq!(candidate(tag, "v1.19.0.1"), Ok(suffix), "{tag}");
        }
    }

    #[test]
    fn a_tag_that_would_be_cut_is_refused() {
        for (tag, short) in [
            ("v1.19.0.1-rc.100", "v1.19.0.1"),
            ("v1.19.0.1-rc.4294967296", "v1.19.0.1"),
            ("v1.19.10.1-rc.10", "v1.19.10.1"),
        ] {
            let why = candidate(tag, short).unwrap_err();
            assert!(why.contains("too long"), "{tag}: {why}");
        }
    }

    #[test]
    fn a_tag_of_another_version_or_form_is_refused() {
        for tag in [
            "v1.19.0.2",
            "v1.19.0.2-rc.1",
            "v1.19.0.10",
            "v1.19.0",
            "1.19.0.1-rc.8",
            "v1.19.0.1-rc",
            "v1.19.0.1-rc.",
            "v1.19.0.1-rc.0",
            "v1.19.0.1-rc.08",
            "v1.19.0.1-rc.8a",
            "v1.19.0.1-rc.8 ",
            "v1.19.0.1-RC.8",
            "v1.19.0.1-beta.1",
            "v1.19.0.1rc.8",
            "refs/tags/v1.19.0.1",
            "dev",
            "",
        ] {
            let why = candidate(tag, "v1.19.0.1").unwrap_err();
            assert!(why.contains("not a release tag"), "{tag:?}: {why}");
        }
    }

    #[test]
    fn device_info_never_shows_a_cut_version() {
        for (full, shown) in [
            ("EmberMesh v1.19.0.1", "EmberMesh v1.19.0.1"),
            ("EmberMesh v1.19.0.1-rc.8", "v1.19.0.1-rc.8"),
            ("EmberMesh v1.19.0.1-rc.10", "v1.19.0.1-rc.10"),
            ("v1.19.0-zephcore", "v1.19.0-zephcore"),
            ("", ""),
        ] {
            assert_eq!(device_info_text(full), shown);
        }
        assert!(device_info_text(FIRMWARE_VERSION).len() <= 20);
    }

    /// The base must equal upstream's `FIRMWARE_VERSION`; skipped when the checkout is absent.
    #[test]
    fn base_matches_upstream_meshcore() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../meshcore/examples/companion_radio/MyMesh.h"
        );
        let Ok(text) = std::fs::read_to_string(path) else {
            std::eprintln!("skipped: {path} not present");
            return;
        };
        let line = text
            .lines()
            .find(|l| l.contains("#define FIRMWARE_VERSION"))
            .expect("upstream defines FIRMWARE_VERSION");
        let upstream = line.split('"').nth(1).expect("quoted value");
        assert_eq!(upstream, format!("v{MESHCORE_BASE}"));
    }
}
