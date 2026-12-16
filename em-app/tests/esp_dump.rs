//! Host mount test for a full flash image of a stock ZephCore ESP32-S3 node.
//!
//! The image holds the node's private key (`_main.id`) and more, so it is never committed and
//! this test never prints file contents. It is `#[ignore]`d; run it with
//! `EMBERMESH_ESP_DUMP=<full 8 MB image> cargo test -p em-app --test esp_dump -- --ignored`.
//!
//! The `/lfs` window (`0x3A0000..0x400000`) is cut from the image and mounted through [`LfsStore`]
//! over a RAM block device that refuses every write and erase; the window must be byte-identical
//! afterwards. The test asserts that the volume mounts and that `_main.id` and `prefs.json` exist
//! (in the root or under `/repeater`), and prints only the names and lengths of `contacts3`,
//! `channels2` and `adv_blobs` (or that they are absent), and of the contacts overflow files and
//! migration marker of EmberMesh's split contacts layout.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use em_app::storage::device::{BlockDevice, FlashFault, RamBlockDevice};
use em_app::storage::{LfsStore, NoExt, VolumeHealth};
use embermesh::storage::Storage;
use zeroize::Zeroize;

/// Start of `/lfs` in the 8 MB XIAO ESP32-S3 image (ZephCore's `lfs_partition`).
const LFS_START: usize = 0x3A_0000;
/// Length of `/lfs`.
const LFS_LEN: usize = 0x6_0000;
/// Size of the full image.
const IMAGE_LEN: usize = 0x80_0000;
/// `_main.id`: public key (32), private key (64).
const IDENTITY_LEN: u32 = 96;

type Img = RamBlockDevice<LFS_LEN>;

/// Key material that is wiped on every exit path, a failed assertion included.
struct Wipe<T: AsMut<[u8]>>(T);

impl<T: AsMut<[u8]>> Drop for Wipe<T> {
    fn drop(&mut self) {
        self.0.as_mut().zeroize();
    }
}

/// The window, readable only.
struct ReadOnly(Img);

impl BlockDevice for ReadOnly {
    const BLOCK_SIZE: usize = Img::BLOCK_SIZE;
    const BLOCK_COUNT: usize = Img::BLOCK_COUNT;
    const READ_SIZE: usize = Img::READ_SIZE;
    const PROG_SIZE: usize = Img::PROG_SIZE;

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        self.0.read(off, buf)
    }

    fn write(&mut self, _off: u32, _data: &[u8]) -> Result<(), FlashFault> {
        Err(FlashFault::ReadOnly)
    }

    fn erase(&mut self, _off: u32, _len: u32) -> Result<(), FlashFault> {
        Err(FlashFault::ReadOnly)
    }
}

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn mount_and_check(path: std::ffi::OsString) {
    let image = Wipe(std::fs::read(&path).expect("read the dump"));
    assert_eq!(
        image.0.len(),
        IMAGE_LEN,
        "the dump must be a full {IMAGE_LEN}-byte image"
    );
    let window = &image.0[LFS_START..LFS_START + LFS_LEN];
    let mut img = Box::new(Img::new());
    img.as_mut_slice().copy_from_slice(window);

    let (mut store, report) = LfsStore::<_, NoExt>::open(ReadOnly(*img), None);
    assert_eq!(report.internal, VolumeHealth::Mounted, "{report:?}");

    // A companion keeps its files in the root, a repeater (the role of the stock node this was
    // taken from) under `/repeater`.
    let mut roots_with_identity = 0;
    for root in ["", "/repeater"] {
        let id = block_on(store.len(&format!("{root}/_main.id")));
        let prefs = block_on(store.len(&format!("{root}/prefs.json")));
        if let (Ok(id), Ok(prefs)) = (id, prefs) {
            assert_eq!(id, IDENTITY_LEN, "{root}/_main.id length");
            assert!(prefs > 0, "{root}/prefs.json is empty");
            eprintln!("{root}/_main.id {id} bytes, {root}/prefs.json {prefs} bytes");
            roots_with_identity += 1;
        }
        for name in ["contacts3", "channels2", "adv_blobs"] {
            match block_on(store.len(&format!("{root}/{name}"))) {
                Ok(n) => eprintln!("{root}/{name} present, {n} bytes"),
                Err(e) => eprintln!("{root}/{name} absent ({e:?})"),
            }
        }
    }
    // EmberMesh's split contacts layout keeps the overflow files beside `/contacts3`.
    contacts_files(&mut store);
    assert!(
        roots_with_identity > 0,
        "no role root has both _main.id and prefs.json"
    );

    let (dev, _) = store.into_devices();
    // `assert!`, not `assert_eq!`: a failure must not print the image (private key, LTKs).
    assert!(
        dev.0.as_slice() == window,
        "the mount changed the /lfs window"
    );
    assert_eq!(dev.0.writes + dev.0.erases, 0);
}

#[test]
#[ignore = "needs EMBERMESH_ESP_DUMP, a full flash image of a stock ZephCore ESP32-S3 node"]
fn zephcore_esp32s3_dump_mounts_with_identity_and_prefs() {
    let path = std::env::var_os("EMBERMESH_ESP_DUMP").expect("EMBERMESH_ESP_DUMP is not set");
    // The 384 KiB window is moved by value a few times: give the test a roomy stack.
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(move || mount_and_check(path))
        .expect("spawn")
        .join()
        .unwrap_or_else(|_| panic!("the dump check failed"));
}

/// Prints each contacts file that exists (the single `/contacts3` of older firmware, the
/// chunks `/contacts3.000` and up, the migration marker) with its length (never its contents),
/// and returns the whole records in all of them together.
fn contacts_files<S: Storage>(store: &mut S) -> usize {
    use embermesh::datastore::{
        CONTACT_CHUNKS_MAX, CONTACT_RECORD_SIZE, contacts_chunk_path, paths,
    };
    let mut records = 0;
    let mut names: Vec<String> = vec![paths::CONTACTS.to_string()];
    names.extend((0..CONTACT_CHUNKS_MAX).map(|i| contacts_chunk_path(i).as_str().to_string()));
    for (i, path) in names.iter().enumerate() {
        match block_on(store.len(path)) {
            Ok(n) => {
                eprintln!("{path} present, {n} bytes");
                records += n as usize / CONTACT_RECORD_SIZE;
            }
            // The chunks are contiguous from 000; the single file may be absent.
            Err(_) if i == 0 => {}
            Err(_) => break,
        }
    }
    if let Ok(n) = block_on(store.len(paths::CONTACTS_MIG)) {
        eprintln!(
            "{} present, {n} bytes (a contacts migration did not finish)",
            paths::CONTACTS_MIG
        );
    }
    eprintln!("contacts in all contacts files: {records}");
    records
}
