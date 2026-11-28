//! DirStorage behaviour and path safety.

use std::fs;
use std::path::PathBuf;

use em_host::storage::RamVolume;
use em_host::{DirStorage, block_now};
use embermesh::storage::{SliceSource, Storage, StoreError};

struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("em-host-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(s: &mut DirStorage, path: &str, data: &[u8]) -> Result<(), StoreError> {
    block_now(s.write_atomic(path, &mut SliceSource::new(data)))
}

#[test]
fn write_read_atomic_and_nested() {
    let t = Tmp::new("rw");
    let root = t.0.join("vol");
    let mut s = DirStorage::new(&root).unwrap();
    write(&mut s, "/prefs.json", b"hello").unwrap();
    write(&mut s, "/repeater/acl", b"x").unwrap();
    assert_eq!(fs::read(root.join("prefs.json")).unwrap(), b"hello");
    assert_eq!(block_now(s.len("/prefs.json")), Ok(5));
    let mut b = [0u8; 8];
    assert_eq!(block_now(s.read("/prefs.json", 1, &mut b)), Ok(4));
    assert_eq!(&b[..4], b"ello");
    assert_eq!(block_now(s.read("/prefs.json", 99, &mut b)), Ok(0));
    // Replacing leaves no temporary file behind.
    write(&mut s, "/prefs.json", b"bye").unwrap();
    let names: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
    assert_eq!(block_now(s.len("/missing")), Err(StoreError::NotFound));
    assert_eq!(block_now(s.remove("/missing")), Err(StoreError::NotFound));
    block_now(s.remove("/prefs.json")).unwrap();
}

#[test]
fn write_in_place_truncates() {
    let t = Tmp::new("inplace");
    let mut s = DirStorage::new(t.0.join("v")).unwrap();
    write(&mut s, "/c", b"0123456789").unwrap();
    block_now(s.write_in_place("/c", &mut SliceSource::new(b"abc"))).unwrap();
    assert_eq!(block_now(s.len("/c")), Ok(3));
    block_now(s.write_in_place("/d/e", &mut SliceSource::new(b"z"))).unwrap();
    assert_eq!(block_now(s.len("/d/e")), Ok(1));
}

#[test]
fn paths_cannot_leave_the_volume() {
    let t = Tmp::new("escape");
    let root = t.0.join("vol");
    let mut s = DirStorage::new(&root).unwrap();
    let bad = [
        "/../escape",
        "/a/../../escape",
        "..",
        "../escape",
        "/a/..",
        "/ok/../../escape",
        "\\..\\escape",
        "/a\0b",
        "",
        "/",
    ];
    for p in bad {
        assert_eq!(write(&mut s, p, b"x"), Err(StoreError::Io), "write {p:?}");
        let mut b = [0u8; 1];
        assert_eq!(
            block_now(s.read(p, 0, &mut b)),
            Err(StoreError::Io),
            "read {p:?}"
        );
        assert_eq!(block_now(s.remove(p)), Err(StoreError::Io), "remove {p:?}");
        assert_eq!(block_now(s.len(p)), Err(StoreError::Io), "len {p:?}");
        assert_eq!(
            block_now(s.write_in_place(p, &mut SliceSource::new(b"x"))),
            Err(StoreError::Io)
        );
    }
    assert!(!t.0.join("escape").exists());
    // An absolute-looking path is volume-rooted, not host-rooted.
    write(&mut s, "/etc/passwd", b"x").unwrap();
    assert!(root.join("etc/passwd").exists());
    assert!(!PathBuf::from("/etc/passwd.tmp").exists());
    write(&mut s, "//double", b"x").unwrap();
    assert!(root.join("double").exists());
}

#[test]
fn oversize_write_is_refused_and_the_old_file_kept() {
    let t = Tmp::new("big");
    let mut s = DirStorage::new(t.0.join("v")).unwrap();
    write(&mut s, "/f", b"old").unwrap();
    let big = vec![0u8; (1 << 20) + 1];
    assert_eq!(write(&mut s, "/f", &big), Err(StoreError::NoSpace));
    assert_eq!(fs::read(t.0.join("v/f")).unwrap(), b"old");
}

