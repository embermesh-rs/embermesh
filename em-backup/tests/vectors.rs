//! The shared vectors of `vectors/`: what em-backup alone can check of them (the header and the
//! tar). The decryption is tested in xtask, which has the crypto crates.

use em_backup::archive::unpack_archive;
use em_backup::envelope::{HEADER_LEN, TAG_LEN, envelope_header, envelope_parse};
use em_backup::layout::layout;

const FILE: &[u8] = include_bytes!("../vectors/unicode-passphrase.embackup");
const TAR: &[u8] = include_bytes!("../vectors/unicode-passphrase.tar");
const KEY_HEX: &str = include_str!("../vectors/unicode-passphrase.key.hex");

#[test]
fn the_vector_header_parses_and_round_trips() {
    let p = envelope_parse(FILE).unwrap();
    assert_eq!((p.m_kib, p.t, p.p), (65_536, 3, 1));
    assert_eq!(p.salt, core::array::from_fn(|i| 0xA0 + i as u8));
    assert_eq!(p.iv, core::array::from_fn(|i| 0xB0 + i as u8));
    assert_eq!(envelope_header(&p).unwrap()[..], FILE[..HEADER_LEN]);
    // The ciphertext is as long as the tar, plus the tag.
    assert_eq!(FILE.len(), HEADER_LEN + TAR.len() + TAG_LEN);
}

#[test]
fn the_vector_tar_is_a_backup() {
    let l = layout("xiao-nrf54l15").unwrap();
    let u = unpack_archive(l, TAR).unwrap();
    assert_eq!(u.meta.board, "xiao-nrf54l15");
    assert_eq!(u.meta.device.as_deref(), Some("0123456789ABCDEF"));
    assert_eq!(u.meta.files, ["board.txt", "lfs.bin", "bond.bin"]);
}

#[test]
fn the_key_file_is_64_lowercase_hex_digits_and_a_newline() {
    let hex = KEY_HEX.strip_suffix('\n').unwrap();
    assert_eq!(hex.len(), 64);
    assert!(hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
}
