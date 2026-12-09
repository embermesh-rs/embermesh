//! Host tests: `LfsStore` over RAM flash with littlefs 2.0 and 2.1 volumes built on the spot
//! (never a real `/lfs` backup: that holds a private key).

use std::format;
use std::vec;
use std::vec::Vec;

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use embermesh::storage::{SliceSource, Storage, StoreError, WriteSource};

use super::volume::{FORMAT_DISK_VERSION, Probe, Volume};
use super::*;

type Int = RamBlockDevice<{ 16 * 4096 }>;
type Ext = RamBlockDevice<{ 12 * 4096 }>;
type Store = LfsStore<Int, Ext>;

const V20: u32 = 0x0002_0000;

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn put_file(s: &mut Store, path: &str, data: &[u8]) {
    block_on(s.write_atomic(path, &mut SliceSource::new(data))).unwrap();
}

fn get_file(s: &mut Store, path: &str) -> Result<Vec<u8>, StoreError> {
    let len = block_on(s.len(path))? as usize;
    let mut v = vec![0u8; len];
    let n = block_on(s.read(path, 0, &mut v))?;
    assert_eq!(n, len);
    Ok(v)
}

fn open_both() -> (Store, StoreReport) {
    LfsStore::open(Int::new(), Some(Ext::new()))
}

fn open_int() -> (LfsStore<Int, NoExt>, StoreReport) {
    LfsStore::open(Int::new(), None)
}