#[test]
fn format_empties_the_volume_but_keeps_the_root() {
    let t = Tmp::new("format");
    let root = t.0.join("v");
    let mut s = DirStorage::new(&root).unwrap();
    write(&mut s, "/prefs.json", b"1").unwrap();
    write(&mut s, "/_main.id", b"k").unwrap();
    write(&mut s, "/_main.id.bad", b"k").unwrap();
    write(&mut s, "/contacts3", b"c").unwrap();
    write(&mut s, "/repeater/acl", b"2").unwrap();
    write(&mut s, "/SIM_ONLY", b"m").unwrap();
    write(&mut s, "/unrelated.txt", b"u").unwrap();
    block_now(s.format()).unwrap();
    assert!(root.is_dir());
    let mut left: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["SIM_ONLY", "unrelated.txt"],
        "only datastore files go"
    );
    write(&mut s, "/prefs.json", b"3").unwrap();
}

#[cfg(unix)]
#[test]
fn symlinks_are_never_followed() {
    use std::os::unix::fs::symlink;
    let t = Tmp::new("symlink");
    let root = t.0.join("vol");
    let outside = t.0.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret"), b"s").unwrap();
    let mut s = DirStorage::new(&root).unwrap();
    symlink(&outside, root.join("dirlink")).unwrap();
    symlink(outside.join("secret"), root.join("filelink")).unwrap();

    assert_eq!(write(&mut s, "/dirlink/new", b"x"), Err(StoreError::Io));
    assert!(!outside.join("new").exists());
    let mut b = [0u8; 4];
    assert_eq!(
        block_now(s.read("/dirlink/secret", 0, &mut b)),
        Err(StoreError::Io)
    );
    assert_eq!(
        block_now(s.read("/filelink", 0, &mut b)),
        Err(StoreError::Io)
    );
    assert_eq!(write(&mut s, "/filelink", b"x"), Err(StoreError::Io));
    assert_eq!(block_now(s.remove("/filelink")), Err(StoreError::Io));
    assert_eq!(fs::read(outside.join("secret")).unwrap(), b"s");
    // A link planted where a directory is about to be created is caught on the next call.
    write(&mut s, "/ok/f", b"1").unwrap();
}

#[test]
fn state_dir_volumes_must_be_direct_children() {
    let t = Tmp::new("guard");
    let state = t.0.join("state");
    for bad in ["..", ".", "a/b", "", ".hidden"] {
        assert!(DirStorage::in_state_dir(&state, bad).is_err(), "{bad:?}");
    }
    let ok = DirStorage::in_state_dir(&state, "n1").unwrap();
    assert_eq!(
        ok.root().parent(),
        Some(state.canonicalize().unwrap().as_path())
    );

    // A node directory that is a link to somewhere else is refused.
    let elsewhere = t.0.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("prefs.json"), b"precious").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&elsewhere, state.join("evil")).unwrap();
        assert!(DirStorage::in_state_dir(&state, "evil").is_err());
        // The volume is swapped for a link after creation: format refuses.
        let mut s = DirStorage::in_state_dir(&state, "n2").unwrap();
        fs::remove_dir_all(state.join("n2")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.join("n2")).unwrap();
        assert_eq!(block_now(s.format()), Err(StoreError::Io));
    }
    assert_eq!(fs::read(elsewhere.join("prefs.json")).unwrap(), b"precious");
}

