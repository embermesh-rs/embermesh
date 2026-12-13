//! `cargo xtask backup-seal` and `backup-open`: a backup directory to and from one encrypted
//! `*.embackup` file, the file the web flasher writes and reads.
//!
//! The file is the 48-byte header of [`em_backup::envelope`] followed by AES-256-GCM of the ustar
//! archive of the backup ([`em_backup::archive`]), with the header as the AAD. The key is
//! Argon2id v1.3 (m = 65536 KiB, t = 3, p = 1) of the NFC-normalised UTF-8 passphrase and the
//! 16-byte salt. Every seal draws a new salt and IV; an opened header is never reused. Opening
//! decrypts the whole file before anything is parsed, and writes a directory that `restore`
//! reads like one `backup` made.

use std::fs;
use std::io::{BufRead, IsTerminal, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use aes_gcm::aead::consts::U12;
use aes_gcm::{AeadInOut, Aes256Gcm, Key, KeyInit, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use em_backup::archive::{pack_archive_with_manifest, unpack_archive};
use em_backup::envelope::{
    EnvelopeParams, HEADER_LEN, MAX_FILE, MIN_M_KIB, MIN_T, TAG_LEN, envelope_header,
    envelope_parse,
};
use em_backup::manifest::{BOARD_FILE, MANIFEST};
use em_backup::tar;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use super::safety::{read_regular_max, write_private};
use crate::{Error, Result};

/// Cost of version 1 (the least it allows, and what the web flasher uses).
const M_KIB: u32 = MIN_M_KIB;
const T: u32 = MIN_T;
const P: u32 = 1;
/// The shortest passphrase `backup-seal` takes, in Unicode code points (after NFC).
pub const MIN_PASSPHRASE: usize = 10;
/// The longest passphrase line read from standard input, in bytes.
const MAX_PASSPHRASE_BYTES: u64 = 4096;
/// The extension of a sealed backup.
const EXT: &str = "embackup";

/// Where the passphrase comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassSource {
    /// A prompt on the terminal (typed twice to seal, once to open).
    Tty,
    /// One line of standard input (what scripts use).
    Stdin,
}

/// The passphrase as hashed: NFC-normalised UTF-8. Wiped when dropped.
fn normalize(pass: &str) -> Zeroizing<String> {
    Zeroizing::new(pass.nfc().collect())
}

/// Checks the length rule of `backup-seal`: at least [`MIN_PASSPHRASE`] code points.
fn check_length(pass: &str) -> Result<()> {
    if normalize(pass).chars().count() < MIN_PASSPHRASE {
        return Err(Error::from(format!(
            "the passphrase needs at least {MIN_PASSPHRASE} characters"
        )));
    }
    Ok(())
}

/// The 32-byte key of `pass` for the envelope `p`: Argon2id v1.3 over the NFC UTF-8 bytes.
fn derive_key(pass: &str, p: &EnvelopeParams) -> Result<Zeroizing<[u8; 32]>> {
    let params = Params::new(p.m_kib, p.t, p.p, Some(32))
        .map_err(|e| Error::from(format!("key derivation parameters: {e}")))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon
        .hash_password_into(normalize(pass).as_bytes(), &p.salt, &mut *key)
        .map_err(|e| Error::from(format!("key derivation failed: {e}")))?;
    Ok(key)
}

fn cipher(key: &[u8; 32]) -> Aes256Gcm {
    Aes256Gcm::new(&Key::<Aes256Gcm>::from(*key))
}

fn nonce(iv: &[u8; 12]) -> Nonce<U12> {
    Nonce::<U12>::from(*iv)
}

fn oom() -> Error {
    Error::from("out of memory")
}

/// Fresh random salt and IV from the operating system.
fn fresh_params() -> Result<EnvelopeParams> {
    let mut salt = [0u8; 16];
    let mut iv = [0u8; 12];
    getrandom::fill(&mut salt)
        .and_then(|()| getrandom::fill(&mut iv))
        .map_err(|e| Error::from(format!("no random numbers from the system: {e}")))?;
    Ok(EnvelopeParams {
        m_kib: M_KIB,
        t: T,
        p: P,
        salt,
        iv,
    })
}

/// The bytes of a `.embackup` for `tar` under `pass` and the envelope `p`: header, ciphertext
/// and tag. Does not check the passphrase length or whether `p` is fresh; [`seal`] does.
fn encrypt(tar: &[u8], pass: &str, p: &EnvelopeParams) -> Result<Vec<u8>> {
    let header = envelope_header(p).map_err(|e| Error::from(e.to_string()))?;
    let key = derive_key(pass, p)?;
    // One buffer at its final size, so nothing is left behind by a reallocation.
    let mut body = Zeroizing::new(Vec::new());
    body.try_reserve_exact(tar.len() + TAG_LEN)
        .map_err(|_| oom())?;
    body.extend_from_slice(tar);
    cipher(&key)
        .encrypt_in_place(&nonce(&p.iv), &header, &mut *body)
        .map_err(|_| Error::from("encryption failed"))?;
    let mut file = Vec::new();
    file.try_reserve_exact(HEADER_LEN + body.len())
        .map_err(|_| oom())?;
    file.extend_from_slice(&header);
    file.extend_from_slice(&body);
    Ok(file)
}

/// The tar inside `file` under `pass`. The whole file is decrypted and authenticated before
/// anything else looks at it.
fn decrypt(file: &[u8], pass: &str) -> Result<Zeroizing<Vec<u8>>> {
    let p = envelope_parse(file).map_err(|e| Error::from(format!("not a backup file: {e}")))?;
    let (header, body) = file.split_at(HEADER_LEN);
    let key = derive_key(pass, &p)?;
    let mut buf = Zeroizing::new(Vec::new());
    buf.try_reserve_exact(body.len()).map_err(|_| oom())?;
    buf.extend_from_slice(body);
    cipher(&key)
        .decrypt_in_place(&nonce(&p.iv), header, &mut *buf)
        .map_err(|_| {
            Error::from("wrong passphrase, or the file is damaged or was changed (nothing opened)")
        })?;
    Ok(buf)
}

/// The board a backup directory is for, from its `board.txt`.
fn board_of(text: &[u8]) -> Result<&'static em_backup::layout::Layout> {
    let text = std::str::from_utf8(text)
        .ok()
        .filter(|t| t.is_ascii())
        .ok_or_else(|| Error::from("board.txt is not ASCII"))?;
    let name = text
        .lines()
        .find_map(|l| l.strip_prefix("board="))
        .ok_or_else(|| Error::from("board.txt has no board= line"))?;
    em_backup::layout::layout(name)
        .ok_or_else(|| Error::from(format!("board.txt names an unknown board {name:?}")))
}

