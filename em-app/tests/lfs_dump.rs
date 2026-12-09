//! Host mount test for a real ZephCore (or EmberMesh) `/lfs` dump.
//!
//! The dump holds the node's private key (`_main.id`) and BLE keys, so it is never committed and
//! this test never prints file contents. Without `EM_LFS_DUMP` it does nothing and passes.
//!
//! - `EM_LFS_DUMP`: path to `lfs.bin` as written by `nrf54-backup.sh` (23 blocks of 4 KiB).
//! - `EM_LFS_DUMP_PUBKEY` (optional): the advertised public key, 64 hex digits; it must equal
//!   the first 32 bytes of `_main.id`.
//!
//! The dump is mounted through [`LfsStore`] over a device that refuses every write and erase,
//! and the image must be byte-identical afterwards.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use em_app::storage::device::{BlockDevice, FlashFault, RAM_BLOCK_SIZE, RamBlockDevice};
use em_app::storage::{LfsStore, NoExt, VolumeHealth};
use embermesh::storage::Storage;
use zeroize::Zeroize;

/// Key material that is wiped on every exit path, a failed assertion included.
struct Wipe<T: AsMut<[u8]>>(T);

impl<T: AsMut<[u8]>> Drop for Wipe<T> {
    fn drop(&mut self) {
        self.0.as_mut().zeroize();
    }
}

const BLOCKS: usize = 23;
const SIZE: usize = BLOCKS * RAM_BLOCK_SIZE;
/// `_main.id`: public key (32), private key (64).
const IDENTITY_LEN: u32 = 96;

type Img = RamBlockDevice<SIZE>;

/// The dump, readable only.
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

fn hex(s: &str) -> Vec<u8> {
    assert!(
        s.len().is_multiple_of(2) && s.is_ascii(),
        "EM_LFS_DUMP_PUBKEY must be hex"
    );
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("EM_LFS_DUMP_PUBKEY must be hex"))
        .collect()
}

#[test]
fn zephcore_lfs_dump_mounts_read_only_with_identity_and_files() {
    let Some(path) = std::env::var_os("EM_LFS_DUMP") else {
        eprintln!("EM_LFS_DUMP not set: skipping the /lfs dump mount test");
        return;
    };
    let bytes = Wipe(std::fs::read(&path).expect("read the dump"));
    let bytes = &bytes.0;
    assert_eq!(bytes.len(), SIZE, "the dump must be {SIZE} bytes");
    let mut img = Img::new();
    img.as_mut_slice().copy_from_slice(bytes);

    let (mut store, report) = LfsStore::<_, NoExt>::open(ReadOnly(img), None);
    assert_eq!(report.internal, VolumeHealth::Mounted, "{report:?}");

    let id_len = block_on(store.len("/_main.id")).expect("_main.id present");
    assert_eq!(id_len, IDENTITY_LEN, "_main.id length");
    let mut id = Wipe([0u8; IDENTITY_LEN as usize]);
    let id = &mut id.0;
    let n = block_on(store.read("/_main.id", 0, id)).expect("read _main.id");
    assert_eq!(n, id.len());
    assert!(
        id[..32].iter().any(|&b| b != 0) && id[32..].iter().any(|&b| b != 0),
        "identity halves must not be blank"
    );
    if let Ok(want) = std::env::var("EM_LFS_DUMP_PUBKEY") {
        assert!(
            id[..32] == hex(want.trim())[..],
            "public key differs from the expected one"
        );
    }

    for name in ["/prefs.json", "/contacts3", "/channels2"] {
        let len = block_on(store.len(name)).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert!(len > 0, "{name} is empty");
    }
    // EmberMesh's split contacts layout: every overflow file holds whole records, at most one
    // file's worth. A ZephCore dump has none.
    assert!(contacts_files(&mut store) > 0, "no contacts");
    for j in 1..=embermesh::datastore::MAX_CONTACT_CHUNKS {
        let path = embermesh::datastore::contacts_chunk_path(u8::try_from(j).unwrap());
        if let Ok(n) = block_on(store.len(&path)) {
            let rec = embermesh::datastore::CONTACT_RECORD_SIZE as u32;
            let most = embermesh::datastore::CONTACTS_CHUNK_SLOTS as u32 * rec;
            assert!(n % rec == 0 && n <= most, "{path}: {n} bytes");
        }
    }

    let (dev, _) = store.into_devices();
    // `assert!`, not `assert_eq!`: a failure must not print the image (private key, LTKs).
    assert!(
        dev.0.as_slice() == bytes.as_slice(),
        "the mount changed the image"
    );
    assert_eq!(dev.0.writes + dev.0.erases, 0);
}

/// Prints each contacts overflow file (`/contacts3.1` to `/contacts3.48`) and the migration
/// marker that exists, with its length (never its contents), and returns the whole records in
/// `/contacts3` and the overflow files together.
fn contacts_files<S: Storage>(store: &mut S) -> usize {
    use embermesh::datastore::{
        CONTACT_RECORD_SIZE, MAX_CONTACT_CHUNKS, contacts_chunk_path, paths,
    };
    let mut records = 0;
    for j in 0..=MAX_CONTACT_CHUNKS {
        let path = contacts_chunk_path(u8::try_from(j).expect("chunk index fits a byte"));
        if let Ok(n) = block_on(store.len(&path)) {
            if j > 0 {
                eprintln!("{path} present, {n} bytes");
            }
            records += n as usize / CONTACT_RECORD_SIZE;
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