#[cfg(unix)]
#[test]
fn planted_tmp_link_is_not_followed_and_modes_are_private() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let t = Tmp::new("tmp");
    let root = t.0.join("vol");
    let outside = t.0.join("victim");
    fs::write(&outside, b"victim").unwrap();
    let mut s = DirStorage::new(&root).unwrap();
    symlink(&outside, root.join("prefs.json.tmp")).unwrap();
    write(&mut s, "/prefs.json", b"new").unwrap();
    assert_eq!(
        fs::read(&outside).unwrap(),
        b"victim",
        "the link target is untouched"
    );
    assert_eq!(fs::read(root.join("prefs.json")).unwrap(), b"new");
    assert!(!root.join("prefs.json.tmp").exists());

    // A stale regular temporary is replaced.
    fs::write(root.join("prefs.json.tmp"), b"stale").unwrap();
    write(&mut s, "/prefs.json", b"newer").unwrap();
    assert_eq!(fs::read(root.join("prefs.json")).unwrap(), b"newer");

    write(&mut s, "/repeater/acl", b"x").unwrap();
    let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(root.join("prefs.json")), 0o600);
    assert_eq!(mode(root.join("repeater")), 0o700);
    assert_eq!(mode(root.clone()), 0o700);
}

#[test]
fn write_at_overwrites_in_place_without_creating_or_truncating() {
    let t = Tmp::new("write-at");
    let mut d = DirStorage::new(t.0.join("v")).unwrap();
    let mut r = RamVolume::new();
    write(&mut d, "/f", b"abcdef").unwrap();
    block_now(r.write_atomic("/f", &mut SliceSource::new(b"abcdef"))).unwrap();
    macro_rules! check {
        ($s:expr) => {{
            let s = $s;
            assert_eq!(
                block_now(s.write_at("/nope", 0, b"x")),
                Err(StoreError::NotFound)
            );
            block_now(s.write_at("/f", 2, b"XY")).unwrap();
            let mut b = [0u8; 16];
            let n = block_now(s.read("/f", 0, &mut b)).unwrap();
            assert_eq!(&b[..n], b"abXYef", "no truncation");
            block_now(s.write_at("/f", 5, b"123")).unwrap();
            let n = block_now(s.read("/f", 0, &mut b)).unwrap();
            assert_eq!(&b[..n], b"abXYe123", "extends");
            assert_eq!(block_now(s.len("/nope")), Err(StoreError::NotFound));
        }};
    }
    check!(&mut d);
    check!(&mut r);
    // Paths cannot escape the volume.
    assert!(block_now(d.write_at("/../x", 0, b"x")).is_err());
}

#[test]
fn usage_reports_kib_used_and_total() {
    let t = Tmp::new("usage");
    let mut d = DirStorage::new(t.0.join("v")).unwrap();
    let mut r = RamVolume::new();
    for u in [block_now(d.usage()).unwrap(), block_now(r.usage()).unwrap()] {
        assert_eq!(
            (u.used_kb, u.total_kb),
            (0, em_host::storage::SIM_VOLUME_KB)
        );
    }
    write(&mut d, "/a", &[1; 1500]).unwrap();
    write(&mut d, "/repeater/acl", &[1; 600]).unwrap();
    block_now(r.write_atomic("/a", &mut SliceSource::new(&[1; 2100]))).unwrap();
    assert_eq!(block_now(d.usage()).unwrap().used_kb, 3);
    assert_eq!(block_now(r.usage()).unwrap().used_kb, 3);
}

#[test]
fn format_removes_adv_blobs_and_atomic_preference_is_configurable() {
    let t = Tmp::new("fmt-blobs");
    let mut d = DirStorage::new(t.0.join("v")).unwrap();
    write(&mut d, "/adv_blobs", &[0; 360]).unwrap();
    block_now(d.format()).unwrap();
    assert_eq!(block_now(d.len("/adv_blobs")), Err(StoreError::NotFound));
    assert!(!d.atomic_replace_preferred("/contacts3"));
    d.atomic_preferred = true;
    assert!(d.atomic_replace_preferred("/contacts3"));
    let mut r = RamVolume::new();
    assert!(!r.atomic_replace_preferred("/contacts3"));
    r.atomic_preferred = true;
    assert!(r.atomic_replace_preferred("/contacts3"));
}