/// The archive of the backup directory `dir`: every regular file in it (checked against the
/// layout of the board `board.txt` names, and against `.crc`).
fn tar_of_dir(dir: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let list = fs::read_dir(dir).map_err(|e| Error::from(format!("{}: {e}", dir.display())))?;
    let mut files: Vec<(String, Zeroizing<Vec<u8>>)> = Vec::new();
    for entry in list {
        let entry = entry.map_err(|e| Error::from(format!("{}: {e}", dir.display())))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|n| Error::from(format!("{n:?}: not a valid backup file name")))?;
        let data = read_regular_max(&entry.path(), tar::MAX_ENTRY as u64)?;
        files.push((name, Zeroizing::new(data)));
    }
    let board = files.iter().find(|(n, _)| n == BOARD_FILE).ok_or_else(|| {
        Error::from(format!(
            "{} has no {BOARD_FILE} (a backup from before it existed cannot be sealed)",
            dir.display()
        ))
    })?;
    let layout = board_of(&board.1)?;
    let crc = files
        .iter()
        .find(|(n, _)| n == MANIFEST)
        .map(|(_, d)| d.as_slice());
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .filter(|(n, _)| n != MANIFEST)
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    // The directory's own `.crc` must describe these files (in any line order): a changed or
    // half-written backup is not sealed. Its bytes are kept, so `backup-open` gives the same
    // directory back.
    let crc = crc.ok_or_else(|| Error::from(format!("{} has no {MANIFEST}", dir.display())))?;
    let packed = pack_archive_with_manifest(layout, &refs, crc)
        .map(Zeroizing::new)
        .map_err(|e| match e.kind() {
            em_backup::ErrorKind::Manifest => Error::from(format!(
                "{MANIFEST} does not match the files of {} (a changed or unfinished backup): {e}",
                dir.display()
            )),
            _ => Error::from(e.to_string()),
        })?;
    Ok(packed)
}