/// A volume formatted as `version` holding `files`.
fn volume_with<const N: usize>(version: u32, files: &[(&str, &[u8])]) -> RamBlockDevice<N> {
    let mut v = Volume::new(RamBlockDevice::<N>::new());
    v.format_as(version).unwrap();
    for (path, data) in files {
        let p = lfs_path(path).unwrap();
        v.with_fs(|fs| fs.write(&p, data)).unwrap();
    }
    v.into_device()
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// A source that yields `n` bytes of 0xA5.
struct Fill(usize);

impl WriteSource for Fill {
    fn next_chunk(&mut self, buf: &mut [u8]) -> usize {
        let n = self.0.min(buf.len());
        buf[..n].fill(0xA5);
        self.0 -= n;
        n
    }
}

#[test]
fn blank_internal_is_formatted_at_disk_2_1() {
    let (s, r) = open_int();
    assert_eq!(
        r,
        StoreReport {
            internal: VolumeHealth::FormattedBlank,
            ext: VolumeHealth::Absent,
            migrated: 0
        }
    );
    assert_eq!(s.adv_blob_slots(), 20);
    let (dev, ext) = s.into_devices();
    assert!(ext.is_none());
    assert_eq!(Volume::new(dev).disk_version(), Some(FORMAT_DISK_VERSION));
}

#[test]
fn probe_writes_nothing_and_reports_each_case() {
    let mut v = Volume::new(volume_with::<{ 16 * 4096 }>(V20, &[("/a", b"x")]));
    let (w, e) = (v.device().writes, v.device().erases);
    assert_eq!(v.probe(), Probe::Mountable);
    assert_eq!((v.device().writes, v.device().erases), (w, e));

    let mut blank = Volume::new(Int::new());
    assert_eq!(blank.probe(), Probe::Blank);
    assert_eq!((blank.device().writes, blank.device().erases), (0, 0));

    let mut junk = Int::new();
    junk.as_mut_slice()[5000] = 0x42;
    let mut junk = Volume::new(junk);
    assert_eq!(junk.probe(), Probe::Unmountable(-84));
}

#[test]
fn a_new_volume_refuses_writes_until_made_writable() {
    let mut v = Volume::new(volume_with::<{ 16 * 4096 }>(V20, &[]));
    let before = v.device().clone();
    let p = lfs_path("/f").unwrap();
    assert!(v.with_fs(|fs| fs.write(&p, b"hello")).is_err());
    assert_eq!(v.device(), &before);
    v.set_writable(true);
    v.with_fs(|fs| fs.write(&p, b"hello")).unwrap();
}

#[test]
fn file_round_trip_and_missing_file() {
    let (mut s, _) = open_both();
    assert_eq!(
        block_on(s.read("/prefs.json", 0, &mut [0; 4])),
        Err(StoreError::NotFound)
    );
    assert_eq!(block_on(s.len("/prefs.json")), Err(StoreError::NotFound));
    put_file(&mut s, "/prefs.json", b"{\"a\":1}");
    assert_eq!(block_on(s.len("/prefs.json")), Ok(7));
    assert_eq!(get_file(&mut s, "/prefs.json").unwrap(), b"{\"a\":1}");
    let mut buf = [0u8; 3];
    assert_eq!(block_on(s.read("/prefs.json", 2, &mut buf)), Ok(3));
    assert_eq!(&buf, b"a\":");
    assert_eq!(block_on(s.read("/prefs.json", 7, &mut buf)), Ok(0));
    assert_eq!(block_on(s.read("/prefs.json", 900, &mut buf)), Ok(0));
    assert_eq!(block_on(s.read("/prefs.json", 0, &mut [])), Ok(0));
    block_on(s.remove("/prefs.json")).unwrap();
    assert_eq!(block_on(s.remove("/prefs.json")), Err(StoreError::NotFound));
    assert_eq!(block_on(s.len("/prefs.json")), Err(StoreError::NotFound));
}

#[test]
fn write_atomic_creates_parent_directories_and_replaces() {
    let (mut s, _) = open_both();
    put_file(&mut s, "/repeater/acl", &pattern(900, 1));
    put_file(&mut s, "/repeater/acl", &pattern(100, 2));
    assert_eq!(get_file(&mut s, "/repeater/acl").unwrap(), pattern(100, 2));
    put_file(&mut s, "/repeater/regions2", b"r");
    assert_eq!(get_file(&mut s, "/repeater/regions2").unwrap(), b"r");
    // The temporary copy is gone.
    assert_eq!(
        block_on(s.len("/repeater/acl.tmp")),
        Err(StoreError::NotFound)
    );
}

#[test]
fn write_atomic_that_does_not_fit_keeps_the_old_file() {
    let (mut s, _) = open_int();
    put_file_int(&mut s, "/old", b"keep me");
    assert_eq!(
        block_on(s.write_atomic("/old", &mut Fill(300_000))),
        Err(StoreError::NoSpace)
    );
    assert_eq!(get_int(&mut s, "/old"), b"keep me");
    assert_eq!(block_on(s.len("/old.tmp")), Err(StoreError::NotFound));
    // Still usable afterwards.
    put_file_int(&mut s, "/old", b"new");
    assert_eq!(get_int(&mut s, "/old"), b"new");
}

fn put_file_int(s: &mut LfsStore<Int, NoExt>, path: &str, data: &[u8]) {
    block_on(s.write_atomic(path, &mut SliceSource::new(data))).unwrap();
}

fn get_int(s: &mut LfsStore<Int, NoExt>, path: &str) -> Vec<u8> {
    let len = block_on(s.len(path)).unwrap() as usize;
    let mut v = vec![0u8; len];
    assert_eq!(block_on(s.read(path, 0, &mut v)).unwrap(), len);
    v
}

#[test]
fn write_in_place_overwrites_and_truncates() {
    let (mut s, _) = open_both();
    block_on(s.write_in_place("/acl", &mut SliceSource::new(&pattern(500, 3)))).unwrap();
    assert_eq!(get_file(&mut s, "/acl").unwrap(), pattern(500, 3));
    block_on(s.write_in_place("/acl", &mut SliceSource::new(&pattern(40, 4)))).unwrap();
    assert_eq!(get_file(&mut s, "/acl").unwrap(), pattern(40, 4));
    block_on(s.write_in_place("/acl", &mut SliceSource::new(&pattern(600, 5)))).unwrap();
    assert_eq!(get_file(&mut s, "/acl").unwrap(), pattern(600, 5));
    // Empty source: an empty file.
    block_on(s.write_in_place("/acl", &mut SliceSource::new(&[]))).unwrap();
    assert_eq!(block_on(s.len("/acl")), Ok(0));
    block_on(s.write_in_place("/repeater/new", &mut SliceSource::new(b"z"))).unwrap();
    assert_eq!(get_file(&mut s, "/repeater/new").unwrap(), b"z");
}

/// A write that runs out of space part-way leaves the old file, also after a remount: littlefs
/// marks a file whose write failed as errored, so closing it commits nothing.
#[test]
fn write_in_place_failing_mid_drain_keeps_the_old_file_across_a_remount() {
    let (mut s, _) = open_int();
    let old = pattern(3000, 9);
    block_on(s.write_in_place("/acl", &mut SliceSource::new(&old))).unwrap();
    assert_eq!(
        block_on(s.write_in_place("/acl", &mut Fill(300_000))),
        Err(StoreError::NoSpace)
    );
    assert_eq!(get_int(&mut s, "/acl"), old);
    let (int, _) = s.into_devices();
    let (mut s, _) = LfsStore::<Int, NoExt>::open(int, None);
    assert_eq!(get_int(&mut s, "/acl"), old);
    // The volume is still writable.
    block_on(s.write_in_place("/acl", &mut SliceSource::new(b"new"))).unwrap();
    assert_eq!(get_int(&mut s, "/acl"), b"new");
}

/// A power cut (the device refuses every operation from the k-th on, whatever it is) at every
/// point of a contacts rewrite leaves the whole old file or the whole new one after a remount,
/// never a partial file, and the volume stays usable.
#[test]
fn write_in_place_power_cut_sweep_leaves_the_old_or_the_new_file() {
    let old = pattern(3000, 1);
    let new = pattern(5200, 2);
    let (mut s, _) = open_int();
    block_on(s.write_in_place("/contacts3", &mut SliceSource::new(&old))).unwrap();
    let (base, _) = s.into_devices();

    // How many device operations an uninterrupted rewrite takes.
    let (mut s, _) = LfsStore::<Int, NoExt>::open(base.clone(), None);
    let (w0, e0) = {
        let d = s.internal.vol.device();
        (d.writes, d.erases)
    };
    block_on(s.write_in_place("/contacts3", &mut SliceSource::new(&new))).unwrap();
    let total = {
        let d = s.internal.vol.device();
        (d.writes - w0) + (d.erases - e0)
    };
    assert!(
        total > 4,
        "the sweep needs a rewrite with several operations"
    );

    let (mut old_seen, mut new_seen) = (0, 0);
    for cut in 0..=total + 1 {
        let mut dev = base.clone();
        dev.fail_after = Some(cut);
        let (mut s, _) = LfsStore::<Int, NoExt>::open(dev, None);
        let r = block_on(s.write_in_place("/contacts3", &mut SliceSource::new(&new)));
        let (mut dev, _) = s.into_devices();
        dev.fail_after = None;
        let (mut s, _) = LfsStore::<Int, NoExt>::open(dev, None);
        let got = get_int(&mut s, "/contacts3");
        if got == old {
            old_seen += 1;
        } else if got == new {
            new_seen += 1;
        } else {
            panic!(
                "cut {cut}: a partial file of {} bytes (result {r:?})",
                got.len()
            );
        }
        if r.is_ok() {
            assert_eq!(got, new, "cut {cut}: Ok must mean the new file");
        }
        // Still writable after the cut.
        block_on(s.write_in_place("/contacts3", &mut SliceSource::new(b"again"))).unwrap();
        assert_eq!(get_int(&mut s, "/contacts3"), b"again", "cut {cut}");
    }
    assert!(
        old_seen > 0 && new_seen > 0,
        "the sweep must see both outcomes"
    );
}

#[test]
fn write_at_patches_in_place_without_truncating() {
    let (mut s, _) = open_both();
    assert_eq!(
        block_on(s.write_at("/adv_blobs", 0, b"x")),
        Err(StoreError::NotFound)
    );
    put_file(&mut s, "/adv_blobs", &[0u8; 540]);
    block_on(s.write_at("/adv_blobs", 180, &[7u8; 180])).unwrap();
    let f = get_file(&mut s, "/adv_blobs").unwrap();
    assert_eq!(f.len(), 540);
    assert!(f[..180].iter().all(|&b| b == 0));
    assert!(f[180..360].iter().all(|&b| b == 7));
    assert!(f[360..].iter().all(|&b| b == 0));
}

#[test]
fn patch_file_applies_every_piece_in_one_pass() {
    use embermesh::storage::Patch;
    let (mut s, _) = open_both();
    let none: [Patch<'_>; 0] = [];
    assert_eq!(
        block_on(s.patch_file(
            "/adv_blobs",
            &[Patch {
                offset: 0,
                data: b"x"
            }]
        )),
        Err(StoreError::NotFound)
    );
    // Several pieces, one of them across the 128-byte copy window and one at the very end.
    let base: Vec<u8> = (0..3600u32).map(|i| (i % 251) as u8).collect();
    put_file(&mut s, "/adv_blobs", &base);
    let (a, b, c) = ([1u8; 180], [2u8; 180], [3u8; 7]);
    let patches = [
        Patch {
            offset: 0,
            data: &a,
        },
        Patch {
            offset: 100,
            data: &[],
        },
        Patch {
            offset: 1170,
            data: &b,
        },
        Patch {
            offset: 3593,
            data: &c,
        },
    ];
    block_on(s.patch_file("/adv_blobs", &patches)).unwrap();
    let mut want = base.clone();
    want[..180].copy_from_slice(&a);
    want[1170..1350].copy_from_slice(&b);
    want[3593..].copy_from_slice(&c);
    assert_eq!(get_file(&mut s, "/adv_blobs").unwrap(), want);
    // A piece past the end is refused and the file stays as it was, with no temporary behind.
    let tail = [9u8; 10];
    let patches = [
        Patch {
            offset: 0,
            data: &tail,
        },
        Patch {
            offset: 3595,
            data: &tail,
        },
    ];
    assert!(block_on(s.patch_file("/adv_blobs", &patches)).is_err());
    assert_eq!(get_file(&mut s, "/adv_blobs").unwrap(), want);
    assert_eq!(block_on(s.len("/adv_blobs.tmp")), Err(StoreError::NotFound));
    // The same rule for one piece, and an empty list is nothing to do.
    assert_eq!(
        block_on(s.patch_file(
            "/adv_blobs",
            &[Patch {
                offset: 3599,
                data: &[1, 1]
            }]
        )),
        Err(StoreError::NoSpace)
    );
    assert_eq!(block_on(s.patch_file("/adv_blobs", &none)), Ok(()));
    assert_eq!(get_file(&mut s, "/adv_blobs").unwrap(), want);
    // One piece is a plain write_at.
    block_on(s.patch_file(
        "/adv_blobs",
        &[Patch {
            offset: 0,
            data: &[5, 5],
        }],
    ))
    .unwrap();
    assert_eq!(&get_file(&mut s, "/adv_blobs").unwrap()[..3], &[5, 5, 1]);
}

/// Block erases of the `/ext` device while `f` runs.
fn ext_erases(s: &mut Store, f: impl FnOnce(&mut Store)) -> u32 {
    let before = s.ext_mut().expect("ext").erases;
    f(s);
    s.ext_mut().expect("ext").erases - before
}

/// The reason `patch_file` exists: twelve changed records of `adv_blobs` cost twelve rewrites
/// as separate `write_at` calls and one rewrite as one pass, for the 20-slot file (one littlefs
/// block) and the 100-slot file (five).
#[test]
fn patch_file_is_one_rewrite_where_write_at_is_one_per_piece() {
    use embermesh::storage::Patch;
    for slots in [20usize, 100] {
        let (mut s, _) = open_both();
        put_file(&mut s, "/adv_blobs", &vec![0u8; slots * 180]);
        let recs: Vec<[u8; 180]> = (0..12).map(|i| [i as u8 + 1; 180]).collect();
        let at = |i: usize| (i * slots / 12 * 180) as u32;
        let separate = ext_erases(&mut s, |s| {
            for (i, r) in recs.iter().enumerate() {
                block_on(s.write_at("/adv_blobs", at(i), r)).unwrap();
            }
        });
        let patches: Vec<Patch<'_>> = recs
            .iter()
            .enumerate()
            .map(|(i, r)| Patch {
                offset: at(i),
                data: r,
            })
            .collect();
        let together = ext_erases(&mut s, |s| {
            block_on(s.patch_file("/adv_blobs", &patches)).unwrap()
        });
        std::println!(
            "{slots} slots: 12 write_at = {separate} erases, one patch_file = {together}"
        );
        assert!(together * 3 <= separate, "{together} vs {separate}");
        let f = get_file(&mut s, "/adv_blobs").unwrap();
        assert_eq!(f.len(), slots * 180);
        for (i, r) in recs.iter().enumerate() {
            let o = at(i) as usize;
            assert_eq!(&f[o..o + 180], r);
        }
    }
}

#[test]
fn bad_paths_are_refused() {
    let (mut s, _) = open_both();
    assert_eq!(block_on(s.len("relative")), Err(StoreError::Io));
    let long = format!("/{}", "a".repeat(200));
    assert_eq!(
        block_on(s.write_atomic(&long, &mut SliceSource::new(b"x"))),
        Err(StoreError::Io)
    );
    assert_eq!(block_on(s.len("/bad\0path")), Err(StoreError::Io));
}

#[test]
fn a_device_fault_is_an_io_error() {
    let (mut s, _) = open_both();
    s.internal.vol.device_mut().fail_after = Some(2);
    assert_eq!(
        block_on(s.write_atomic("/prefs.json", &mut SliceSource::new(&[1; 2000]))),
        Err(StoreError::Io)
    );
    s.internal.vol.device_mut().fail_after = None;
    put_file(&mut s, "/prefs.json", b"ok");
    assert_eq!(get_file(&mut s, "/prefs.json").unwrap(), b"ok");
}

#[test]
fn placement_follows_ext_and_atomic_preference() {
    let (mut s, r) = open_both();
    assert_eq!(r.ext, VolumeHealth::FormattedBlank);
    assert_eq!(s.adv_blob_slots(), 100);
    for p in ["/contacts3", "/channels2", "/adv_blobs"] {
        assert!(s.atomic_replace_preferred(p));
        put_file(&mut s, p, b"ext data");
    }
    for p in ["/prefs.json", "/_main.id", "/repeater/acl", "/new_prefs"] {
        assert!(!s.atomic_replace_preferred(p));
        put_file(&mut s, p, b"int data");
    }
    let (i, e) = s.into_devices();
    let mut iv = Volume::new(i);
    let mut ev = Volume::new(e.unwrap());
    for p in ["/contacts3", "/channels2", "/adv_blobs"] {
        let lp = lfs_path(p).unwrap();
        assert_eq!(iv.with_fs(|fs| Ok(fs.exists(&lp))), Ok(false));
        assert_eq!(ev.with_fs(|fs| Ok(fs.exists(&lp))), Ok(true));
    }
    for p in ["/prefs.json", "/_main.id", "/repeater/acl"] {
        let lp = lfs_path(p).unwrap();
        assert_eq!(iv.with_fs(|fs| Ok(fs.exists(&lp))), Ok(true));
        assert_eq!(ev.with_fs(|fs| Ok(fs.exists(&lp))), Ok(false));
    }
}

#[test]
fn without_ext_everything_is_internal_and_not_atomic() {
    let (mut s, _) = open_int();
    assert!(!s.atomic_replace_preferred("/contacts3"));
    put_file_int(&mut s, "/contacts3", b"c");
    assert_eq!(get_int(&mut s, "/contacts3"), b"c");
}

#[test]
fn usage_follows_the_contacts_volume() {
    let (mut s, _) = open_both();
    let before = block_on(s.usage()).unwrap();
    assert_eq!(before.total_kb, 12 * 4);
    put_file(&mut s, "/contacts3", &[9u8; 20_000]);
    let after = block_on(s.usage()).unwrap();
    assert!(after.used_kb >= before.used_kb + 20, "{before:?} {after:?}");
    let (mut i, _) = open_int();
    assert_eq!(block_on(i.usage()).unwrap().total_kb, 16 * 4);
}

#[test]
fn degraded_internal_misses_reads_and_discards_writes() {
    let mut junk = Int::new();
    junk.as_mut_slice()[5000] = 0x42;
    let image = junk.as_slice().to_vec();
    let (mut s, r) = LfsStore::<Int, NoExt>::open(junk, None);
    assert_eq!(
        r.internal,
        VolumeHealth::Degraded(DegradedWhy::Unmountable(-84))
    );
    assert_eq!(
        block_on(s.read("/prefs.json", 0, &mut [0; 8])),
        Err(StoreError::NotFound)
    );
    assert_eq!(block_on(s.len("/prefs.json")), Err(StoreError::NotFound));
    put_file_int(&mut s, "/prefs.json", b"lost");
    block_on(s.write_in_place("/acl", &mut SliceSource::new(b"lost"))).unwrap();
    block_on(s.write_at("/acl", 0, b"lost")).unwrap();
    block_on(s.remove("/acl")).unwrap();
    assert_eq!(block_on(s.usage()), Err(StoreError::Io));
    let (dev, _) = s.into_devices();
    assert_eq!(dev.as_slice(), &image[..]);
    assert_eq!((dev.writes, dev.erases), (0, 0));
}

#[test]
fn format_revives_a_degraded_volume() {
    let mut junk = Int::new();
    junk.as_mut_slice()[5000] = 0x42;
    let (mut s, _) = LfsStore::<Int, NoExt>::open(junk, None);
    block_on(s.format()).unwrap();
    assert_eq!(s.report().internal, VolumeHealth::Mounted);
    put_file_int(&mut s, "/prefs.json", b"back");
    assert_eq!(get_int(&mut s, "/prefs.json"), b"back");
    let (dev, _) = s.into_devices();
    assert_eq!(Volume::new(dev).disk_version(), Some(FORMAT_DISK_VERSION));
}

#[test]
fn sim_only_is_degraded_and_left_untouched() {
    let dev = volume_with::<{ 16 * 4096 }>(
        FORMAT_DISK_VERSION,
        &[("/SIM_ONLY", b""), ("/prefs.json", b"sim")],
    );
    let image = dev.as_slice().to_vec();
    let (mut s, r) = LfsStore::<Int, NoExt>::open(dev, None);
    assert_eq!(r.internal, VolumeHealth::Degraded(DegradedWhy::SimOnly));
    assert_eq!(block_on(s.len("/prefs.json")), Err(StoreError::NotFound));
    put_file_int(&mut s, "/prefs.json", b"x");
    let (dev, _) = s.into_devices();
    assert_eq!(dev.as_slice(), &image[..]);
}

#[test]
fn sim_only_format_revives_it() {
    let dev = volume_with::<{ 16 * 4096 }>(FORMAT_DISK_VERSION, &[("/SIM_ONLY", b"")]);
    let (mut s, _) = LfsStore::<Int, NoExt>::open(dev, None);
    block_on(s.format()).unwrap();
    put_file_int(&mut s, "/prefs.json", b"x");
    assert_eq!(s.report().internal, VolumeHealth::Mounted);
}

#[test]
fn sim_only_on_ext_is_not_special() {
    let ext = volume_with::<{ 12 * 4096 }>(FORMAT_DISK_VERSION, &[("/SIM_ONLY", b"")]);
    let (_, r) = LfsStore::<Int, Ext>::open(Int::new(), Some(ext));
    assert_eq!(r.ext, VolumeHealth::Mounted);
}

#[test]
fn degraded_ext_falls_back_to_internal() {
    let mut junk = Ext::new();
    junk.as_mut_slice()[100] = 1;
    let image = junk.as_slice().to_vec();
    let (mut s, r) = LfsStore::<Int, Ext>::open(Int::new(), Some(junk));
    assert_eq!(r.ext, VolumeHealth::Degraded(DegradedWhy::Unmountable(-84)));
    assert_eq!(s.adv_blob_slots(), 20);
    assert!(!s.atomic_replace_preferred("/contacts3"));
    put_file(&mut s, "/contacts3", b"on internal");
    assert_eq!(get_file(&mut s, "/contacts3").unwrap(), b"on internal");
    let (_, e) = s.into_devices();
    assert_eq!(e.unwrap().as_slice(), &image[..]);
}

#[test]
fn zephcore_volumes_keep_their_disk_version() {
    for version in [V20, FORMAT_DISK_VERSION] {
        let int = volume_with::<{ 16 * 4096 }>(version, &[("/prefs.json", b"zeph")]);
        let (mut s, r) = LfsStore::<Int, NoExt>::open(int, None);
        assert_eq!(r.internal, VolumeHealth::Mounted);
        assert_eq!(get_int(&mut s, "/prefs.json"), b"zeph");
        put_file_int(&mut s, "/prefs.json", b"rust");
        put_file_int(&mut s, "/repeater/acl", &pattern(5000, 9));
        block_on(s.write_in_place("/acl", &mut SliceSource::new(b"q"))).unwrap();
        let (dev, _) = s.into_devices();
        let mut v = Volume::new(dev);
        assert_eq!(v.disk_version(), Some(version));
        assert_eq!(v.probe(), Probe::Mountable);
    }
}

#[test]
fn migration_moves_internal_files_to_ext() {
    let contacts = pattern(2000, 1);
    let channels = pattern(700, 2);
    let blobs = pattern(20 * BLOB_REC, 3);
    let int = volume_with::<{ 16 * 4096 }>(
        V20,
        &[
            ("/contacts3", &contacts),
            ("/channels2", &channels),
            ("/adv_blobs", &blobs),
            ("/prefs.json", b"p"),
        ],
    );
    let (mut s, r) = LfsStore::<Int, Ext>::open(int, Some(Ext::new()));
    assert_eq!(r.migrated, 3);
    assert_eq!(r.ext, VolumeHealth::FormattedBlank);
    assert_eq!(get_file(&mut s, "/contacts3").unwrap(), contacts);
    assert_eq!(get_file(&mut s, "/channels2").unwrap(), channels);
    let b = get_file(&mut s, "/adv_blobs").unwrap();
    assert_eq!(b.len(), 100 * BLOB_REC);
    assert_eq!(b[..blobs.len()], blobs[..]);
    assert!(b[blobs.len()..].iter().all(|&x| x == 0));
    assert_eq!(get_file(&mut s, "/prefs.json").unwrap(), b"p");
    let (i, _) = s.into_devices();
    let mut iv = Volume::new(i);
    for p in EXT_FILES {
        let lp = lfs_path(p).unwrap();
        assert_eq!(iv.with_fs(|fs| Ok(fs.exists(&lp))), Ok(false), "{p}");
    }
}

#[test]
fn migration_keeps_the_ext_copy_and_drops_the_internal_duplicate() {
    let int = volume_with::<{ 16 * 4096 }>(
        V20,
        &[("/contacts3", b"old internal"), ("/channels2", b"chan int")],
    );
    let ext = volume_with::<{ 12 * 4096 }>(FORMAT_DISK_VERSION, &[("/contacts3", b"zephcore ext")]);
    let (mut s, r) = LfsStore::<Int, Ext>::open(int, Some(ext));
    assert_eq!(r.migrated, 1);
    assert_eq!(get_file(&mut s, "/contacts3").unwrap(), b"zephcore ext");
    assert_eq!(get_file(&mut s, "/channels2").unwrap(), b"chan int");
    let (i, _) = s.into_devices();
    let mut iv = Volume::new(i);
    let lp = lfs_path("/contacts3").unwrap();
    assert_eq!(iv.with_fs(|fs| Ok(fs.exists(&lp))), Ok(false));
}

#[test]
fn migration_reads_a_zephcore_ext_adv_blobs_file_as_is() {
    let blobs = pattern(100 * BLOB_REC, 8);
    let int = volume_with::<{ 16 * 4096 }>(FORMAT_DISK_VERSION, &[("/adv_blobs", &blobs[..3600])]);
    let ext = volume_with::<{ 12 * 4096 }>(FORMAT_DISK_VERSION, &[("/adv_blobs", &blobs)]);
    let (mut s, r) = LfsStore::<Int, Ext>::open(int, Some(ext));
    assert_eq!(r.migrated, 0);
    assert_eq!(get_file(&mut s, "/adv_blobs").unwrap(), blobs);
}

#[test]
fn migration_is_skipped_when_a_volume_is_degraded() {
    let int = volume_with::<{ 16 * 4096 }>(V20, &[("/contacts3", b"c")]);
    let mut junk = Ext::new();
    junk.as_mut_slice()[7] = 1;
    let (mut s, r) = LfsStore::<Int, Ext>::open(int, Some(junk));
    assert_eq!(r.migrated, 0);
    assert_eq!(get_file(&mut s, "/contacts3").unwrap(), b"c");

    let sim = volume_with::<{ 16 * 4096 }>(V20, &[("/SIM_ONLY", b""), ("/contacts3", b"c")]);
    let (_, r) = LfsStore::<Int, Ext>::open(sim, Some(Ext::new()));
    assert_eq!(r.migrated, 0);
}

#[test]
fn migration_that_does_not_fit_leaves_the_internal_file() {
    let big = pattern(30_000, 4);
    let int = volume_with::<{ 16 * 4096 }>(V20, &[("/contacts3", &big)]);
    // Eight blocks, two of them the superblock pair: 30 000 bytes cannot fit.
    let (s, r) =
        LfsStore::<Int, RamBlockDevice<{ 8 * 4096 }>>::open(int, Some(RamBlockDevice::new()));
    assert_eq!(r.migrated, 0);
    // The file stays on the internal volume and no partial copy is left on /ext.
    let (i, e) = s.into_devices();
    let lp = lfs_path("/contacts3").unwrap();
    assert_eq!(Volume::new(i).with_fs(|fs| Ok(fs.exists(&lp))), Ok(true));
    let tmp = lfs_path("/contacts3.tmp").unwrap();
    let mut ev = Volume::new(e.unwrap());
    assert_eq!(
        ev.with_fs(|fs| Ok(fs.exists(&lp) || fs.exists(&tmp))),
        Ok(false)
    );
}

#[test]
fn format_wipes_both_volumes_and_the_secret_bytes() {
    let secret = [0xC3u8; 64];
    let (mut s, _) = open_both();
    put_file(&mut s, "/_main.id", &secret);
    put_file(&mut s, "/contacts3", &secret);
    block_on(s.format()).unwrap();
    assert_eq!(block_on(s.len("/_main.id")), Err(StoreError::NotFound));
    assert_eq!(block_on(s.len("/contacts3")), Err(StoreError::NotFound));
    let (i, e) = s.into_devices();
    let e = e.unwrap();
    assert!(!contains(i.as_slice(), &secret));
    assert!(!contains(e.as_slice(), &secret));
    assert_eq!(Volume::new(i).disk_version(), Some(FORMAT_DISK_VERSION));
    assert_eq!(Volume::new(e).disk_version(), Some(FORMAT_DISK_VERSION));
}

#[test]
fn a_failed_format_reports_io() {
    let (mut s, _) = open_both();
    put_file(&mut s, "/prefs.json", b"x");
    s.internal.vol.device_mut().fail_after = Some(1);
    assert_eq!(block_on(s.format()), Err(StoreError::Io));
}

#[test]
fn blank_check_sees_a_single_stray_byte() {
    let mut d = Int::new();
    let last = d.as_slice().len() - 1;
    d.as_mut_slice()[last] = 0xFE;
    let mut v = Volume::new(d);
    assert_eq!(v.is_blank(), Ok(false));
    assert_eq!(Volume::new(Int::new()).is_blank(), Ok(true));
}

#[test]
fn superblock_versions_parse() {
    use super::superblock::{disk_version, mountable};
    for version in [V20, FORMAT_DISK_VERSION] {
        let dev = volume_with::<{ 16 * 4096 }>(version, &[]);
        let s = dev.as_slice();
        assert_eq!(disk_version(&s[..64], &s[4096..4160]), Some(version));
    }
    assert_eq!(disk_version(&[0xFF; 64], &[0xFF; 64]), None);
    assert_eq!(disk_version(&[], &[]), None);
    assert!(mountable(V20) && mountable(FORMAT_DISK_VERSION));
    assert!(!mountable(0x0002_0002) && !mountable(0x0001_0001) && !mountable(0x0003_0000));
}

// ---- T1 contacts3 rewrite on a nearly full 32-block internal volume ----

type T1Dev = RamBlockDevice<{ 32 * 4096 }>;
const REC: usize = 152;

/// A volume shaped like the Heltec T1 backup (32 blocks, same file sizes, synthetic bytes).
fn t1_volume(contacts: usize) -> Volume<T1Dev> {
    let mut v = Volume::new(T1Dev::new());
    v.format_as(FORMAT_DISK_VERSION).unwrap();
    let files: [(&str, usize); 7] = [
        ("/_main.id", 96),
        ("/_zc_init", 0),
        ("/adv_blobs", 3600),
        ("/channels2", 2720),
        ("/contacts3", contacts * REC),
        ("/new_prefs", 174),
        ("/prefs.json", 697),
    ];
    for (path, n) in files {
        let p = lfs_path(path).unwrap();
        v.with_fs(|fs| fs.write(&p, &pattern(n, 7))).unwrap();
    }
    v
}

/// The T1 image (323 contacts = 12 blocks, 12 blocks free) cannot rewrite `contacts3` with one
/// more contact as a single file: littlefs copy-on-write needs the new file's blocks plus a
/// spare. The guard, given that single-file layout, refuses the add; the split layout (after
/// the migration) has room for it.
#[test]
fn t1_contacts3_grow_by_one_fails_but_the_room_check_refuses_the_add_first() {
    // The 128 KiB images are copied by value in a debug build; give the test a big stack.
    let (r, room) = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(|| {
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(t1_volume(323).into_device(), None);
            let room = block_on(s.free_blocks("/contacts3"));
            (
                block_on(s.write_in_place("/contacts3", &mut Fill(324 * REC))),
                room,
            )
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(r, Err(StoreError::NoSpace));
    let free = room.unwrap().expect("a block-limited volume");
    assert_eq!((free.free, free.block_size), (12, 4096));
    let mut single = ContactsLayout::default();
    single.records[0] = 323;
    let max = max_saveable_contacts(free.free, free.block_size, &single);
    // Neither the 323 already held nor the 324th may be added before the migration.
    assert!(323 >= max);
}

/// On an empty volume the guard allows exactly the contacts whose split layout fits.
#[test]
fn free_blocks_matches_the_threshold_formula() {
    on_big_stack(|| {
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(T1Dev::new(), None);
        let free = block_on(s.free_blocks("/contacts3")).unwrap().unwrap();
        let mut layout = ContactsLayout::default();
        let max = max_saveable_contacts(free.free, free.block_size, &layout);
        assert!(contacts_peak_blocks(max, free.block_size) <= free.free);
        let list = people(0..max);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        assert_eq!(
            save_people(&mut store, &mut layout, &list),
            Ok(u32::try_from(max).unwrap())
        );
        assert_eq!(load_people(&mut store), list);
    });
}

/// Shrinking `contacts3` from 323 to 283 contacts (11 blocks, below the `max_saveable_contacts`
/// cap of 294) must save, but `write_in_place` overwrites from offset 0 and then `set_len`s:
/// the truncate flushes the old tail into new blocks, so the save needs a whole second copy
/// and fails with `NoSpace` at any smaller size (even 100 contacts). Opening with truncate
/// (new content only, old blocks released at sync) fits.
#[test]
fn t1_contacts3_shrink_to_283_in_place_succeeds() {
    let r = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(|| {
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(t1_volume(323).into_device(), None);
            block_on(s.write_in_place("/contacts3", &mut Fill(283 * REC)))
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(r, Ok(()), "283-contact shrink failed");
}

// ---- truncate and the split contacts layout on littlefs ----

use embermesh::datastore::{
    CONTACTS_HEAD_SLOTS, CompanionStore, ContactRecord, ContactsLayout, contacts_peak_blocks,
    max_saveable_contacts,
};
use embermesh::prefs::BuildDefaults;

fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

fn free_int<D: BlockDevice>(s: &mut LfsStore<D, NoExt>) -> u32 {
    block_on(s.free_blocks("/contacts3")).unwrap().unwrap().free
}

/// Truncating down on a freshly opened file only moves the file's head pointer: it releases
/// the blocks past the new end, copies none, and works on a volume with no free block left.
/// The split contacts migration relies on this.
#[test]
fn truncate_down_copies_no_block_and_needs_no_free_space() {
    let (mut s, _) = open_int();
    let data = pattern(5 * 4000, 3);
    block_on(s.write_in_place("/big", &mut SliceSource::new(&data))).unwrap();
    // Fill the volume until a one-block write no longer fits.
    let mut n = 0;
    while block_on(s.write_in_place(&format!("/fill{n}"), &mut Fill(4000))).is_ok() {
        n += 1;
    }
    let before = free_int(&mut s);
    assert!(before <= 1, "volume full ({before} free)");
    // A fresh mount, as every operation does.
    let (int, _) = s.into_devices();
    let (mut s, _) = LfsStore::<Int, NoExt>::open(int, None);
    block_on(s.truncate("/big", 8000)).unwrap();
    let after = free_int(&mut s);
    // 20,000 bytes take 5 blocks, 8,000 take 2.
    assert_eq!(
        after,
        before + 3,
        "exactly the blocks past the new end are released"
    );
    assert_eq!(get_int(&mut s, "/big"), &data[..8000]);
    // Down to nothing, then refusals.
    block_on(s.truncate("/big", 0)).unwrap();
    assert_eq!(block_on(s.len("/big")), Ok(0));
    assert_eq!(
        block_on(s.truncate("/big", 1)),
        Err(StoreError::Io),
        "no growth"
    );
    assert_eq!(block_on(s.truncate("/none", 0)), Err(StoreError::NotFound));
    let (int, _) = s.into_devices();
    let (mut s, _) = LfsStore::<Int, NoExt>::open(int, None);
    assert_eq!(block_on(s.len("/big")), Ok(0));
}

/// A power cut at every device operation of a truncate leaves the old or the new length.
#[test]
fn truncate_power_cut_sweep_leaves_the_old_or_the_new_file() {
    let old = pattern(5 * 4000, 4);
    let (mut s, _) = open_int();
    block_on(s.write_in_place("/c", &mut SliceSource::new(&old))).unwrap();
    let (base, _) = s.into_devices();
    let (mut s, _) = LfsStore::<Int, NoExt>::open(base.clone(), None);
    let (w0, e0) = {
        let d = s.internal.vol.device();
        (d.writes, d.erases)
    };
    block_on(s.truncate("/c", 4100)).unwrap();
    let total = {
        let d = s.internal.vol.device();
        (d.writes - w0) + (d.erases - e0)
    };
    assert!(total >= 1);
    for cut in 0..=total {
        let mut dev = base.clone();
        dev.fail_after = Some(cut);
        let (mut s, _) = LfsStore::<Int, NoExt>::open(dev, None);
        let r = block_on(s.truncate("/c", 4100));
        let (mut dev, _) = s.into_devices();
        dev.fail_after = None;
        let (mut s, _) = LfsStore::<Int, NoExt>::open(dev, None);
        let got = get_int(&mut s, "/c");
        assert!(
            got == old || got == old[..4100],
            "cut {cut}: {} bytes",
            got.len()
        );
        if r.is_ok() {
            assert_eq!(got.len(), 4100, "cut {cut}");
        }
    }
}

/// Contact `i`: a distinct key, a persisted kind.
fn person(i: usize) -> ContactRecord {
    let mut b = [0u8; REC];
    for (k, x) in b.iter_mut().enumerate() {
        *x = (k as u8).wrapping_mul(13) ^ 0x3C;
    }
    b[..4].copy_from_slice(&u32::try_from(i).unwrap().to_le_bytes());
    b[64] = 1; // ADV_TYPE_CHAT
    ContactRecord::from_bytes(&b)
}

fn people(r: core::ops::Range<usize>) -> Vec<ContactRecord> {
    r.map(person).collect()
}

fn save_people<S: Storage>(
    s: &mut CompanionStore<S>,
    l: &mut ContactsLayout,
    list: &[ContactRecord],
) -> Result<u32, StoreError> {
    block_on(s.save_contacts(l, |i| list.get(i as usize).cloned()))
}

fn load_people<S: Storage>(s: &mut CompanionStore<S>) -> Vec<ContactRecord> {
    let mut got: Vec<ContactRecord> = Vec::new();
    let mut l = ContactsLayout::default();
    block_on(s.load_contacts(&mut l, |c| {
        if !got.iter().any(|g| g.pub_key == c.pub_key) {
            got.push(c);
        }
        true
    }))
    .unwrap();
    got
}

/// The fullest real T1 volume: the T1 files, a `/repeater/` directory left from a repeater
/// image (own metadata pair, identity and prefs), and `lost` blocks taken by a filler file
/// (littlefs expands the superblock after many commits and keeps 2 more blocks for good;
/// `lost * 4000` bytes take exactly `lost` blocks with the CTZ pointers).
/// `contacts3` holds `zephcore` contacts in ZephCore's single file.
fn worst_t1_volume(zephcore: usize, lost: usize) -> T1Dev {
    let mut v = t1_volume(0);
    let list = people(0..zephcore);
    let head: Vec<u8> = list.iter().flat_map(ContactRecord::to_bytes).collect();
    v.with_fs(|fs| {
        fs.create_dir(littlefs2::path!("/repeater"))?;
        fs.write(littlefs2::path!("/repeater/_main.id"), &pattern(96, 1))?;
        fs.write(littlefs2::path!("/repeater/prefs.json"), &pattern(700, 2))?;
        fs.write(littlefs2::path!("/contacts3"), &head)?;
        if lost > 0 {
            fs.write(littlefs2::path!("/lost"), &pattern(lost * 4000, 3))?;
        }
        Ok(())
    })
    .unwrap();
    v.into_device()
}

/// Brings a ZephCore T1 volume with 340 contacts on the fullest layout to 350 and then 352
/// contacts one at a time (boot: migrate, load; then a save after each add), checking the
/// guard at every step and measuring how many more blocks could be lost with 352 contacts
/// before a head rewrite (the largest replace) fails.
#[test]
fn worst_t1_volume_imports_and_grows_to_352_contacts() {
    let report = on_big_stack(|| {
        // Blocks in use without contacts (superblock pair included): at least the 7 of the
        // measured T1 dump, plus 4 for `/repeater/` and the 2 lost ones.
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(worst_t1_volume(0, 2), None);
        let fixed = 32 - free_int(&mut s);
        assert!(
            fixed >= 7 + 4 + 2,
            "at least the measured worst overhead ({fixed})"
        );

        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(worst_t1_volume(340, 2), None);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        let mut layout = ContactsLayout::default();
        block_on(store.migrate_contacts(&mut layout)).unwrap();
        let mut list = Vec::new();
        block_on(store.load_contacts(&mut layout, |c| {
            list.push(c);
            true
        }))
        .unwrap();
        assert_eq!(list, people(0..340));
        let mut free_at = Vec::new();
        for n in 340..352 {
            let free = free_int(store.storage());
            let guard = max_saveable_contacts(free, 4096, &layout);
            assert!(
                guard > n,
                "guard {guard} refuses contact {} ({free} free)",
                n + 1
            );
            list.push(person(n));
            assert_eq!(
                save_people(&mut store, &mut layout, &list),
                Ok(u32::try_from(n + 1).unwrap())
            );
            free_at.push((n + 1, free_int(store.storage())));
        }
        // The guard still allows 352 when 352 are held.
        let free = free_int(store.storage());
        let guard = max_saveable_contacts(free, 4096, &layout);
        assert!(guard >= 352, "guard {guard} at 352 ({free} free)");
        assert_eq!(load_people(&mut store), list);
        // Remove slot 0: every file is rewritten, the head first.
        list.remove(0);
        save_people(&mut store, &mut layout, &list).unwrap();
        assert_eq!(load_people(&mut store), list);
        list.insert(0, person(0));
        save_people(&mut store, &mut layout, &list).unwrap();
        let steady = free_int(store.storage());

        // Margin: extra lost blocks with which 352 contacts still save a head change.
        let mut margin = 0;
        for extra in 1..8 {
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(worst_t1_volume(340, 2 + extra), None);
            let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
            let mut layout = ContactsLayout::default();
            if block_on(store.migrate_contacts(&mut layout)).is_err() {
                break;
            }
            let mut l = people(0..352);
            if save_people(&mut store, &mut layout, &l).is_err() {
                break;
            }
            l[0] = person(9999);
            if save_people(&mut store, &mut layout, &l).is_err() {
                break;
            }
            assert_eq!(load_people(&mut store), l);
            margin = extra;
        }
        (fixed, free_at, steady, margin)
    });
    let (fixed, free_at, steady, margin) = report;
    std::println!(
        "worst T1: fixed {fixed} blocks; free after save {free_at:?}; free at 352 {steady}; \
         head of {CONTACTS_HEAD_SLOTS} slots, peak {}; extra lost blocks a 352 head rewrite \
         survives: {margin}",
        contacts_peak_blocks(352, 4096)
    );
    assert!(margin >= 1, "352 contacts must save with a block to spare");
}
