//! Firmware version order, for "newer" and the downgrade warning.
//!
//! A version is 1 to [`MAX_PARTS`] dot-separated decimal numbers (`1.19.0.1`), optionally with a
//! leading `v` (release tags) and a pre-release suffix `-rc.N`. Missing trailing numbers count
//! as 0 (`1.19` equals `1.19.0.0`). A release candidate ranks below the final release of the
//! same numbers, and `rc.N` below `rc.N+1`. Anything else (another suffix, an empty part, a sign,
//! a number over `u32`) is not a version: [`compare`] gives `None`, so the caller can treat an
//! unreadable version as "not known to be newer".

use core::cmp::Ordering;

/// Most numeric parts.
pub const MAX_PARTS: usize = 8;

/// A parsed version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    parts: [u32; MAX_PARTS],
    /// `Some(n)` for `-rc.n`, `None` for a final release.
    rc: Option<u32>,
}

impl Version {
    /// Parses `s`; `None` when it is not a version in the form above.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let (nums, rc) = match s.split_once('-') {
            Some((n, suffix)) => {
                let n_rc = suffix.strip_prefix("rc.")?;
                (n, Some(num(n_rc)?))
            }
            None => (s, None),
        };
        let mut parts = [0u32; MAX_PARTS];
        for (i, p) in nums.split('.').enumerate() {
            *parts.get_mut(i)? = num(p)?;
        }
        Some(Self { parts, rc })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.parts
            .cmp(&other.parts)
            .then_with(|| match (self.rc, other.rc) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(&b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A strict decimal `u32` (at most 10 digits, no sign).
fn num(s: &str) -> Option<u32> {
    if s.len() > 10 {
        return None;
    }
    u32::try_from(super::parse_decimal(s.as_bytes())?).ok()
}

/// How `a` compares to `b`; `None` when either is not a version.
pub fn compare(a: &str, b: &str) -> Option<Ordering> {
    Some(Version::parse(a)?.cmp(&Version::parse(b)?))
}

/// Whether `candidate` is newer than `running`; `None` when either is not a version. `Some(false)`
/// covers the same version and a downgrade (see [`compare`] to tell them apart).
pub fn is_newer(candidate: &str, running: &str) -> Option<bool> {
    compare(candidate, running).map(|o| o == Ordering::Greater)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Ordering::{Equal, Greater, Less};

    /// The controller compares a package's version (the header's, `VERSION_SHORT`) with the
    /// build's bare `VERSION`. The display text `FIRMWARE_VERSION` (`EmberMesh v...`) is not a
    /// version: compared against it, every package's order would be unknown, and a signed newer
    /// image would need the typed code.
    #[test]
    fn a_package_version_compares_with_the_running_build() {
        use embermesh::version::{
            EMBERMESH_REVISION, FIRMWARE_VERSION, MESHCORE_BASE, VERSION, VERSION_SHORT,
        };
        let next = std::format!("v{MESHCORE_BASE}.{}", EMBERMESH_REVISION + 1);
        assert_eq!(compare(&next, VERSION), Some(Greater));
        assert_eq!(compare(VERSION_SHORT, VERSION), Some(Equal));
        // The final of this version is newer than a candidate, and the same as itself.
        let last = std::format!("v{MESHCORE_BASE}.{EMBERMESH_REVISION}");
        let candidate = VERSION.contains("-rc.");
        assert_eq!(
            compare(&last, VERSION),
            Some(if candidate { Greater } else { Equal })
        );
        if EMBERMESH_REVISION > 0 {
            let prev = std::format!("v{MESHCORE_BASE}.{}", EMBERMESH_REVISION - 1);
            assert_eq!(compare(&prev, VERSION), Some(Less));
        }
        assert_eq!(compare(&next, FIRMWARE_VERSION), None);
    }

    #[test]
    fn numbers_compare_part_by_part() {
        assert_eq!(compare("1.19.0.2", "1.19.0.1"), Some(Greater));
        assert_eq!(compare("1.19.0.1", "1.19.0.1"), Some(Equal));
        assert_eq!(compare("1.18.9.9", "1.19.0.0"), Some(Less));
        // Numeric, not textual.
        assert_eq!(compare("1.10.0", "1.9.0"), Some(Greater));
        // Missing parts are zeros.
        assert_eq!(compare("1.19", "1.19.0.0"), Some(Equal));
        assert_eq!(compare("1.19.0.1", "1.19"), Some(Greater));
        // A release tag's `v`.
        assert_eq!(compare("v1.19.0.2", "1.19.0.1"), Some(Greater));
        assert_eq!(compare("4294967295", "4294967294"), Some(Greater));
    }

    #[test]
    fn release_candidates_rank_below_the_release() {
        assert_eq!(compare("1.19.0.1-rc.3", "1.19.0.1"), Some(Less));
        assert_eq!(compare("1.19.0.1", "1.19.0.1-rc.3"), Some(Greater));
        assert_eq!(compare("1.19.0.1-rc.2", "1.19.0.1-rc.10"), Some(Less));
        assert_eq!(compare("1.19.0.1-rc.2", "1.19.0.1-rc.2"), Some(Equal));
        // A candidate of a later version is above the earlier release.
        assert_eq!(compare("v1.19.0.2-rc.1", "1.19.0.1"), Some(Greater));
    }

    #[test]
    fn downgrades_and_same_versions_are_not_newer() {
        assert_eq!(is_newer("1.19.0.2", "1.19.0.1"), Some(true));
        assert_eq!(is_newer("1.19.0.1", "1.19.0.1"), Some(false));
        assert_eq!(is_newer("1.19.0.0", "1.19.0.1"), Some(false));
        assert_eq!(is_newer("1.19.0.1-rc.1", "1.19.0.1"), Some(false));
        assert_eq!(is_newer("junk", "1.19.0.1"), None);
    }

    #[test]
    fn unreadable_versions_are_none() {
        for bad in [
            "",
            "v",
            ".",
            "1.",
            ".1",
            "1..2",
            "1.2-rc",
            "1.2-rc.",
            "1.2-rc.x",
            "1.2-beta.1",
            "1.2-RC.1",
            "1.2-rc.1-rc.2",
            "-rc.1",
            "+1.2",
            "1.-2",
            "1.2 ",
            " 1.2",
            "1.2.3.4.5.6.7.8.9",
            "4294967296",
            "00000000001",
            "1.x",
            "V1.2",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
            assert_eq!(compare(bad, "1.0"), None, "{bad:?}");
            assert_eq!(compare("1.0", bad), None, "{bad:?}");
        }
        // Eight parts is the most.
        assert!(Version::parse("1.2.3.4.5.6.7.8").is_some());
    }
}