/// `backup-seal`: writes the encrypted backup of `dir` to the new file `out`.
///
/// # Errors
///
/// The directory is not a backup `restore` would take, the passphrase is shorter than
/// [`MIN_PASSPHRASE`] characters, `out` exists, or a file cannot be read or written.
pub fn seal(dir: &Path, out: &Path, pass: &str) -> Result<()> {
    check_length(pass)?;
    refuse_existing(out)?;
    let tar = tar_of_dir(dir)?;
    // Always new: a salt and IV are never taken from a file that was opened.
    let file = encrypt(&tar, pass, &fresh_params()?)?;
    if let Err(e) = write_private(out, &file) {
        let _ = fs::remove_file(out);
        return Err(e);
    }
    Ok(())
}

fn refuse_existing(out: &Path) -> Result<()> {
    if out.symlink_metadata().is_ok() {
        return Err(Error::from(format!(
            "{} exists; seal makes a new file",
            out.display()
        )));
    }
    if out.extension().is_none_or(|e| e != EXT) {
        eprintln!("note: {} does not end in .{EXT}", out.display());
    }
    Ok(())
}

/// `backup-open`: decrypts `file` into the directory `dir`, which must not exist or be empty.
///
/// # Errors
///
/// `file` is not a backup file, the passphrase is wrong or the file was changed, the contents
/// are not a backup, or `dir` is not empty.
pub fn open(file: &Path, dir: &Path, pass: &str) -> Result<()> {
    check_target(dir)?;
    let raw = read_regular_max(file, MAX_FILE as u64)?;
    let tar = decrypt(&raw, pass)?;
    write_backup(&tar, dir)
}

/// `dir` must be absent or an empty directory.
fn check_target(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::from(format!("{}: {e}", dir.display()))),
        Ok(m) if m.is_dir() => {
            let mut it =
                fs::read_dir(dir).map_err(|e| Error::from(format!("{}: {e}", dir.display())))?;
            if it.next().is_some() {
                return Err(Error::from(format!(
                    "{} is not empty; open writes a new directory",
                    dir.display()
                )));
            }
            Ok(())
        }
        Ok(_) => Err(Error::from(format!(
            "{} exists and is not a directory",
            dir.display()
        ))),
    }
}

/// Checks the decrypted `tar` as a backup and writes its files (mode 0600) to `dir`.
fn write_backup(tar_bytes: &[u8], dir: &Path) -> Result<()> {
    let bad = |e: em_backup::Error| Error::from(format!("the file holds no valid backup: {e}"));
    let entries = tar::unpack(tar_bytes).map_err(bad)?;
    let board = entries
        .iter()
        .find(|e| e.name == BOARD_FILE)
        .ok_or_else(|| Error::from("the file holds no valid backup: no board.txt"))?;
    let layout = board_of(board.data)?;
    let unpacked = unpack_archive(layout, tar_bytes).map_err(bad)?;
    let crc = entries
        .iter()
        .find(|e| e.name == MANIFEST)
        .map(|e| e.data)
        .ok_or_else(|| Error::from("the file holds no valid backup: no .crc"))?;
    let existed = dir.is_dir();
    if !existed {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(|e| Error::from(format!("cannot create {}: {e}", dir.display())))?;
    }
    let mut written: Vec<PathBuf> = Vec::new();
    // The manifest goes last, as `backup` writes it: a directory with `.crc` is complete.
    let all = unpacked
        .files
        .iter()
        .copied()
        .chain(std::iter::once((MANIFEST, crc)));
    for (name, data) in all {
        let path = dir.join(name);
        if let Err(e) = write_private(&path, data) {
            for p in &written {
                let _ = fs::remove_file(p);
            }
            if !existed {
                let _ = fs::remove_dir(dir);
            }
            return Err(e);
        }
        written.push(path);
    }
    Ok(())
}

