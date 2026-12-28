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
/// spare. This is why contacts are chunk files (ZephCore GH #131).
#[test]
fn t1_contacts3_grow_by_one_fails_as_a_single_file() {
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
    CompanionStore, ContactRecord, MIG_MARK_OURS, contacts_chunk_path, is_contacts_path,
    max_saveable_contacts, paths,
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

// ---- contacts as chunk files on littlefs ----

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
    list: &[ContactRecord],
) -> Result<u32, StoreError> {
    block_on(s.save_contacts(|i| list.get(i as usize).cloned()))
}

/// Loads as the role does: a key already held is skipped, so the first copy wins.
fn load_people<S: Storage>(s: &mut CompanionStore<S>) -> Vec<ContactRecord> {
    let mut got: Vec<ContactRecord> = Vec::new();
    block_on(s.load_contacts(|c| {
        if !got.iter().any(|g| g.pub_key == c.pub_key) {
            got.push(c);
        }
        true
    }))
    .unwrap();
    got
}

fn records(list: &[ContactRecord]) -> Vec<u8> {
    list.iter().flat_map(ContactRecord::to_bytes).collect()
}

/// The fullest real T1 volume: the T1 files, a `/repeater/` directory left from a repeater
/// image (own metadata pair, identity and prefs), and `lost` blocks taken by a filler file
/// (littlefs expands the superblock after many commits and keeps 2 more blocks for good;
/// `lost * 4000` bytes take exactly `lost` blocks with the CTZ pointers).
/// `contacts3` holds `zephcore` contacts in ZephCore's single file.
fn worst_t1_volume(zephcore: usize, lost: usize) -> T1Dev {
    let mut v = t1_volume(0);
    let head = records(&people(0..zephcore));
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

fn chunk_count(s: &mut LfsStore<T1Dev, NoExt>) -> u32 {
    block_on(CompanionStore::new(s, BuildDefaults::default()).contacts_chunk_count()).unwrap()
}

/// Brings a ZephCore T1 volume with 340 contacts on the fullest layout to 352 contacts one at
/// a time (boot: migrate, load; then a save after each add), checking the room guard at every
/// step, then edits, removals and a reboot; the free blocks never run out.
#[test]
fn worst_t1_volume_migrates_and_grows_to_352_contacts() {
    on_big_stack(|| {
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(worst_t1_volume(340, 2), None);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        block_on(store.migrate_contacts()).unwrap();
        assert_eq!(
            block_on(store.storage().len("/contacts3")),
            Err(StoreError::NotFound)
        );
        assert_eq!(
            block_on(store.storage().len("/contacts3.mig")),
            Err(StoreError::NotFound)
        );
        let mut list = load_people(&mut store);
        assert_eq!(list, people(0..340));
        for n in 340..352 {
            let free = free_int(store.storage());
            let held = block_on(store.contacts_chunk_count()).unwrap();
            let guard = max_saveable_contacts(free, 4096, held);
            assert!(
                guard > n,
                "guard {guard} refuses contact {} ({free} free)",
                n + 1
            );
            list.push(person(n));
            assert_eq!(
                save_people(&mut store, &list),
                Ok(u32::try_from(n + 1).unwrap())
            );
        }
        assert_eq!(load_people(&mut store), list);
        // Remove the first one: every chunk is rewritten, front to back.
        list.remove(0);
        save_people(&mut store, &list).unwrap();
        assert_eq!(load_people(&mut store), list);
        // Change one in the middle: one chunk.
        list[200] = person(9999);
        save_people(&mut store, &list).unwrap();
        assert_eq!(load_people(&mut store), list);
        // The same save again writes nothing.
        let dev = store.storage().internal.vol.device().clone();
        let (w, e) = (dev.writes, dev.erases);
        save_people(&mut store, &list).unwrap();
        let dev = store.storage().internal.vol.device();
        assert_eq!((dev.writes, dev.erases), (w, e));
    });
}

/// The guard allows exactly the contacts a save can write: on an empty volume the most it
/// allows saves and loads back.
#[test]
fn room_guard_matches_what_a_save_can_write() {
    on_big_stack(|| {
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(t1_volume(0).into_device(), None);
        let free = block_on(s.free_blocks("/contacts3")).unwrap().unwrap();
        let max = max_saveable_contacts(free.free, free.block_size, 0);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        let list = people(0..max);
        assert_eq!(
            save_people(&mut store, &list),
            Ok(u32::try_from(max).unwrap())
        );
        assert_eq!(load_people(&mut store), list);
        assert_eq!(free_int(store.storage()), 2);
        assert_eq!(
            block_on(store.contacts_chunk_count()),
            Ok(u32::try_from(max.div_ceil(26)).unwrap())
        );
        // One more chunk would leave no copy block.
        let free = free_int(store.storage());
        assert_eq!(
            max_saveable_contacts(free, 4096, u32::try_from(max.div_ceil(26)).unwrap()),
            max
        );
    });
}

/// A power cut at every device operation of the migration of a single ZephCore file: after
/// the cut and a reboot the load returns every contact once, and finishing the migration
/// leaves exactly the chunks.
#[test]
fn migration_power_cut_sweep_on_littlefs() {
    on_big_stack(|| {
        let list = people(0..120);
        let mut v = t1_volume(0);
        v.with_fs(|fs| fs.write(littlefs2::path!("/contacts3"), &records(&list)))
            .unwrap();
        let base = v.into_device();
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(base.clone(), None);
        let (w0, e0) = {
            let d = s.internal.vol.device();
            (d.writes, d.erases)
        };
        block_on(CompanionStore::new(&mut s, BuildDefaults::default()).migrate_contacts()).unwrap();
        let total = {
            let d = s.internal.vol.device();
            (d.writes - w0) + (d.erases - e0)
        };
        assert!(total > 10);
        let step = (total / 150).max(1);
        let mut cut = 0;
        while cut <= total {
            let mut dev = base.clone();
            dev.fail_after = Some(cut);
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(dev, None);
            let _ =
                block_on(CompanionStore::new(&mut s, BuildDefaults::default()).migrate_contacts());
            let (mut dev, _) = s.into_devices();
            dev.fail_after = None;
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(dev, None);
            let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
            let mut got = Vec::new();
            block_on(store.load_contacts(|c| {
                got.push(c);
                true
            }))
            .unwrap();
            assert_eq!(got, list, "cut {cut}: load before finishing");
            block_on(store.migrate_contacts()).unwrap();
            assert_eq!(load_people(&mut store), list, "cut {cut}: after");
            assert_eq!(
                block_on(store.storage().len("/contacts3")),
                Err(StoreError::NotFound)
            );
            assert_eq!(
                block_on(store.storage().len("/contacts3.mig")),
                Err(StoreError::NotFound)
            );
            assert_eq!(block_on(store.contacts_chunk_count()), Ok(5), "cut {cut}");
            cut += step;
        }
    });
}

/// A power cut at every device operation of a save that removes a contact near the front (every
/// chunk shifts): the load returns every remaining contact, and the removed one at most once
/// more (it is dropped from the list when the next save runs).
#[test]
fn save_power_cut_sweep_on_littlefs() {
    on_big_stack(|| {
        let old = people(0..200);
        let mut new = old.clone();
        new.remove(3);
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(t1_volume(0).into_device(), None);
        save_people(
            &mut CompanionStore::new(&mut s, BuildDefaults::default()),
            &old,
        )
        .unwrap();
        let (base, _) = s.into_devices();
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(base.clone(), None);
        let (w0, e0) = {
            let d = s.internal.vol.device();
            (d.writes, d.erases)
        };
        save_people(
            &mut CompanionStore::new(&mut s, BuildDefaults::default()),
            &new,
        )
        .unwrap();
        let total = {
            let d = s.internal.vol.device();
            (d.writes - w0) + (d.erases - e0)
        };
        let step = (total / 150).max(1);
        let mut cut = 0;
        while cut <= total {
            let mut dev = base.clone();
            dev.fail_after = Some(cut);
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(dev, None);
            let _ = save_people(
                &mut CompanionStore::new(&mut s, BuildDefaults::default()),
                &new,
            );
            let (mut dev, _) = s.into_devices();
            dev.fail_after = None;
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(dev, None);
            let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
            let mut got = load_people(&mut store);
            if let Some(i) = got.iter().position(|c| *c == person(3)) {
                got.remove(i);
            }
            assert_eq!(got, new, "cut {cut}");
            save_people(&mut store, &new).unwrap();
            assert_eq!(load_people(&mut store), new, "cut {cut}: resave");
            cut += step;
        }
    });
}

/// The split layout of earlier development builds (a 107-record head, 26-record overflow files,
/// its own 11-byte marker) is converted on the first boot, on a full-size volume, losing and
/// duplicating nothing, and the old files are gone.
#[test]
fn the_earlier_split_layout_is_converted() {
    on_big_stack(|| {
        let list = people(0..350);
        let mut v = t1_volume(0);
        v.with_fs(|fs| {
            fs.write(littlefs2::path!("/contacts3"), &records(&list[..107]))?;
            for j in 0..10 {
                let lo = 107 + 26 * j;
                let hi = (lo + 26).min(350);
                let path =
                    PathBuf::try_from(std::format!("/contacts3.{}", j + 1).as_str()).unwrap();
                fs.write(&path, &records(&list[lo..hi]))?;
            }
            // 11 bytes: a stale marker of the old layout.
            fs.write(
                littlefs2::path!("/contacts3.mig"),
                &[0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            )
        })
        .unwrap();
        // The volume is as full as a real T1 with 350 contacts in the old layout allows.
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(v.into_device(), None);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        assert_eq!(
            load_people(&mut store),
            list,
            "readable before the conversion"
        );
        block_on(store.migrate_contacts()).unwrap();
        assert_eq!(load_people(&mut store), list);
        assert_eq!(block_on(store.contacts_chunk_count()), Ok(14));
        for p in [
            "/contacts3",
            "/contacts3.mig",
            "/contacts3.1",
            "/contacts3.10",
        ] {
            assert_eq!(
                block_on(store.storage().len(p)),
                Err(StoreError::NotFound),
                "{p}"
            );
        }
        assert_eq!(
            get_int_len(store.storage(), &contacts_chunk_path(13)),
            (350 - 13 * 26) * REC
        );
    });
}

fn get_int_len(s: &mut LfsStore<T1Dev, NoExt>, path: &str) -> usize {
    block_on(s.len(path)).unwrap() as usize
}

/// Power cuts at every device operation of the conversion of the earlier split layout.
#[test]
fn split_layout_conversion_power_cut_sweep() {
    on_big_stack(|| {
        let list = people(0..140);
        let mut v = t1_volume(0);
        v.with_fs(|fs| {
            fs.write(littlefs2::path!("/contacts3"), &records(&list[..107]))?;
            fs.write(littlefs2::path!("/contacts3.1"), &records(&list[107..133]))?;
            fs.write(littlefs2::path!("/contacts3.2"), &records(&list[133..]))
        })
        .unwrap();
        let base = v.into_device();
        let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(base.clone(), None);
        let (w0, e0) = {
            let d = s.internal.vol.device();
            (d.writes, d.erases)
        };
        block_on(CompanionStore::new(&mut s, BuildDefaults::default()).migrate_contacts()).unwrap();
        let total = {
            let d = s.internal.vol.device();
            (d.writes - w0) + (d.erases - e0)
        };
        let step = (total / 150).max(1);
        let mut cut = 0;
        while cut <= total {
            let mut dev = base.clone();
            dev.fail_after = Some(cut);
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(dev, None);
            let _ =
                block_on(CompanionStore::new(&mut s, BuildDefaults::default()).migrate_contacts());
            let (mut dev, _) = s.into_devices();
            dev.fail_after = None;
            let (mut s, _) = LfsStore::<T1Dev, NoExt>::open(dev, None);
            let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
            assert_eq!(load_people(&mut store), list, "cut {cut}: before finishing");
            block_on(store.migrate_contacts()).unwrap();
            assert_eq!(load_people(&mut store), list, "cut {cut}: after");
            assert_eq!(chunk_count(&mut s), 6, "cut {cut}");
            for p in [
                "/contacts3",
                "/contacts3.mig",
                "/contacts3.1",
                "/contacts3.2",
            ] {
                assert_eq!(
                    block_on(s.len(p)),
                    Err(StoreError::NotFound),
                    "cut {cut} {p}"
                );
            }
            cut += step;
        }
    });
}

/// An unrecognised marker is told apart from ours and ZephCore's by its length.
#[test]
fn marker_lengths_tell_the_three_markers_apart() {
    let (mut s, _) = open_int();
    assert_eq!(contacts_converting(&mut s.internal), Ok(false));
    for (bytes, converting) in [
        (&b""[..], true),
        (&MIG_MARK_OURS[..], true),
        (&[0u8; 11][..], false),
        (&b"EMC2"[..], false),
        (&b"x"[..], false),
    ] {
        put_file_int(&mut s, paths::CONTACTS_MIG, bytes);
        assert_eq!(
            contacts_converting(&mut s.internal),
            Ok(converting),
            "{bytes:?}"
        );
    }
}

/// With a usable `/ext` the contacts follow ZephCore's `migrateToExternalFS`: chunks are copied
/// highest first and the internal files removed; a single file is copied whole; where `/ext`
/// already has contacts the internal ones are dropped; every chunk name and `.tmp` goes to
/// `/ext` too.
#[test]
fn contacts_move_to_ext_as_chunks_or_a_single_file() {
    let list = people(0..60);
    // Chunks on /lfs.
    let (mut s, _) = open_int();
    save_people(
        &mut CompanionStore::new(&mut s, BuildDefaults::default()),
        &list,
    )
    .unwrap();
    let (int, _) = s.into_devices();
    let (mut s, r) = Store::open(int, Some(Ext::new()));
    assert_eq!(r.migrated, 1);
    assert!(is_contacts_path("/contacts3.001.tmp") && !is_contacts_path("/contacts30"));
    let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
    assert_eq!(load_people(&mut store), list);
    let lp = lfs_path("/contacts3.000").unwrap();
    assert!(!s.internal.vol.with_fs(|fs| Ok(fs.exists(&lp))).unwrap());
    assert!(
        s.ext
            .as_mut()
            .unwrap()
            .vol
            .with_fs(|fs| Ok(fs.exists(&lp)))
            .unwrap()
    );
    // A single file with an older firmware's stale chunk beside it, on /lfs.
    let int = volume_with::<{ 16 * 4096 }>(
        FORMAT_DISK_VERSION,
        &[
            ("/contacts3", &records(&list)),
            ("/contacts3.000", b"stale"),
        ],
    );
    let (mut s, r) = Store::open(int, Some(Ext::new()));
    assert_eq!(r.migrated, 1);
    let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
    block_on(store.migrate_contacts()).unwrap();
    assert_eq!(load_people(&mut store), list);
    assert!(!s.internal.vol.with_fs(|fs| Ok(fs.exists(&lp))).unwrap());
}

// ---- contacts that are mid-conversion on /lfs when /ext is usable ----

/// `/lfs` as ZephCore (or this firmware) leaves it with a conversion to chunks under way:
/// `/contacts3` holds the first 52 contacts, the empty marker, and chunk 2 the 26 after them.
fn converting_int(list: &[ContactRecord]) -> Int {
    assert_eq!(list.len(), 78);
    volume_with::<{ 16 * 4096 }>(
        FORMAT_DISK_VERSION,
        &[
            ("/contacts3", &records(&list[..52])),
            ("/contacts3.mig", b""),
            ("/contacts3.002", &records(&list[52..])),
        ],
    )
}

/// A formatted, empty `/ext` device.
fn blank_ext() -> Ext {
    open_both().0.into_devices().1.unwrap()
}

fn int_exists(s: &mut Store, path: &str) -> bool {
    let p = lfs_path(path).unwrap();
    s.internal.vol.with_fs(|fs| Ok(fs.exists(&p))).unwrap()
}

fn ext_exists(s: &mut Store, path: &str) -> bool {
    let p = lfs_path(path).unwrap();
    s.ext
        .as_mut()
        .unwrap()
        .vol
        .with_fs(|fs| Ok(fs.exists(&p)))
        .unwrap()
}

/// The contacts are on `/lfs` and `/ext` is empty, but a conversion to chunks is under way:
/// the list is read and saved on `/lfs` (it is not hidden behind an empty `/ext`), the
/// conversion finishes there, and the next boot moves the chunks.
#[test]
fn a_conversion_under_way_on_lfs_is_not_stranded_by_an_empty_ext() {
    on_big_stack(|| {
        let list = people(0..78);
        let (mut s, r) = Store::open(converting_int(&list), Some(blank_ext()));
        assert_eq!(r.migrated, 0, "nothing was copied");
        assert!(s.contacts_internal);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        assert_eq!(load_people(&mut store), list);
        // The first save finishes the conversion on /lfs and keeps the list there.
        let mut edited = list.clone();
        edited[3] = person(900);
        assert_eq!(save_people(&mut store, &edited), Ok(78));
        assert_eq!(load_people(&mut store), edited);
        assert!(int_exists(&mut s, "/contacts3.000"));
        assert!(!int_exists(&mut s, "/contacts3"));
        assert!(!int_exists(&mut s, "/contacts3.mig"));
        assert!(!ext_exists(&mut s, "/contacts3.000"));
        // Next boot: the finished chunks move to /ext.
        let (int, ext) = s.into_devices();
        let (mut s, r) = Store::open(int, ext);
        assert_eq!(r.migrated, 1);
        assert!(!s.contacts_internal);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        assert_eq!(load_people(&mut store), edited);
        assert!(!int_exists(&mut s, "/contacts3.000"));
        assert!(ext_exists(&mut s, "/contacts3.002"));
    });
}

/// A conversion under way on `/lfs` and a list already on `/ext`: the `/lfs` files are not
/// deleted (they may be the only copy of what the conversion holds), and `/ext` is used.
#[test]
fn contacts_on_ext_do_not_delete_a_conversion_under_way_on_lfs() {
    on_big_stack(|| {
        let list = people(0..78);
        let (mut e, _) = LfsStore::<Int, Ext>::open(Int::new(), Some(Ext::new()));
        save_people(
            &mut CompanionStore::new(&mut e, BuildDefaults::default()),
            &people(100..110),
        )
        .unwrap();
        let ext = e.into_devices().1.unwrap();
        let (mut s, _) = Store::open(converting_int(&list), Some(ext));
        assert!(!s.contacts_internal);
        let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
        assert_eq!(load_people(&mut store), people(100..110));
        assert!(int_exists(&mut s, "/contacts3"));
        assert!(int_exists(&mut s, "/contacts3.mig"));
        assert!(int_exists(&mut s, "/contacts3.002"));
    });
}

/// A power cut at every device operation of the move of finished chunks to `/ext`, on `/ext`
/// and then on `/lfs` (its removals): after the cut and a reboot the list is whole, wherever
/// it is, and one more boot finishes the move.
#[test]
fn moving_chunks_to_ext_power_cut_sweep() {
    on_big_stack(|| {
        let list = people(0..78);
        // /lfs with the finished chunks.
        let (mut s, _) = open_int();
        save_people(
            &mut CompanionStore::new(&mut s, BuildDefaults::default()),
            &list,
        )
        .unwrap();
        let int = s.into_devices().0;
        let ext = blank_ext();
        let check = |int: Int, ext: Ext, what: &str| {
            let (mut s, _) = Store::open(int, Some(ext));
            let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
            assert_eq!(load_people(&mut store), list, "{what}: whole after the cut");
            let (int, ext) = s.into_devices();
            let (mut s, _) = Store::open(int, ext);
            let mut store = CompanionStore::new(&mut s, BuildDefaults::default());
            assert_eq!(load_people(&mut store), list, "{what}: after one more boot");
            for i in 0..3 {
                assert!(!int_exists(&mut s, &format!("/contacts3.{i:03}")), "{what}");
                assert!(ext_exists(&mut s, &format!("/contacts3.{i:03}")), "{what}");
            }
        };
        // Size of the move on each device: the operations a run of it adds.
        let (i0, e0) = (int.writes + int.erases, ext.writes + ext.erases);
        let (s, _) = Store::open(int.clone(), Some(ext.clone()));
        let (i1, e1) = {
            let (i, e) = (
                s.internal.vol.device(),
                s.ext.as_ref().unwrap().vol.device(),
            );
            (i.writes + i.erases, e.writes + e.erases)
        };
        let (int_ops, ext_ops) = (i1 - i0, e1 - e0);
        assert!(ext_ops > 10 && int_ops > 0);
        let mut cut = 0;
        while cut <= ext_ops {
            let mut e = ext.clone();
            e.fail_after = Some(cut);
            let (s, _) = Store::open(int.clone(), Some(e));
            let (i, e) = s.into_devices();
            let mut e = e.unwrap();
            e.fail_after = None;
            check(i, e, &format!("ext cut {cut}"));
            cut += (ext_ops / 60).max(1);
        }
        let mut cut = 0;
        while cut <= int_ops {
            let mut i = int.clone();
            i.fail_after = Some(cut);
            let (s, _) = Store::open(i, Some(ext.clone()));
            let (mut i, e) = s.into_devices();
            i.fail_after = None;
            check(i, e.unwrap(), &format!("int cut {cut}"));
            cut += 1;
        }
    });
}

// ---- a server's marks files on the smallest `/lfs` ----

use meshcore::acl::{ClientAcl, FORGOTTEN_MARKS, MAX_CLIENTS, PERM_ACL_ADMIN};
use meshcore::identity::{Identity, LocalIdentity};

/// The nRF54L15's `/lfs`, the smallest of all boards (`fw-nrf/src/chip/nrf54l/layout.rs`).
type SmallestDev = RamBlockDevice<{ 23 * 4096 }>;

/// A full access list from `keys`: every entry an admin with a login and a request mark, and as
/// many marks of read-only shared logins that are gone as the shared marks file holds, all from
/// `ts` on.
fn full_acl(keys: &[Identity], ts: u32) -> std::boxed::Box<ClientAcl> {
    let mut acl = std::boxed::Box::new(ClientAcl::new());
    let (admins, shared) = keys.split_at(MAX_CLIENTS);
    for key in shared {
        acl.put_shared_client(key, 1).unwrap().last_timestamp = ts;
        assert_eq!(acl.remove_shared(1), 1);
    }
    for key in admins {
        let c = acl.put_client(key, PERM_ACL_ADMIN).unwrap();
        c.permissions = PERM_ACL_ADMIN;
        c.last_timestamp = ts;
        c.last_req_timestamp = ts + 1;
    }
    acl
}

/// The marks files are replaced through a second copy, so they need a spare block. The smallest
/// volume has it even when every file a server can have is there at its largest, the packet log
/// included (which stops at 8 free blocks, so this is fuller than a node gets).
#[test]
fn the_smallest_volume_has_room_to_replace_the_marks_files() {
    use embermesh::datastore::{ACL_FILE_MAX, REGIONS_FILE_MAX, ServerStore};
    use embermesh::prefs::json::PREFS_JSON_MAX;
    use meshcore::acl::{
        ACL_MARKS_FILE_MAX, ACL_MARKS_TRAILER_MAX, ACL_SHARED_FILE_MAX, ACL_TS_FILE_MAX,
    };

    on_big_stack(|| {
        let (mut s, _) = LfsStore::<SmallestDev, NoExt>::open(SmallestDev::new(), None);
        for (path, n) in [
            (paths::SERVER_IDENTITY, 96),
            (paths::SERVER_IDENTITY_BAD, 96),
            (paths::SERVER_PREFS_JSON, PREFS_JSON_MAX),
            (paths::SERVER_PREFS_LEGACY, 352),
            (paths::REGIONS, REGIONS_FILE_MAX),
            (paths::FILTER, 1924),
            ("/packet_log", 8192),
            ("/packet_log.1", 8192),
        ] {
            block_on(s.write_atomic(path, &mut Fill(n))).expect(path);
        }
        let keys: Vec<Identity> = (0..MAX_CLIENTS + FORGOTTEN_MARKS)
            .map(|n| *LocalIdentity::from_seed(&[n as u8 + 1; 32]).identity())
            .collect();
        let trailer = [7u8; ACL_MARKS_TRAILER_MAX];
        let save = |s: &mut LfsStore<SmallestDev, NoExt>, ts: u32| {
            let mut store = ServerStore::new(&mut *s, BuildDefaults::default());
            block_on(store.save_acl_with(&full_acl(&keys, ts), |_| true, &trailer))
        };
        assert_eq!(save(&mut s, 100), Ok(()));
        for (path, n) in [
            (paths::ACL, ACL_FILE_MAX),
            (paths::ACL_TS, ACL_TS_FILE_MAX),
            (paths::ACL_MARKS, ACL_MARKS_FILE_MAX),
            (paths::ACL_SHARED, ACL_SHARED_FILE_MAX),
        ] {
            assert_eq!(block_on(s.len(path)), Ok(n as u32), "{path} at its largest");
        }
        let free = free_int(&mut s);
        assert!(free >= 1, "no block to spare");
        // Many flushes, so the directory's log fills and is compacted too.
        for ts in 101..130 {
            assert_eq!(save(&mut s, ts), Ok(()), "flush {ts}");
            assert_eq!(free_int(&mut s), free, "flush {ts} leaves nothing behind");
        }
    });
}

#[test]
fn only_an_unmountable_internal_volume_reports_unmountable() {
    let mut junk = Int::new();
    junk.as_mut_slice()[5000] = 0x42;
    let (s, _) = LfsStore::<Int, NoExt>::open(junk, None);
    assert!(s.unmountable());
    // Blank (formatted), and already mounted: not.
    let (s, _) = open_int();
    assert!(!s.unmountable());
    let (s, _) = LfsStore::<Int, NoExt>::open(volume_with(V20, &[]), None);
    assert!(!s.unmountable());
    // A bad external volume does not count: the internal one holds the identity.
    let mut bad_ext = Ext::new();
    bad_ext.as_mut_slice()[5000] = 0x42;
    let (s, _) = LfsStore::<Int, Ext>::open(Int::new(), Some(bad_ext));
    assert!(!s.unmountable());
}

#[test]
fn a_format_clears_the_unmountable_state() {
    let mut junk = Int::new();
    junk.as_mut_slice()[5000] = 0x42;
    let (mut s, _) = LfsStore::<Int, NoExt>::open(junk, None);
    assert!(s.unmountable());
    block_on(s.format()).unwrap();
    assert!(!s.unmountable());
}

/// The scans a save makes: remembered while nothing is written, and right after every change.
#[cfg(feature = "lfs-cache")]
mod scans {
    use embermesh::datastore::{contacts_chunk_path, paths};

    use super::*;

    /// A RAM flash that counts its reads.
    struct Counted {
        ram: Int,
        reads: std::rc::Rc<core::cell::Cell<u32>>,
    }

    impl BlockDevice for Counted {
        const BLOCK_SIZE: usize = Int::BLOCK_SIZE;
        const BLOCK_COUNT: usize = Int::BLOCK_COUNT;
        const READ_SIZE: usize = Int::READ_SIZE;
        const PROG_SIZE: usize = Int::PROG_SIZE;

        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
            self.reads.set(self.reads.get() + 1);
            self.ram.read(off, buf)
        }

        fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
            self.ram.write(off, data)
        }

        fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
            self.ram.erase(off, len)
        }
    }

    type S = LfsStore<Counted, NoExt>;

    /// Checks the remembered answers against a new store opened on the same flash.
    fn check(s: &mut S) -> (u32, u32) {
        let (mut fresh, _) = LfsStore::<_, NoExt>::open(s.internal.vol.device().ram.clone(), None);
        let free = block_on(s.free_blocks(paths::CONTACTS)).unwrap().unwrap();
        assert_eq!(
            Some(free),
            block_on(fresh.free_blocks(paths::CONTACTS)).unwrap()
        );
        assert_eq!(block_on(s.usage()), block_on(fresh.usage()));
        let chunks = block_on(s.contacts_chunk_count()).unwrap().unwrap();
        let mut by_len = 0;
        while block_on(fresh.len(&contacts_chunk_path(by_len))).is_ok() {
            by_len += 1;
        }
        assert_eq!(chunks, by_len);
        (free.free, chunks)
    }

    #[test]
    fn a_scan_is_repeated_only_after_a_change() {
        let reads = std::rc::Rc::new(core::cell::Cell::new(0));
        let dev = Counted {
            ram: Int::new(),
            reads: reads.clone(),
        };
        let (mut s, _) = S::open(dev, None);
        let put = |s: &mut S, p: &str, n: usize| {
            block_on(s.write_atomic(p, &mut SliceSource::new(&pattern(n, 1))))
        };
        let (empty, chunks) = check(&mut s);
        assert_eq!(chunks, 0);
        for n in 1..=3 {
            put(&mut s, &contacts_chunk_path(n - 1), 4000).unwrap();
            assert_eq!(check(&mut s), (empty - n, n));
        }
        // Nothing changed: no flash read at all.
        reads.set(0);
        block_on(s.free_blocks(paths::CONTACTS)).unwrap();
        block_on(s.usage()).unwrap();
        assert_eq!(block_on(s.contacts_chunk_count()), Ok(Some(3)));
        assert_eq!(reads.get(), 0);
        // A remove, a write that fails, and a format each count as a change.
        block_on(s.remove(&contacts_chunk_path(1))).unwrap();
        assert_eq!(check(&mut s), (empty - 2, 1));
        assert_eq!(put(&mut s, "/big", 80_000), Err(StoreError::NoSpace));
        assert_eq!(check(&mut s), (empty - 2, 1));
        block_on(s.format()).unwrap();
        assert_eq!(check(&mut s), (empty, 0));
    }

    #[test]
    fn file_equals_only_for_the_same_bytes() {
        let (mut s, _) = open_int();
        for n in [0, 1, 63, 64, 65, 1000] {
            let data = pattern(n, 3);
            put_file_int(&mut s, "/f", &data);
            assert_eq!(block_on(s.file_equals("/f", &data)), Some(true), "{n}");
            for i in [0, n / 2, n.saturating_sub(1)] {
                let mut other = data.clone();
                if let Some(b) = other.get_mut(i) {
                    *b ^= 1;
                    assert_eq!(
                        block_on(s.file_equals("/f", &other)),
                        Some(false),
                        "{n} {i}"
                    );
                }
            }
            let longer = pattern(n + 1, 3);
            assert_eq!(block_on(s.file_equals("/f", &longer)), Some(false));
            if n > 0 {
                assert_eq!(block_on(s.file_equals("/f", &data[..n - 1])), Some(false));
            }
        }
        assert_eq!(block_on(s.file_equals("/none", b"")), Some(false));
        assert_eq!(block_on(s.file_equals("no-slash", b"")), Some(false));
        // A flash that cannot be read is not "equal": the save goes ahead.
        let data = pattern(1000, 3);
        s.internal.vol.device_mut().fail_reads = true;
        assert_eq!(block_on(s.file_equals("/f", &data)), Some(false));
        assert!(block_on(s.contacts_chunk_count()).is_err());
    }

    #[test]
    fn a_degraded_volume_has_no_chunks_and_equals_nothing() {
        let mut junk = Int::new();
        junk.as_mut_slice()[5000] = 0x42;
        let (mut s, _) = LfsStore::<_, NoExt>::open(junk, None);
        assert_eq!(block_on(s.contacts_chunk_count()), Ok(Some(0)));
        assert_eq!(block_on(s.file_equals("/f", b"")), Some(false));
    }
}
