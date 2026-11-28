//! Host mount test for a real ZephCore `/lfs` dump: prints the length of the three data files.
//!
//! The companion of `lfs_dump.rs`. It never prints file contents. Without `EM_LFS_DUMP` it does
//! nothing and passes.
//!
//! - `EM_LFS_DUMP`: path to `lfs.bin` as written by `nrf54-backup.sh` (23 blocks of 4 KiB).
//!
//! The dump is mounted through [`LfsStore`] over a device that refuses every write and erase.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use em_app::storage::device::{BlockDevice, FlashFault, RAM_BLOCK_SIZE, RamBlockDevice};
use em_app::storage::{LfsStore, NoExt};
use embermesh::storage::Storage;

const BLOCKS: usize = 23;
const SIZE: usize = BLOCKS * RAM_BLOCK_SIZE;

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

#[test]
fn zephcore_lfs_dump_file_lengths() {
    let Some(path) = std::env::var_os("EM_LFS_DUMP") else {
        return;
    };
    let bytes = std::fs::read(&path).expect("read the dump");
    let mut img = Img::new();
    img.as_mut_slice().copy_from_slice(&bytes);
    let (mut store, _r) = LfsStore::<_, NoExt>::open(ReadOnly(img), None);
    for name in ["/prefs.json", "/contacts3", "/channels2"] {
        eprintln!("LEN {name} {:?}", block_on(store.len(name)));
    }
}