/// Reads the passphrase as `source` says. `confirm` asks twice on a terminal.
pub fn read_passphrase(source: PassSource, confirm: bool) -> Result<Zeroizing<String>> {
    match source {
        PassSource::Tty => {
            let ask = |prompt: &str| {
                rpassword::prompt_password(prompt)
                    .map(Zeroizing::new)
                    .map_err(|e| {
                        Error::from(format!(
                            "cannot read the passphrase from the terminal ({e}); \
                         use --passphrase-stdin"
                        ))
                    })
            };
            let first = ask("Passphrase: ")?;
            if confirm {
                check_length(&first)?;
                let again = ask("Passphrase again: ")?;
                if *first != *again {
                    return Err(Error::from("the two passphrases differ"));
                }
            }
            Ok(first)
        }
        PassSource::Stdin => {
            if std::io::stdin().is_terminal() {
                eprintln!("reading the passphrase from standard input (one line)");
            }
            read_line(&mut std::io::stdin().lock())
        }
    }
}

/// One line of `r` as the passphrase: no line end, UTF-8, at most [`MAX_PASSPHRASE_BYTES`].
fn read_line(r: &mut impl BufRead) -> Result<Zeroizing<String>> {
    let mut raw = Zeroizing::new(Vec::new());
    r.take(MAX_PASSPHRASE_BYTES + 1)
        .read_until(b'\n', &mut raw)
        .map_err(|e| Error::from(format!("cannot read the passphrase: {e}")))?;
    if raw.len() as u64 > MAX_PASSPHRASE_BYTES {
        return Err(Error::from("the passphrase line is too long"));
    }
    if raw.last() == Some(&b'\n') {
        raw.pop();
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
    }
    String::from_utf8(std::mem::take(&mut *raw))
        .map(Zeroizing::new)
        .map_err(|_| Error::from("the passphrase is not valid UTF-8"))
}

/// Runs `backup-seal`.
pub fn run_seal(dir: &Path, out: &Path, source: PassSource) -> Result<()> {
    // Look at the paths first: a typo costs no typing.
    refuse_existing(out)?;
    tar_of_dir(dir)?;
    let pass = read_passphrase(source, true)?;
    seal(dir, out, &pass)?;
    println!("wrote {}", out.display());
    Ok(())
}

/// Runs `backup-open`.
pub fn run_open(file: &Path, dir: &Path, source: PassSource) -> Result<()> {
    check_target(dir)?;
    let pass = read_passphrase(source, false)?;
    open(file, dir, &pass)?;
    println!("wrote {}; restore reads it", dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::layout::layout;
    use crate::backup::manifest::{make_manifest, verify_manifest};
    use crate::table::Board;
    use em_backup::archive::pack_archive;
    use em_backup::manifest::board_text;
    use std::os::unix::fs::PermissionsExt;

    /// The shared vector's passphrase, as typed (decomposed: `e` + grave, `u` + circumflex, `e`
    /// + acute); its NFC form is what is hashed.
    const VECTOR_PASS: &str = "Cre\u{0300}me bru\u{0302}le\u{0301}e \u{1F511}";
    const VECTOR_PASS_NFC: &str = "Cr\u{e8}me br\u{fb}l\u{e9}e \u{1F511}";
    const VECTOR_SALT: [u8; 16] = [
        0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE,
        0xAF,
    ];
    const VECTOR_IV: [u8; 12] = [
        0xB0, 0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xBB,
    ];

    fn vector(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../em-backup/vectors")
            .join(name)
    }

    fn params() -> EnvelopeParams {
        EnvelopeParams {
            m_kib: M_KIB,
            t: T,
            p: P,
            salt: VECTOR_SALT,
            iv: VECTOR_IV,
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-sealed-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
        d
    }

    /// Files of a xiao-nrf54l15 backup, filled like erased flash with a little data.
    fn sample_files() -> Vec<(&'static str, Vec<u8>)> {
        let l = em_backup::layout::layout("xiao-nrf54l15").unwrap();
        let fill = |name: &str, tag: &str| {
            let mut v = vec![0xFFu8; l.file(name).unwrap().size.unwrap() as usize];
            for (i, b) in v.iter_mut().take(256).enumerate() {
                *b = (i as u8).wrapping_mul(7) ^ tag.as_bytes()[i % tag.len()];
            }
            v
        };
        let text = board_text(l, "vector; not a real node", Some("0123456789ABCDEF"));
        vec![
            ("board.txt", text.into_bytes()),
            ("lfs.bin", fill("lfs.bin", "EMBERMESH VECTOR LFS")),
            ("bond.bin", fill("bond.bin", "EMBERMESH VECTOR BOND")),
        ]
    }

    /// A backup directory made the way `backup` makes one.
    fn backup_dir(tag: &str) -> PathBuf {
        let d = scratch(tag).join("b");
        fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
        for (n, data) in sample_files() {
            write_private(&d.join(n), &data).unwrap();
        }
        make_manifest(
            &d,
            layout(Board::Xiao54),
            &["board.txt", "lfs.bin", "bond.bin"],
        )
        .unwrap();
        d
    }

    fn sample_tar() -> Vec<u8> {
        let files = sample_files();
        let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, d)| (*n, d.as_slice())).collect();
        pack_archive(em_backup::layout::layout("xiao-nrf54l15").unwrap(), &refs).unwrap()
    }

    fn msg<T>(r: Result<T>) -> String {
        match r {
            Ok(_) => panic!("expected an error"),
            Err(e) => e.to_string(),
        }
    }

    /// Writes the shared vector files. Run once, by hand, when the format changes:
    /// `EMBERMESH_WRITE_VECTORS=1 cargo test -p xtask write_the_vectors -- --ignored`.
    #[test]
    #[ignore = "writes em-backup/vectors"]
    fn write_the_vectors() {
        assert_eq!(std::env::var("EMBERMESH_WRITE_VECTORS").as_deref(), Ok("1"));
        let tar = sample_tar();
        let file = encrypt(&tar, VECTOR_PASS, &params()).unwrap();
        let key = derive_key(VECTOR_PASS, &params()).unwrap();
        fs::create_dir_all(vector("")).unwrap();
        fs::write(vector("unicode-passphrase.tar"), &tar).unwrap();
        fs::write(vector("unicode-passphrase.embackup"), &file).unwrap();
        fs::write(
            vector("unicode-passphrase.key.hex"),
            format!("{}\n", crate::ota::to_hex(&*key)),
        )
        .unwrap();
    }

    #[test]
    fn the_shared_vector_opens() {
        let file = fs::read(vector("unicode-passphrase.embackup")).unwrap();
        let tar = fs::read(vector("unicode-passphrase.tar")).unwrap();
        let key_hex = fs::read_to_string(vector("unicode-passphrase.key.hex")).unwrap();
        let p = envelope_parse(&file).unwrap();
        assert_eq!((p.m_kib, p.t, p.p), (65_536, 3, 1));
        assert_eq!((p.salt, p.iv), (VECTOR_SALT, VECTOR_IV));
        // The key is Argon2id of the NFC form, whichever form was typed.
        let key = derive_key(VECTOR_PASS, &p).unwrap();
        assert_eq!(format!("{}\n", crate::ota::to_hex(&*key)), key_hex);
        assert_eq!(*derive_key(VECTOR_PASS_NFC, &p).unwrap(), *key);
        assert_ne!(VECTOR_PASS, VECTOR_PASS_NFC);
        // It decrypts to the tar, and the tar is the one of the files.
        assert_eq!(*decrypt(&file, VECTOR_PASS).unwrap(), tar);
        assert_eq!(*decrypt(&file, VECTOR_PASS_NFC).unwrap(), tar);
        assert_eq!(tar, sample_tar());
        // The encrypter makes the same bytes from the same inputs.
        assert_eq!(encrypt(&tar, VECTOR_PASS, &p).unwrap(), file);
        // A passphrase without the normalisation is a different key and does not open it.
        let e = msg(decrypt(&file, "Creme brulee"));
        assert!(e.contains("wrong passphrase"), "{e}");
        // And the opened directory is a backup `restore` takes.
        let d = scratch("vec").join("o");
        open(&vector("unicode-passphrase.embackup"), &d, VECTOR_PASS).unwrap();
        verify_manifest(&d, layout(Board::Xiao54)).unwrap();
        fs::remove_dir_all(d.parent().unwrap()).unwrap();
    }

    #[test]
    fn seal_then_open_gives_the_same_backup_in_0600_files() {
        let src = backup_dir("rt");
        let top = src.parent().unwrap().to_path_buf();
        let sealed = top.join("b.embackup");
        seal(&src, &sealed, VECTOR_PASS).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&sealed), 0o600);
        let raw = fs::read(&sealed).unwrap();
        assert_eq!(&raw[..4], b"EMBK");
        // The plaintext is not in the file.
        assert!(
            !raw.windows(20)
                .any(|w| w == b"EMBERMESH VECTOR LFS".as_slice())
        );
        let out = top.join("out");
        open(&sealed, &out, VECTOR_PASS).unwrap();
        verify_manifest(&out, layout(Board::Xiao54)).unwrap();
        assert_eq!(mode(&out), 0o700);
        let mut names: Vec<String> = fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [".crc", "board.txt", "bond.bin", "lfs.bin"]);
        for n in &names {
            assert_eq!(mode(&out.join(n)), 0o600, "{n}");
            assert_eq!(
                fs::read(out.join(n)).unwrap(),
                fs::read(src.join(n)).unwrap()
            );
        }
        // An existing empty directory is fine; the sealed file is untouched by opening.
        let empty = top.join("empty");
        fs::create_dir(&empty).unwrap();
        open(&sealed, &empty, VECTOR_PASS).unwrap();
        assert_eq!(fs::read(&sealed).unwrap(), raw);
        fs::remove_dir_all(&top).unwrap();
    }

    /// Regression: `backup` lists the regions first and `board.txt` last, not the packer's
    /// order. Such a directory used to be refused with ".crc does not match".
    #[test]
    fn a_backup_in_the_writers_order_is_sealed_and_opens_byte_identical() {
        let d = scratch("order").join("b");
        fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
        for (n, data) in sample_files() {
            write_private(&d.join(n), &data).unwrap();
        }
        let l = layout(Board::Xiao54);
        // The names as `backup` builds them: the regions, then board.txt.
        let mut names: Vec<&str> = em_backup::layout::layout("xiao-nrf54l15")
            .unwrap()
            .regions()
            .map(|f| f.name)
            .filter(|n| d.join(n).exists())
            .collect();
        names.push("board.txt");
        make_manifest(&d, l, &names).unwrap();
        let crc = fs::read(d.join(".crc")).unwrap();
        assert!(
            String::from_utf8_lossy(&crc)
                .lines()
                .last()
                .unwrap()
                .ends_with("board.txt")
        );
        let top = d.parent().unwrap().to_path_buf();
        let sealed = top.join("b.embackup");
        seal(&d, &sealed, VECTOR_PASS).unwrap();
        let out = top.join("out");
        open(&sealed, &out, VECTOR_PASS).unwrap();
        let list = |p: &Path| {
            let mut v: Vec<(String, Vec<u8>)> = fs::read_dir(p)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    (
                        e.file_name().into_string().unwrap(),
                        fs::read(e.path()).unwrap(),
                    )
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(list(&d), list(&out));
        assert_eq!(fs::read(out.join(".crc")).unwrap(), crc);
        verify_manifest(&out, l).unwrap();
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn every_seal_has_a_new_salt_and_iv() {
        let src = backup_dir("fresh");
        let top = src.parent().unwrap().to_path_buf();
        let (a, b) = (top.join("a.embackup"), top.join("b.embackup"));
        seal(&src, &a, VECTOR_PASS).unwrap();
        // Resealing what was opened does not carry the old header over either.
        let opened = top.join("o");
        open(&a, &opened, VECTOR_PASS).unwrap();
        seal(&opened, &b, VECTOR_PASS).unwrap();
        let (pa, pb) = (
            envelope_parse(&fs::read(&a).unwrap()).unwrap(),
            envelope_parse(&fs::read(&b).unwrap()).unwrap(),
        );
        assert_ne!(pa.salt, pb.salt);
        assert_ne!(pa.iv, pb.iv);
        assert_ne!(pa.salt, [0; 16]);
        assert_ne!(pa.iv, [0; 12]);
        assert_eq!((pb.m_kib, pb.t, pb.p), (65_536, 3, 1));
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_wrong_passphrase_or_a_changed_file_opens_nothing() {
        let src = backup_dir("bad");
        let top = src.parent().unwrap().to_path_buf();
        let sealed = top.join("b.embackup");
        seal(&src, &sealed, VECTOR_PASS).unwrap();
        let good = fs::read(&sealed).unwrap();
        let out = top.join("out");
        let e = msg(open(&sealed, &out, "another passphrase"));
        assert!(e.contains("wrong passphrase"), "{e}");
        assert!(!out.exists());
        // One flipped bit in the header (the AAD: salt, IV, cost fields stay valid), in the
        // ciphertext and in the tag; a cut-off file; trailing bytes.
        let flips = [
            (21usize, 0x01u8),
            (40, 0x01),
            (HEADER_LEN + 100, 0x80),
            (good.len() - 1, 1),
        ];
        for (at, bit) in flips {
            let mut f = good.clone();
            f[at] ^= bit;
            fs::write(top.join("x"), &f).unwrap();
            assert!(open(&top.join("x"), &out, VECTOR_PASS).is_err(), "{at}");
            assert!(!out.exists(), "{at}");
            fs::remove_file(top.join("x")).unwrap();
        }
        for f in [
            good[..good.len() - 1].to_vec(),
            [&good[..], &[0u8][..]].concat(),
        ] {
            fs::write(top.join("x"), &f).unwrap();
            assert!(open(&top.join("x"), &out, VECTOR_PASS).is_err());
            assert!(!out.exists());
            fs::remove_file(top.join("x")).unwrap();
        }
        // Not a backup file at all.
        fs::write(top.join("x"), b"hello").unwrap();
        let e = msg(open(&top.join("x"), &out, VECTOR_PASS));
        assert!(e.contains("not a backup file"), "{e}");
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_decrypted_file_that_is_no_backup_is_refused_and_writes_nothing() {
        // A correctly encrypted tar that holds something else than a backup.
        let top = scratch("nobackup");
        let other = tar::pack(&[("hello.txt", b"hi")]).unwrap();
        let file = top.join("f.embackup");
        fs::write(&file, encrypt(&other, VECTOR_PASS, &params()).unwrap()).unwrap();
        let out = top.join("out");
        let e = msg(open(&file, &out, VECTOR_PASS));
        assert!(e.contains("no valid backup"), "{e}");
        assert!(!out.exists());
        // A backup with a wrong size in it.
        let l = em_backup::layout::layout("xiao-nrf54l15").unwrap();
        let t = board_text(l, "x", None).into_bytes();
        let bad = tar::pack(&[("board.txt", &t), ("lfs.bin", b"short")]).unwrap();
        fs::write(&file, [0u8; 0]).unwrap();
        fs::remove_file(&file).unwrap();
        fs::write(&file, encrypt(&bad, VECTOR_PASS, &params()).unwrap()).unwrap();
        assert!(open(&file, &out, VECTOR_PASS).is_err());
        assert!(!out.exists());
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn nothing_is_overwritten() {
        let src = backup_dir("over");
        let top = src.parent().unwrap().to_path_buf();
        let sealed = top.join("b.embackup");
        seal(&src, &sealed, VECTOR_PASS).unwrap();
        let before = fs::read(&sealed).unwrap();
        let e = msg(seal(&src, &sealed, VECTOR_PASS));
        assert!(e.contains("exists"), "{e}");
        assert_eq!(fs::read(&sealed).unwrap(), before);
        // A non-empty directory is not opened into; a file is not either.
        let e = msg(open(&sealed, &src, VECTOR_PASS));
        assert!(e.contains("not empty"), "{e}");
        assert!(fs::read(src.join("lfs.bin")).is_ok());
        let e = msg(open(&sealed, &sealed, VECTOR_PASS));
        assert!(e.contains("not a directory"), "{e}");
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn the_passphrase_needs_ten_code_points() {
        let src = backup_dir("short");
        let top = src.parent().unwrap().to_path_buf();
        let out = top.join("o.embackup");
        for short in [
            "",
            "123456789",
            "\u{1F511}\u{1F511}\u{1F511}\u{1F511}\u{1F511}",
        ] {
            let e = msg(seal(&src, &out, short));
            assert!(e.contains("at least 10"), "{e}");
            assert!(!out.exists());
        }
        // Code points, not bytes: ten emoji are enough, and so is a NFD text of 10 after NFC.
        seal(&src, &out, &"\u{1F511}".repeat(10)).unwrap();
        assert!(check_length("0123456789").is_ok());
        assert!(check_length("e\u{0301}e\u{0301}e\u{0301}e\u{0301}e\u{0301}").is_err());
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn only_a_complete_matching_backup_is_sealed() {
        let src = backup_dir("dirs");
        let top = src.parent().unwrap().to_path_buf();
        let out = top.join("o.embackup");
        let tweak = |f: &dyn Fn(&Path)| {
            let d = backup_dir("dirs2");
            f(&d);
            let r = seal(&d, &out, VECTOR_PASS);
            fs::remove_dir_all(d.parent().unwrap()).unwrap();
            msg(r)
        };
        // A file the board does not have.
        let e = tweak(&|d| fs::write(d.join("extra.bin"), b"x").unwrap());
        assert!(e.contains("not a file of"), "{e}");
        // A changed file (`.crc` no longer matches).
        let e = tweak(&|d| {
            let mut v = fs::read(d.join("lfs.bin")).unwrap();
            v[300] ^= 1;
            fs::write(d.join("lfs.bin"), v).unwrap();
        });
        assert!(e.contains("does not match"), "{e}");
        // No `.crc`, no `board.txt`, a symlink instead of a file.
        let e = tweak(&|d| fs::remove_file(d.join(".crc")).unwrap());
        assert!(e.contains("no .crc"), "{e}");
        let e = tweak(&|d| fs::remove_file(d.join("board.txt")).unwrap());
        assert!(e.contains("no board.txt"), "{e}");
        let e = tweak(&|d| {
            fs::remove_file(d.join("bond.bin")).unwrap();
            std::os::unix::fs::symlink(d.join("lfs.bin"), d.join("bond.bin")).unwrap();
        });
        assert!(e.contains("symlink"), "{e}");
        // A missing directory.
        assert!(seal(&top.join("nope"), &out, VECTOR_PASS).is_err());
        assert!(!out.exists());
        fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn passphrase_lines_from_standard_input() {
        let read = |b: &[u8]| read_line(&mut &b[..]).map(|p| (*p).clone());
        assert_eq!(read(b"hunter2hunter2\n").unwrap(), "hunter2hunter2");
        assert_eq!(read(b"hunter2hunter2\r\n").unwrap(), "hunter2hunter2");
        assert_eq!(read(b"hunter2hunter2").unwrap(), "hunter2hunter2");
        // Only the line end is dropped; spaces count, and only the first line is read.
        assert_eq!(read(b" a b \nsecond\n").unwrap(), " a b ");
        assert_eq!(read(b"").unwrap(), "");
        assert!(read(b"\xff\xfe\n").is_err());
        let long = vec![b'a'; MAX_PASSPHRASE_BYTES as usize + 1];
        assert!(read(&long).is_err());
        assert!(read(&long[..MAX_PASSPHRASE_BYTES as usize]).is_ok());
    }
}
