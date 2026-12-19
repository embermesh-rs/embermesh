//! ESP32-S3 OTA packages (`<stem>.ota`): packaging after a build, `cargo xtask sign` and
//! `cargo xtask ota-keygen`.
//!
//! The package format is [`embermesh::ota_image`]: a 160-byte header, then the app image that
//! `espflash save-image` writes. `build` writes every package unsigned ([`FLAG_UNSIGNED`], zero
//! signature); `sign` signs it in place.
//!
//! The signing key is a 32-byte Ed25519 seed, kept as 64 hex digits: a file from `ota-keygen`
//! (`--key-file`), standard input (`--key-stdin`, what CI uses), or, in CI only, the variable
//! [`SIGNING_KEY_ENV`]. It is never printed, never put in an error message, and wiped from memory
//! after use. `sign` refuses an image whose key block (marker, public key, flavour; the firmware
//! build embeds [`PUBKEY_ENV`] there) does not hold the matching public key and the release
//! flavour, so neither a dev image (which accepts unsigned updates) nor a bench image is ever
//! shipped signed.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use embermesh::ota_image::{
    self, APP_PREFIX_LEN, FLAG_UNSIGNED, FLAVOUR_BENCH, FLAVOUR_RELEASE, HEADER_LEN, KeyBlockError,
    KeyPolicy, OtaHeader, find_key_block,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::table::{self, Chip, Image, Role};
use crate::{Error, Result};

/// Roles whose ESP32-S3 images take OTA updates, and so get a `.ota` package.
pub const OTA_ROLES: [Role; 8] = [
    Role::Companion,
    Role::Repeater,
    Role::RoomServer,
    Role::RepeaterUplink,
    Role::RoomServerUplink,
    Role::RepeaterBridgeRs232,
    Role::RepeaterBridgeEspnow,
    Role::Observer,
];
/// The build variable with the OTA public key (64 hex digits) the `fw-esp` build embeds.
pub const PUBKEY_ENV: &str = "EM_OTA_PUBKEY";
/// The variable with the signing key seed (64 hex digits), read by `sign` without `--key-file`.
pub const SIGNING_KEY_ENV: &str = "EM_OTA_SIGNING_KEY";
/// File name of the seed `ota-keygen` writes.
pub const KEY_FILE_NAME: &str = "em-ota-signing-key.hex";
/// The most bytes of key input read (64 hex digits and a line end fit easily).
const KEY_INPUT_MAX: usize = 129;
/// The largest package `sign` reads (larger than any ESP32-S3 app slot).
const PACKAGE_MAX: u64 = 32 * 1024 * 1024;
/// Length of an Ed25519 seed and public key.
const KEY_LEN: usize = 32;

/// Whether `img` gets a `.ota` package: an ESP32-S3 image of a role in [`OTA_ROLES`].
pub fn gets_ota(img: &Image) -> bool {
    img.chip == Chip::Esp32s3 && OTA_ROLES.contains(&img.role)
}

/// The board and role names a package for `img` carries, as the firmware defines them
/// (`embermesh::ota_image`); `None` for a board or role without OTA packages. The `*-uplink` and
/// `repeater-bridge-*` images carry the role of the plain image (`repeater`, `room-server`): the
/// device compares the role it runs, so the plain, uplink and bridge images of a role replace
/// each other over the air.
pub fn package_names(img: &Image) -> Option<(&'static str, &'static str)> {
    use embermesh::role::RoleKind;
    let board = match img.board {
        table::Board::XiaoEsp32s3 => ota_image::BOARD_XIAO_ESP32S3,
        table::Board::Rak3112 => ota_image::BOARD_RAK3112,
        table::Board::LilygoTdeck => ota_image::BOARD_LILYGO_TDECK,
        table::Board::HeltecV3 => ota_image::BOARD_HELTEC_V3,
        table::Board::HeltecV4 => ota_image::BOARD_HELTEC_V4,
        table::Board::HeltecV4R8 => ota_image::BOARD_HELTEC_V4R8,
        table::Board::LilygoTbeam1w => ota_image::BOARD_LILYGO_TBEAM_1W,
        _ => return None,
    };
    let kind = match img.role.base() {
        Role::Companion => RoleKind::Companion,
        Role::Repeater => RoleKind::Repeater,
        Role::RoomServer => RoleKind::RoomServer,
        Role::Sensor => RoleKind::Sensor,
        Role::Kiss => RoleKind::KissModem,
        Role::Observer => RoleKind::Observer,
        // `base` never returns an uplink or bridge role.
        Role::Maint
        | Role::Wipe
        | Role::Bringup
        | Role::P256Selftest
        | Role::RepeaterUplink
        | Role::RoomServerUplink
        | Role::RepeaterBridgeRs232
        | Role::RepeaterBridgeEspnow => return None,
    };
    Some((board, ota_image::role_name(kind)))
}

fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Builds the unsigned package of the app image `app_bin`: [`FLAG_UNSIGNED`], zero signature.
///
/// # Errors
///
/// `board`, `role` or `version` is not 1 to 16 printable ASCII characters; the image is not an
/// ESP32-S3 app image or is larger than 4 GiB.
pub fn package_unsigned(app_bin: &[u8], board: &str, role: &str, version: &str) -> Result<Vec<u8>> {
    let field = |what: &str, s: &str| {
        ota_image::text_field(s).ok_or_else(|| {
            Error::from(format!(
                "OTA package: {what} `{s}` is not 1 to 16 printable ASCII characters"
            ))
        })
    };
    let (board, role, version) = (
        field("board", board)?,
        field("role", role)?,
        field("version", version)?,
    );
    let image_len = u32::try_from(app_bin.len())
        .map_err(|_| Error::from("OTA package: the app image is larger than 4 GiB"))?;
    app_prefix(app_bin)?;
    let header = OtaHeader {
        flags: FLAG_UNSIGNED,
        board,
        role,
        version,
        image_len,
        image_sha256: sha256(app_bin),
        signature: [0; 64],
    };
    let mut out = Vec::with_capacity(HEADER_LEN + app_bin.len());
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(app_bin);
    Ok(out)
}

/// Checks that `body` starts like an ESP32-S3 app image.
fn app_prefix(body: &[u8]) -> Result<()> {
    body.first_chunk::<APP_PREFIX_LEN>()
        .ok_or(ota_image::HeaderError::NotAppImage)
        .and_then(ota_image::check_app_prefix)
        .map_err(|_| Error::from("the image is not an ESP32-S3 app image"))
}

/// A package that passed every check `sign` makes before it signs.
struct Checked {
    header: OtaHeader,
    /// The release public key built into the image (not all zero).
    key: [u8; KEY_LEN],
}

/// Checks a package for signing: the header parses, board and role name an OTA image of the
/// table, length and hash match the body, the body is an app image and carries a release key.
fn check_package(pkg: &[u8]) -> Result<Checked> {
    let (raw, body) = pkg
        .split_first_chunk::<HEADER_LEN>()
        .ok_or("shorter than an OTA package header")?;
    let header = OtaHeader::parse(raw)
        .map_err(|e| Error::from(format!("not a valid OTA package header: {e}")))?;
    let (Some(board), Some(role), Some(_)) =
        (header.board_str(), header.role_str(), header.version_str())
    else {
        return Err(Error::from(
            "the header's board, role or version is not printable text",
        ));
    };
    let Some(img) = table::IMAGES
        .iter()
        .find(|i| gets_ota(i) && package_names(i) == Some((board, role)))
    else {
        return Err(Error::from(format!(
            "no ESP32-S3 OTA image for board `{board}` and role `{role}`"
        )));
    };
    let body_len = u32::try_from(body.len()).map_err(|_| Error::from("package too large"))?;
    // Board and role as the device compares them. The slot bound is the device's business; here
    // only the header and the body must agree.
    let (board, role) = package_names(img).ok_or("no package names for the image")?;
    ota_image::check_header(&header, board, role, body_len, u32::MAX).map_err(|e| {
        Error::from(format!(
            "header does not match the image ({e}): {} image bytes, header says {}",
            body.len(),
            header.image_len
        ))
    })?;
    app_prefix(body)?;
    if sha256(body) != header.image_sha256 {
        return Err(Error::from("the image's SHA-256 does not match the header"));
    }
    let (key, flavour) = find_key_block(body).map_err(|e| {
        let why = match e {
            KeyBlockError::Missing => {
                "it was not built by a firmware that embeds the OTA key".to_string()
            }
            other => other.to_string(),
        };
        Error::from(format!(
            "the image carries no single valid OTA key block ({why}); refusing to sign"
        ))
    })?;
    if flavour == FLAVOUR_BENCH {
        return Err(Error::from(
            "a bench image (built with bench-only features such as fault-test or dev-stats): \
             never signed for release",
        ));
    }
    if flavour != FLAVOUR_RELEASE {
        return Err(Error::from("unknown image flavour; refusing to sign"));
    }
    if key == [0; KEY_LEN] {
        return Err(Error::from(format!(
            "a dev image (built without {PUBKEY_ENV}): it accepts unsigned updates from anyone, \
             refusing to sign it"
        )));
    }
    Ok(Checked { header, key })
}

/// Signs the package `pkg` in place with the Ed25519 seed `seed`: clears [`FLAG_UNSIGNED`] and
/// writes the signature over the signed header bytes. Signing is deterministic, so signing a
/// signed package again gives the same bytes.
///
/// # Errors
///
/// The package fails a check (header, board and role, length, hash, app image), the image is a
/// dev image or has no key marker, or the image's key is not this seed's public key. `pkg` is
/// unchanged on error. No error message holds key material.
pub fn sign_package(pkg: &mut [u8], seed: &Zeroizing<[u8; KEY_LEN]>) -> Result<()> {
    let Checked { mut header, key } = check_package(pkg)?;
    let signer = SigningKey::from_bytes(seed);
    if signer.verifying_key().to_bytes() != key {
        return Err(Error::from(format!(
            "the image was built for another OTA key: its {PUBKEY_ENV} is not the public key of \
             this signing key"
        )));
    }
    header.flags &= !FLAG_UNSIGNED;
    header.signature = [0; 64];
    let unsigned = header.encode();
    header.signature = signer.sign(OtaHeader::signed_bytes(&unsigned)).to_bytes();
    let raw = header.encode();
    // The device's own check, so a package that leaves here verifies there.
    ota_image::check_signature(&raw, &header, &KeyPolicy::Release(key))
        .map_err(|e| Error::from(format!("the new signature does not verify: {e}")))?;
    pkg[..HEADER_LEN].copy_from_slice(&raw);
    Ok(())
}

fn nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Decodes exactly 64 hex digits (surrounding whitespace ignored) into 32 bytes.
fn parse_hex32(text: &[u8]) -> Option<Zeroizing<[u8; KEY_LEN]>> {
    let t = text.trim_ascii();
    if t.len() != 2 * KEY_LEN {
        return None;
    }
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    for (b, [hi, lo]) in out.iter_mut().zip(t.as_chunks::<2>().0) {
        *b = (nibble(*hi)? << 4) | nibble(*lo)?;
    }
    Some(out)
}

/// Lowercase hex of `bytes`.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The git work tree `path` (absolute, canonical) is in: the nearest directory with a `.git`.
fn git_tree(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|d| d.join(".git").symlink_metadata().is_ok())
}

/// Refuses `dir` (an existing, canonical directory) if it is in a git work tree. Two checks: a
/// `.git` (directory, or the file of a worktree) in `dir` or a parent, and `git rev-parse
/// --is-inside-work-tree` run in `dir` with this process's environment (so `GIT_DIR` and
/// `GIT_WORK_TREE` count). A bare repository used for dotfiles with its work tree set only in
/// a config or alias, not in the environment, cannot be detected. Without git the check refuses
/// unless `EMBERMESH_ALLOW_NO_GIT=1`.
fn check_outside_git(shown: &dyn std::fmt::Display, dir: &Path) -> Result<()> {
    use crate::backup::safety::{GitState, allow_no_git_from_env, git_state};
    let inside = |top: &Path| {
        Error::from(format!(
            "{shown} is inside the git work tree {}: keep the OTA signing key outside any \
             repository",
            top.display()
        ))
    };
    if let Some(top) = git_tree(dir) {
        return Err(inside(top));
    }
    match git_state(dir)? {
        GitState::Outside => Ok(()),
        GitState::Missing if allow_no_git_from_env() => Ok(()),
        GitState::Missing => Err(Error::from(format!(
            "git not found, cannot tell whether {shown} is in a git work tree \
             (EMBERMESH_ALLOW_NO_GIT=1 to override)"
        ))),
        GitState::Ignored | GitState::Tracked => Err(inside(dir)),
    }
}

/// Where `sign` takes the signing key from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// A key file (`--key-file`), as `ota-keygen` writes it.
    File(PathBuf),
    /// Standard input (`--key-stdin`): the path CI uses.
    Stdin,
    /// The variable [`SIGNING_KEY_ENV`] (CI only).
    Env,
}

/// Reads a seed (64 hex digits, surrounding whitespace allowed) from `r`: at most
/// [`KEY_INPUT_MAX`] bytes, into memory that is wiped afterwards.
fn read_seed(r: impl Read, what: &dyn std::fmt::Display) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    // Capacity above the limit, so reading never reallocates and leaves no copy behind.
    let mut buf = Zeroizing::new(Vec::with_capacity(2 * KEY_INPUT_MAX + 2));
    r.take(KEY_INPUT_MAX as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| Error::from(format!("{what}: {e}")))?;
    if buf.len() > KEY_INPUT_MAX {
        return Err(Error::from(format!("{what} is too large for a key")));
    }
    parse_hex32(&buf).ok_or_else(|| {
        Error::from(format!(
            "{what} does not hold an OTA signing key (64 hex digits)"
        ))
    })
}

/// Reads the seed from a key file. The file must be a regular file (checked before it is
/// opened, so a FIFO cannot block the read) with one link, of the current user, that group and
/// others cannot access at all (mode `0600` or stricter), outside any git work tree.
///
/// # Errors
///
/// The file is missing, not a regular file, hard-linked, not the user's, accessible by group or
/// others, inside a git work tree, or does not hold exactly 64 hex digits. The error names the
/// file, never its content.
pub fn load_key_file(path: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let shown = path.display();
    let io = |e: std::io::Error| Error::from(format!("{shown}: {e}"));
    let canon = fs::canonicalize(path).map_err(io)?;
    let check = |meta: &fs::Metadata| -> Result<()> {
        if !meta.is_file() {
            return Err(Error::from(format!("{shown} is not a regular file")));
        }
        if meta.nlink() != 1 {
            return Err(Error::from(format!(
                "{shown} has other hard links; keep the key in a single file"
            )));
        }
        if Some(meta.uid()) != crate::backup::safety::current_uid() {
            return Err(Error::from(format!("{shown} is not your file")));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(Error::from(format!(
                "{shown} is open to group or others (mode {:03o}): `chmod 600` it, and treat the \
                 key as exposed if others could read it",
                meta.mode() & 0o777
            )));
        }
        Ok(())
    };
    check(&fs::symlink_metadata(&canon).map_err(io)?)?;
    let dir = canon
        .parent()
        .ok_or_else(|| Error::from(format!("{shown} has no directory")))?;
    check_outside_git(&shown, dir)?;
    let file = fs::File::open(&canon).map_err(io)?;
    // Again on the opened file, so a swap after the first check cannot change what is read.
    check(&file.metadata().map_err(io)?)?;
    read_seed(file, &shown)
}

/// The seed from `source`.
///
/// # Errors
///
/// See [`load_key_file`]; standard input or the variable is empty, too long, or not 64 hex
/// digits.
pub fn load_key(source: &KeySource) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    match source {
        KeySource::File(p) => load_key_file(p),
        KeySource::Stdin => {
            // Read through an unbuffered handle on fd 0: the buffer of `io::stdin()` would keep
            // a copy of the key that is never wiped.
            let fd = std::io::stdin()
                .as_fd()
                .try_clone_to_owned()
                .map_err(|e| Error::from(format!("standard input: {e}")))?;
            read_seed(fs::File::from(fd), &"standard input")
        }
        KeySource::Env => {
            use std::os::unix::ffi::OsStringExt;
            let value = Zeroizing::new(
                std::env::var_os(SIGNING_KEY_ENV)
                    .map(OsStringExt::into_vec)
                    .unwrap_or_default(),
            );
            if value.trim_ascii().is_empty() {
                return Err(Error::from(format!(
                    "no signing key: pass --key-file <path> or --key-stdin (or, in CI, set \
                     {SIGNING_KEY_ENV})"
                )));
            }
            if value.len() > KEY_INPUT_MAX {
                return Err(Error::from(format!(
                    "{SIGNING_KEY_ENV} is too large for a key"
                )));
            }
            parse_hex32(&value)
                .ok_or_else(|| Error::from(format!("{SIGNING_KEY_ENV} is not 64 hex digits")))
        }
    }
}

/// `cargo xtask sign`: opens every file read-write, checks and signs it in memory, then writes
/// the headers back in place through the same handles. Nothing is written unless every file can
/// be signed.
///
/// # Errors
///
/// No usable key, a file cannot be read or written or is not a regular file, or a package is
/// refused (see [`sign_package`]).
pub fn sign_files(files: &[PathBuf], key: &KeySource) -> Result<()> {
    let seed = load_key(key)?;
    let mut signed = Vec::with_capacity(files.len());
    for f in files {
        let shown = f.display();
        let io = |e: std::io::Error| Error::from(format!("{shown}: {e}"));
        // Checked before the open, so a FIFO cannot block it.
        if !fs::metadata(f).map_err(io)?.is_file() {
            return Err(Error::from(format!("{shown} is not a regular file")));
        }
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(f)
            .map_err(io)?;
        let meta = file.metadata().map_err(io)?;
        if !meta.is_file() {
            return Err(Error::from(format!("{shown} is not a regular file")));
        }
        if meta.len() > PACKAGE_MAX {
            return Err(Error::from(format!(
                "{shown} is too large for an OTA package"
            )));
        }
        let mut pkg = Vec::new();
        (&mut file)
            .take(PACKAGE_MAX + 1)
            .read_to_end(&mut pkg)
            .map_err(io)?;
        if pkg.len() as u64 > PACKAGE_MAX {
            return Err(Error::from(format!(
                "{shown} is too large for an OTA package"
            )));
        }
        sign_package(&mut pkg, &seed).map_err(|e| Error::from(format!("{shown}: {e}")))?;
        let mut raw = [0u8; HEADER_LEN];
        raw.copy_from_slice(&pkg[..HEADER_LEN]);
        signed.push((file, raw));
    }
    for (f, (file, raw)) in files.iter().zip(&signed) {
        let shown = f.display();
        file.write_all_at(raw, 0)
            .and_then(|()| file.sync_all())
            .map_err(|e| Error::from(format!("{shown}: {e}")))?;
        println!("signed {shown}");
    }
    Ok(())
}

/// 32 bytes from the kernel's random source.
fn random_seed() -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let mut seed = Zeroizing::new([0u8; KEY_LEN]);
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut *seed))
        .map_err(|e| Error::from(format!("/dev/urandom: {e}")))?;
    if *seed == [0; KEY_LEN] {
        return Err(Error::from("/dev/urandom returned zeros"));
    }
    Ok(seed)
}

/// Makes (or checks) the private directory `dir` for a key: outside any git work tree, the
/// user's, mode `0700` or stricter. Every directory it creates is checked afterwards to be a
/// real directory (not a symlink) of the user. Returns its canonical path.
fn key_dir(dir: &Path) -> Result<PathBuf> {
    let shown = dir.display();
    let io = |e: std::io::Error| Error::from(format!("{shown}: {e}"));
    let me = crate::backup::safety::current_uid();
    let abs = std::path::absolute(dir).map_err(io)?;
    // Before anything is created: the nearest directory that exists decides.
    let existing = abs
        .ancestors()
        .find(|a| a.symlink_metadata().is_ok())
        .ok_or_else(|| Error::from(format!("{shown}: no existing parent")))?;
    let base = fs::canonicalize(existing).map_err(io)?;
    if !base.is_dir() {
        return Err(Error::from(format!(
            "{} is not a directory",
            existing.display()
        )));
    }
    check_outside_git(&shown, &base)?;
    let missing = abs
        .strip_prefix(existing)
        .map_err(|_| Error::from(format!("{shown}: cannot resolve the path")))?
        .to_path_buf();
    if !missing.as_os_str().is_empty() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&abs)
            .map_err(io)?;
        // Each directory made here must be a real directory of this user.
        let mut d = base.clone();
        for c in missing.components() {
            d.push(c);
            let m = fs::symlink_metadata(&d).map_err(io)?;
            if !m.file_type().is_dir() || Some(m.uid()) != me {
                return Err(Error::from(format!(
                    "{} is not a directory of yours",
                    d.display()
                )));
            }
        }
    }
    let canon = fs::canonicalize(&abs).map_err(io)?;
    let m = fs::symlink_metadata(&canon).map_err(io)?;
    if !m.file_type().is_dir() {
        return Err(Error::from(format!("{shown} is not a directory")));
    }
    if Some(m.uid()) != me || m.mode() & 0o077 != 0 {
        return Err(Error::from(format!(
            "{shown} must be your directory and closed to group and others (`chmod 700`)"
        )));
    }
    check_outside_git(&shown, &canon)?;
    Ok(canon)
}

/// `cargo xtask ota-keygen`: writes a new random seed as 64 hex digits to
/// `<dir>/`[`KEY_FILE_NAME`] (mode `0600`; `dir` mode `0700`), outside any git work tree.
/// Returns the file and the public key. An existing key file is never overwritten.
///
/// # Errors
///
/// `dir` is in a git work tree, open to others or not a directory; the key file exists; I/O.
pub fn keygen(dir: &Path) -> Result<(PathBuf, [u8; KEY_LEN])> {
    let dir = key_dir(dir)?;
    let path = dir.join(KEY_FILE_NAME);
    let seed = random_seed()?;
    let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    let mut text = Zeroizing::new(String::with_capacity(2 * KEY_LEN + 1));
    for b in seed.iter() {
        for n in [b >> 4, b & 0xF] {
            text.push(char::from_digit(u32::from(n), 16).expect("a nibble is a hex digit"));
        }
    }
    text.push('\n');
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                Error::from(format!(
                    "{} already exists; not overwriting a key",
                    path.display()
                ))
            } else {
                Error::from(format!("{}: {e}", path.display()))
            }
        })?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
    Ok((path, public))
}

/// What `ota-keygen` prints: the public key and how to install both halves.
pub fn keygen_instructions(path: &Path, public: &[u8; KEY_LEN]) -> String {
    let hex = to_hex(public);
    let p = path.display();
    format!(
        "OTA signing key written to {p} (keep it private, and keep an offline backup: a lost key \
         means signed images cannot be updated over the air any more).\n\
         public key: {hex}\n\
         \n\
         GitHub, repository settings:\n  \
           variable {PUBKEY_ENV} = {hex}\n    \
             gh variable set {PUBKEY_ENV} --body {hex}\n  \
           secret {SIGNING_KEY_ENV} = the content of the key file, in the protected `release` \
         environment\n    \
             gh secret set {SIGNING_KEY_ENV} --env release < {p}\n\
         CI signs through standard input, so the key is not in the environment of cargo:\n  \
           printf '%s\\n' \"${SIGNING_KEY_ENV}\" | env -u {SIGNING_KEY_ENV} cargo xtask sign \
         --key-stdin fw-esp/out/*.ota\n\
         ({SIGNING_KEY_ENV} itself is read only without --key-file and --key-stdin, for CI.)\n\
         Local: build with `{PUBKEY_ENV}={hex} cargo xtask build ...`, then\n  \
           cargo xtask sign fw-esp/out/<image>.ota --key-file {p}"
    )
}

/// Checks the value of [`PUBKEY_ENV`]. Unset or empty: `None` (a dev build). Otherwise it must be
/// 64 hex digits of a valid Ed25519 public key that is not all zero; returned in lowercase.
///
/// # Errors
///
/// Not 64 hex digits, all zero, or not a usable Ed25519 public key.
pub fn check_pubkey(value: Option<&[u8]>) -> Result<Option<String>> {
    let Some(v) = value.filter(|v| !v.trim_ascii().is_empty()) else {
        return Ok(None);
    };
    let key =
        parse_hex32(v).ok_or_else(|| Error::from(format!("{PUBKEY_ENV} is not 64 hex digits")))?;
    if *key == [0; KEY_LEN] {
        return Err(Error::from(format!(
            "{PUBKEY_ENV} is all zero (the dev-image marker); unset it for a dev build"
        )));
    }
    match VerifyingKey::from_bytes(&key) {
        Ok(k) if !k.is_weak() => Ok(Some(to_hex(&*key))),
        _ => Err(Error::from(format!(
            "{PUBKEY_ENV} is not a valid Ed25519 public key"
        ))),
    }
}

/// [`check_pubkey`] of this process's environment.
///
/// # Errors
///
/// See [`check_pubkey`].
pub fn pubkey_from_env() -> Result<Option<String>> {
    check_pubkey(
        std::env::var_os(PUBKEY_ENV)
            .as_deref()
            .map(OsStrExt::as_bytes),
    )
}

/// Writes `<out>/<stem>.ota`, the unsigned package of `<out>/<stem>.bin`, for an image in
/// [`OTA_ROLES`]; other images get none. Version: [`embermesh::version::VERSION_SHORT`].
///
/// # Errors
///
/// The `.bin` cannot be read or is not an app image; the package cannot be written.
pub fn write_for_image(img: &Image, stem: &str, out: &Path) -> Result<()> {
    if !gets_ota(img) {
        return Ok(());
    }
    let bin_path = out.join(format!("{stem}.bin"));
    let app =
        fs::read(&bin_path).map_err(|e| Error::from(format!("{}: {e}", bin_path.display())))?;
    let (board, role) = package_names(img)
        .ok_or_else(|| Error::from(format!("{}: no OTA package names", img.bin)))?;
    let pkg = package_unsigned(&app, board, role, embermesh::version::VERSION_SHORT)
        .map_err(|e| Error::from(format!("{}: {e}", bin_path.display())))?;
    let path = out.join(format!("{stem}.ota"));
    fs::write(&path, pkg).map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
    println!("    OTA package (unsigned): {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use embermesh::ota_image::{HeaderError, KEY_MARKER, check_header, check_signature};

    /// Test seed, made up here; never a release key.
    const SEED: [u8; 32] = [0x5A; 32];
    const SEED_HEX: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
    const BOARD: &str = "xiao-esp32s3";

    fn seed() -> Zeroizing<[u8; 32]> {
        Zeroizing::new(SEED)
    }

    /// Every ESP32-S3 image's board and role, as `cargo xtask` names them, are the names the
    /// firmware compares a package against (`embermesh::ota_image`).
    #[test]
    fn package_names_are_the_table_names() {
        let mut boards = std::collections::HashSet::new();
        for i in table::IMAGES
            .iter()
            .filter(|i| i.chip == Chip::Esp32s3 && i.shipped)
        {
            assert_eq!(
                package_names(i),
                Some((i.board.name(), i.role.base().name())),
                "{}",
                i.bin
            );
            boards.insert(i.board.name());
        }
        let mut want: Vec<_> = ota_image::ESP_BOARDS.to_vec();
        let mut got: Vec<_> = boards.into_iter().collect();
        want.sort_unstable();
        got.sort_unstable();
        assert_eq!(got, want);
        // The debug-only ESP32-S3 rows (the T-Deck UI stress bench image) carry none.
        for i in table::IMAGES
            .iter()
            .filter(|i| i.chip == Chip::Esp32s3 && !i.shipped)
        {
            assert_eq!(package_names(i), None, "{}", i.bin);
            assert!(!gets_ota(i), "{}", i.bin);
        }
        // Images without OTA packages have no names on another chip.
        for i in table::IMAGES.iter().filter(|i| i.chip != Chip::Esp32s3) {
            assert_eq!(package_names(i), None, "{}", i.bin);
        }
    }

    fn public(seed: &[u8; 32]) -> [u8; 32] {
        SigningKey::from_bytes(seed).verifying_key().to_bytes()
    }

    /// A fake release ESP32-S3 app image with a key block for `key` (none for `None`).
    fn app(key: Option<[u8; 32]>) -> Vec<u8> {
        app_flavour(key, FLAVOUR_RELEASE)
    }

    fn app_flavour(key: Option<[u8; 32]>, flavour: u8) -> Vec<u8> {
        let mut a = vec![0u8; 16];
        a[0] = 0xE9;
        a[12] = 0x09;
        a.extend((0..300u32).map(|i| (i * 7) as u8));
        if let Some(k) = key {
            a.extend_from_slice(&KEY_MARKER);
            a.extend_from_slice(&k);
            a.push(flavour);
        }
        a.extend_from_slice(b"tail of the image");
        a
    }

    fn pkg(app: &[u8]) -> Vec<u8> {
        package_unsigned(app, BOARD, "repeater", "v1.19.0.1").unwrap()
    }

    fn header_of(p: &[u8]) -> ([u8; HEADER_LEN], OtaHeader) {
        let raw: [u8; HEADER_LEN] = p[..HEADER_LEN].try_into().unwrap();
        (raw, OtaHeader::parse(&raw).unwrap())
    }

    /// Signs and checks that the error text holds no key material.
    fn sign_err(p: &mut [u8]) -> String {
        let before = p.to_vec();
        let e = sign_package(p, &seed()).unwrap_err().to_string();
        assert_eq!(p, &before[..], "a refused package is unchanged");
        no_key_in(&e);
        e
    }

    fn no_key_in(text: &str) {
        let lower = text.to_lowercase();
        assert!(!lower.contains(&SEED_HEX[..16]), "{text}");
        assert!(!lower.contains(&to_hex(&public(&SEED))[..16]), "{text}");
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-ota-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
        d
    }

    fn write_key(dir: &Path, mode: u32) -> PathBuf {
        let p = dir.join("key.hex");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&p)
            .unwrap()
            .write_all(format!("{SEED_HEX}\n").as_bytes())
            .unwrap();
        fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn package_round_trip() {
        let a = app(Some(public(&SEED)));
        let p = pkg(&a);
        assert_eq!(p.len(), HEADER_LEN + a.len());
        assert_eq!(&p[HEADER_LEN..], &a[..]);
        let (raw, h) = header_of(&p);
        assert_eq!(h.flags, FLAG_UNSIGNED);
        assert_eq!(h.signature, [0; 64]);
        assert_eq!(h.board_str(), Some(BOARD));
        assert_eq!(h.role_str(), Some("repeater"));
        assert_eq!(h.version_str(), Some("v1.19.0.1"));
        assert_eq!(h.image_len as usize, a.len());
        assert_eq!(h.image_sha256, sha256(&a));
        assert_eq!(
            check_header(&h, BOARD, "repeater", h.image_len, 0x1B_C000),
            Ok(())
        );
        // A dev image accepts it; a release image refuses it as unsigned.
        assert_eq!(check_signature(&raw, &h, &KeyPolicy::DevUnsigned), Ok(()));
        assert_eq!(
            check_signature(&raw, &h, &KeyPolicy::Release(public(&SEED))),
            Err(HeaderError::Unsigned)
        );
        assert_eq!(pkg(&a), p, "deterministic");
    }

    #[test]
    fn package_refuses_bad_fields_and_non_app_images() {
        let a = app(None);
        for (b, r, v) in [
            ("", "repeater", "v1"),
            (BOARD, "", "v1"),
            (BOARD, "repeater", "v1.19.0.1-too-long"),
            ("xiao\u{e9}", "repeater", "v1"),
            (BOARD, "rep\nter", "v1"),
        ] {
            assert!(package_unsigned(&a, b, r, v).is_err(), "{b:?} {r:?} {v:?}");
        }
        assert!(package_unsigned(&a, BOARD, "repeater", "0123456789abcdef").is_ok());
        assert!(package_unsigned(&a[..15], BOARD, "repeater", "v1").is_err());
        assert!(package_unsigned(&[], BOARD, "repeater", "v1").is_err());
        let mut not_app = a.clone();
        not_app[0] = 0x7F;
        assert!(package_unsigned(&not_app, BOARD, "repeater", "v1").is_err());
        // The version this tree builds fits the field.
        assert!(ota_image::text_field(embermesh::version::VERSION_SHORT).is_some());
    }

    #[test]
    fn sign_verifies_with_the_device_check() {
        let key = public(&SEED);
        let mut p = pkg(&app(Some(key)));
        sign_package(&mut p, &seed()).unwrap();
        let (raw, h) = header_of(&p);
        assert_eq!(h.flags & FLAG_UNSIGNED, 0);
        assert_eq!(check_signature(&raw, &h, &KeyPolicy::Release(key)), Ok(()));
        assert_eq!(
            check_header(&h, BOARD, "repeater", h.image_len, u32::MAX),
            Ok(())
        );
        // Another key refuses it.
        assert_eq!(
            check_signature(&raw, &h, &KeyPolicy::Release(public(&[1; 32]))),
            Err(HeaderError::BadSignature)
        );
        // Deterministic, and signing again changes nothing.
        let mut again = pkg(&app(Some(key)));
        sign_package(&mut again, &seed()).unwrap();
        assert_eq!(again, p);
        let once = p.clone();
        sign_package(&mut p, &seed()).unwrap();
        assert_eq!(p, once);
        // Only the header changed.
        assert_eq!(&p[HEADER_LEN..], &app(Some(key))[..]);
    }

    #[test]
    fn sign_refuses_dev_and_unmarked_images() {
        let e = sign_err(&mut pkg(&app(None)));
        assert!(e.contains("no single valid OTA key block"), "{e}");
        let e = sign_err(&mut pkg(&app(Some([0; 32]))));
        assert!(e.contains("dev image"), "{e}");
        // Two markers: ambiguous, refused (even with the right key in both).
        let mut two = app(Some(public(&SEED)));
        two.extend_from_slice(&KEY_MARKER);
        two.extend_from_slice(&public(&SEED));
        let e = sign_err(&mut pkg(&two));
        assert!(e.contains("more than one"), "{e}");
        // A marker at the very end, with no room for the key and the flavour byte.
        let mut short = app(None);
        short.extend_from_slice(&KEY_MARKER);
        short.extend_from_slice(&public(&SEED));
        assert_eq!(find_key_block(&short), Err(KeyBlockError::Truncated));
        assert!(sign_err(&mut pkg(&short)).contains("truncated"));
    }

    #[test]
    fn sign_refuses_everything_but_release_flavour() {
        let key = public(&SEED);
        let e = sign_err(&mut pkg(&app_flavour(Some(key), FLAVOUR_BENCH)));
        assert!(e.contains("bench image"), "{e}");
        for f in [2u8, 0x7F, 0xFF] {
            let e = sign_err(&mut pkg(&app_flavour(Some(key), f)));
            assert!(e.contains("flavour"), "{f}: {e}");
        }
        // A bench dev image is refused too (as bench, the first problem found).
        assert!(sign_err(&mut pkg(&app_flavour(Some([0; 32]), FLAVOUR_BENCH))).contains("bench"));
        sign_package(&mut pkg(&app_flavour(Some(key), FLAVOUR_RELEASE)), &seed()).unwrap();
    }

    #[test]
    fn sign_refuses_another_key() {
        let e = sign_err(&mut pkg(&app(Some(public(&[9; 32])))));
        assert!(e.contains("another OTA key"), "{e}");
    }

    #[test]
    fn sign_refuses_inconsistent_packages() {
        let good = pkg(&app(Some(public(&SEED))));
        // Too short for a header; truncated body; extra byte.
        assert!(sign_err(&mut good[..HEADER_LEN - 1].to_vec()).contains("shorter"));
        let e = sign_err(&mut good[..good.len() - 1].to_vec());
        assert!(e.contains("does not match"), "{e}");
        let mut long = good.clone();
        long.push(0);
        assert!(sign_err(&mut long).contains("does not match"));
        // A changed body byte: hash.
        let mut body = good.clone();
        *body.last_mut().unwrap() ^= 1;
        assert!(sign_err(&mut body).contains("SHA-256"));
        // Bad magic.
        let mut magic = good.clone();
        magic[0] ^= 1;
        assert!(sign_err(&mut magic).contains("not a valid OTA package header"));
        // Not an app image (header rebuilt so length and hash agree).
        let mut a = app(Some(public(&SEED)));
        a[0] = 0;
        let mut h = header_of(&good).1;
        h.image_sha256 = sha256(&a);
        let mut not_app = h.encode().to_vec();
        not_app.extend_from_slice(&a);
        assert!(sign_err(&mut not_app).contains("not an ESP32-S3 app image"));
    }

    #[test]
    fn sign_refuses_boards_and_roles_without_ota() {
        let a = app(Some(public(&SEED)));
        for (board, role) in [
            ("xiao-nrf52840", "repeater"),
            ("xiaos3", "repeater"),
            (BOARD, "sensor"),
            (BOARD, "kiss"),
            (BOARD, "room_server"),
            ("nowhere", "repeater"),
        ] {
            let mut p = package_unsigned(&a, board, role, "v1").unwrap();
            let e = sign_err(&mut p);
            assert!(e.contains("no ESP32-S3 OTA image"), "{board} {role}: {e}");
        }
        for (board, role) in [
            (BOARD, "companion"),
            (BOARD, "room-server"),
            (BOARD, "observer"),
            ("rak3112", "repeater"),
            ("rak3112", "companion"),
        ] {
            let mut p = package_unsigned(&a, board, role, "v1").unwrap();
            sign_package(&mut p, &seed()).unwrap();
        }
        // Garbage after the NUL padding of a text field.
        let mut p = pkg(&a);
        p[12 + 15] = b'x';
        assert!(sign_err(&mut p).contains("not printable text"));
    }

    #[test]
    fn ota_roles_follow_the_table() {
        let with: Vec<_> = table::IMAGES
            .iter()
            .filter(|i| gets_ota(i))
            .map(|i| i.bin)
            .collect();
        assert!(with.contains(&"xiao_esp32s3_companion"));
        assert!(with.contains(&"xiao_esp32s3_observer"));
        assert!(with.contains(&"rak3112_room_server"));
        assert!(
            table::IMAGES.iter().filter(|i| gets_ota(i)).all(|i| {
                i.chip == Chip::Esp32s3 && !matches!(i.role, Role::Sensor | Role::Kiss)
            })
        );
        let none = table::find(table::Board::XiaoEsp32s3, Role::Sensor).unwrap();
        // Nothing is read for an image without OTA.
        write_for_image(none, "x", Path::new("/nonexistent")).unwrap();
        let nrf = table::find(table::Board::Rak3401, Role::Companion).unwrap();
        write_for_image(nrf, "x", Path::new("/nonexistent")).unwrap();
    }

    #[test]
    fn write_for_image_packages_the_bin() {
        let d = scratch("write");
        let img = table::find(table::Board::XiaoEsp32s3, Role::RoomServer).unwrap();
        let a = app(None);
        fs::write(d.join("s.bin"), &a).unwrap();
        write_for_image(img, "s", &d).unwrap();
        let p = fs::read(d.join("s.ota")).unwrap();
        let h = header_of(&p).1;
        assert_eq!(h.board_str(), Some("xiao-esp32s3"));
        assert_eq!(h.role_str(), Some("room-server"));
        assert_eq!(h.version_str(), Some(embermesh::version::VERSION_SHORT));
        assert_eq!(&p[HEADER_LEN..], &a[..]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// The plain and the uplink image of a role carry the same board and role in the package
    /// header, so a node that runs one accepts the other (the device compares the role it runs).
    #[test]
    fn uplink_images_carry_the_plain_role() {
        use embermesh::role::RoleKind;
        for (plain, up, kind) in [
            (Role::Repeater, Role::RepeaterUplink, RoleKind::Repeater),
            (
                Role::Repeater,
                Role::RepeaterBridgeRs232,
                RoleKind::Repeater,
            ),
            (
                Role::Repeater,
                Role::RepeaterBridgeEspnow,
                RoleKind::Repeater,
            ),
            (
                Role::RoomServer,
                Role::RoomServerUplink,
                RoleKind::RoomServer,
            ),
        ] {
            for b in [table::Board::XiaoEsp32s3, table::Board::Rak3112] {
                let (p, u) = (table::find(b, plain).unwrap(), table::find(b, up).unwrap());
                assert!(gets_ota(p) && gets_ota(u), "{}", u.bin);
                let names = package_names(u).unwrap();
                assert_eq!(package_names(p), Some(names), "{}", u.bin);
                assert_eq!(names.1, ota_image::role_name(kind));
                // A package of the uplink image passes the device's header check for the plain
                // role, and the reverse, and `sign` accepts it.
                let a = app(Some(public(&SEED)));
                let mut pkg = package_unsigned(&a, names.0, names.1, "v1").unwrap();
                let h = header_of(&pkg).1;
                check_header(&h, p.board.name(), p.role.name(), a.len() as u32, u32::MAX).unwrap();
                sign_package(&mut pkg, &seed()).unwrap();
            }
        }
        let d = scratch("uplink-pkg");
        let u = table::find(table::Board::XiaoEsp32s3, Role::RoomServerUplink).unwrap();
        fs::write(d.join("u.bin"), app(None)).unwrap();
        write_for_image(u, "u", &d).unwrap();
        let h = header_of(&fs::read(d.join("u.ota")).unwrap()).1;
        assert_eq!(h.role_str(), Some("room-server"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn hex_parsing() {
        assert_eq!(*parse_hex32(SEED_HEX.as_bytes()).unwrap(), SEED);
        assert_eq!(
            *parse_hex32(format!("  {}\r\n", SEED_HEX.to_uppercase()).as_bytes()).unwrap(),
            SEED
        );
        assert!(parse_hex32(&SEED_HEX.as_bytes()[..63]).is_none());
        assert!(parse_hex32(format!("{SEED_HEX}0").as_bytes()).is_none());
        assert!(parse_hex32(SEED_HEX.replace('a', "g").as_bytes()).is_none());
        assert!(parse_hex32(b"").is_none());
        assert!(parse_hex32("é".repeat(32).as_bytes()).is_none());
        assert_eq!(to_hex(&SEED), SEED_HEX);
    }

    #[test]
    fn pubkey_variable() {
        let key = to_hex(&public(&SEED));
        assert_eq!(check_pubkey(None).unwrap(), None);
        assert_eq!(check_pubkey(Some(b"")).unwrap(), None);
        assert_eq!(check_pubkey(Some(b"  \n")).unwrap(), None);
        assert_eq!(
            check_pubkey(Some(key.to_uppercase().as_bytes())).unwrap(),
            Some(key.clone())
        );
        for bad in [
            &key[..62],
            &"0".repeat(64)[..],
            "zz",
            // Small-order point (identity): refused as weak.
            "0100000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert!(check_pubkey(Some(bad.as_bytes())).is_err(), "{bad}");
        }
    }

    #[test]
    fn key_file_checks() {
        let d = scratch("keyfile");
        let p = write_key(&d, 0o600);
        assert_eq!(*load_key_file(&p).unwrap(), SEED);
        assert_eq!(*load_key(&KeySource::File(p.clone())).unwrap(), SEED);
        for mode in [0o640, 0o604, 0o620, 0o644] {
            fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
            let e = load_key_file(&p).unwrap_err().to_string();
            assert!(e.contains("open to group or others"), "{mode:o}: {e}");
            no_key_in(&e);
        }
        fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o400)).unwrap();
        assert!(load_key_file(&p).is_ok());
        // Not hex, and too large: the error never quotes the content.
        let bad = d.join("bad.hex");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&bad)
            .unwrap()
            .write_all(format!("{}x", &SEED_HEX[..63]).as_bytes())
            .unwrap();
        let e = load_key_file(&bad).unwrap_err().to_string();
        assert!(e.contains("64 hex digits"), "{e}");
        no_key_in(&e);
        let big = d.join("big.hex");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&big)
            .unwrap()
            .write_all(SEED_HEX.repeat(3).as_bytes())
            .unwrap();
        let e = load_key_file(&big).unwrap_err().to_string();
        assert!(e.contains("too large"), "{e}");
        no_key_in(&e);
        assert!(load_key_file(&d.join("missing")).is_err());
        assert!(
            load_key_file(&d)
                .unwrap_err()
                .to_string()
                .contains("regular file")
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn key_file_in_a_git_tree_is_refused() {
        let d = scratch("keygit");
        fs::create_dir(d.join(".git")).unwrap();
        let sub = d.join("a");
        fs::DirBuilder::new().mode(0o700).create(&sub).unwrap();
        let p = write_key(&sub, 0o600);
        let e = load_key_file(&p).unwrap_err().to_string();
        assert!(e.contains("git work tree"), "{e}");
        no_key_in(&e);
        // A worktree's `.git` is a file.
        fs::remove_dir(d.join(".git")).unwrap();
        fs::write(d.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert!(load_key_file(&p).unwrap_err().to_string().contains("git"));
        // A symlink from outside into the tree is resolved first.
        let out = scratch("keylink");
        let link = out.join("key.hex");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(
            load_key_file(&link)
                .unwrap_err()
                .to_string()
                .contains("git")
        );
        fs::remove_dir_all(&d).unwrap();
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn keygen_writes_a_private_key_once() {
        let d = scratch("keygen");
        let dir = d.join("new/keys");
        let (path, public_key) = keygen(&dir).unwrap();
        assert_eq!(path, fs::canonicalize(&dir).unwrap().join(KEY_FILE_NAME));
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o077, 0);
        let seed = load_key_file(&path).unwrap();
        assert_eq!(public(&seed), public_key);
        let text = keygen_instructions(&path, &public_key);
        assert!(text.contains(&to_hex(&public_key)));
        assert!(text.contains("EM_OTA_PUBKEY") && text.contains("EM_OTA_SIGNING_KEY"));
        assert!(!text.contains(&to_hex(&*seed)), "the seed is never printed");
        // A package built for this key signs with it.
        let mut p = pkg(&app(Some(public_key)));
        sign_package(&mut p, &seed).unwrap();
        // Never overwritten.
        let e = keygen(&dir).unwrap_err().to_string();
        assert!(e.contains("already exists"), "{e}");
        assert_eq!(*load_key_file(&path).unwrap(), *seed);
        // Two runs give two keys.
        let (_, other) = keygen(&d.join("other")).unwrap();
        assert_ne!(other, public_key);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn keygen_refuses_git_trees_and_open_dirs() {
        let d = scratch("keygengit");
        fs::create_dir(d.join(".git")).unwrap();
        let e = keygen(&d.join("deep/keys")).unwrap_err().to_string();
        assert!(e.contains("git work tree"), "{e}");
        assert!(!d.join("deep").exists(), "nothing is created in a git tree");
        let e = keygen(&d).unwrap_err().to_string();
        assert!(e.contains("git work tree"), "{e}");
        let open = scratch("keygenopen");
        fs::set_permissions(&open, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let e = keygen(&open).unwrap_err().to_string();
        assert!(e.contains("chmod 700"), "{e}");
        let file = open.join("f");
        fs::write(&file, "").unwrap();
        assert!(
            keygen(&file)
                .unwrap_err()
                .to_string()
                .contains("not a directory")
        );
        fs::remove_dir_all(&d).unwrap();
        fs::remove_dir_all(&open).unwrap();
    }

    #[test]
    fn sign_files_is_all_or_nothing_and_in_place() {
        let d = scratch("signfiles");
        let key = write_key(&d, 0o600);
        let good = d.join("good.ota");
        let dev = d.join("dev.ota");
        let unsigned = pkg(&app(Some(public(&SEED))));
        fs::write(&good, &unsigned).unwrap();
        fs::write(&dev, pkg(&app(Some([0; 32])))).unwrap();
        let e = sign_files(&[good.clone(), dev.clone()], &KeySource::File(key.clone()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("dev.ota") && e.contains("dev image"), "{e}");
        no_key_in(&e);
        assert_eq!(fs::read(&good).unwrap(), unsigned, "nothing written");
        sign_files(std::slice::from_ref(&good), &KeySource::File(key.clone())).unwrap();
        let mut want = unsigned.clone();
        sign_package(&mut want, &seed()).unwrap();
        assert_eq!(fs::read(&good).unwrap(), want);
        let k = KeySource::File(key.clone());
        assert!(sign_files(&[d.join("missing.ota")], &k).is_err());
        // A directory or a FIFO is refused before it is opened (a FIFO would block the read).
        assert!(
            sign_files(std::slice::from_ref(&d), &k)
                .unwrap_err()
                .to_string()
                .contains("regular file")
        );
        let fifo = d.join("fifo.ota");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let e = sign_files(std::slice::from_ref(&fifo), &k)
            .unwrap_err()
            .to_string();
        assert!(e.contains("regular file"), "{e}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn seed_input_limits() {
        let what: &dyn std::fmt::Display = &"input";
        assert_eq!(*read_seed(SEED_HEX.as_bytes(), what).unwrap(), SEED);
        // 64 digits, CRLF and padding up to the 129-byte limit are fine; one more is not.
        let padded = format!("{SEED_HEX}{}", " ".repeat(KEY_INPUT_MAX - 64));
        assert_eq!(*read_seed(padded.as_bytes(), what).unwrap(), SEED);
        let over = format!("{padded} ");
        let e = read_seed(over.as_bytes(), what).unwrap_err().to_string();
        assert!(e.contains("too large"), "{e}");
        no_key_in(&e);
        for bad in ["", "\n", &SEED_HEX[..63], &format!("{SEED_HEX}{SEED_HEX}")] {
            let e = read_seed(bad.as_bytes(), what).unwrap_err().to_string();
            no_key_in(&e);
        }
    }

    #[test]
    fn key_file_fifo_and_hard_links_are_refused() {
        let d = scratch("keyspecial");
        let fifo = d.join("fifo.hex");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        fs::set_permissions(&fifo, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        // Refused before the open, which would block.
        let e = load_key_file(&fifo).unwrap_err().to_string();
        assert!(e.contains("regular file"), "{e}");
        let p = write_key(&d, 0o600);
        fs::hard_link(&p, d.join("second")).unwrap();
        let e = load_key_file(&p).unwrap_err().to_string();
        assert!(e.contains("hard links"), "{e}");
        no_key_in(&e);
        fs::remove_file(d.join("second")).unwrap();
        assert!(load_key_file(&p).is_ok());
        fs::remove_dir_all(&d).unwrap();
    }

    /// Whether `git` runs here; the tests that need it pass trivially without it.
    fn have_git() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn git_itself_is_asked_too() {
        if !have_git() {
            return;
        }
        // Inside a bare repository there is no `.git` to find, but git knows.
        let d = scratch("barerepo");
        let bare = d.join("bare.git");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q", "--bare"])
                .arg(&bare)
                .status()
                .unwrap()
                .success()
        );
        fs::set_permissions(&bare, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        assert!(git_tree(&fs::canonicalize(&bare).unwrap()).is_none());
        let e = load_key_file(&write_key(&bare, 0o600))
            .unwrap_err()
            .to_string();
        assert!(e.contains("git work tree"), "{e}");
        let e = keygen(&bare.join("keys")).unwrap_err().to_string();
        assert!(e.contains("git work tree"), "{e}");
        assert!(!bare.join("keys").exists());
        // A real work tree, found both ways.
        let wt = d.join("wt");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&wt)
                .status()
                .unwrap()
                .success()
        );
        assert!(check_outside_git(&"wt", &fs::canonicalize(&wt).unwrap()).is_err());
        // Outside: accepted.
        check_outside_git(&"d", &fs::canonicalize(&d).unwrap()).unwrap();
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn keygen_checks_the_directories_it_makes() {
        let d = scratch("keygendirs");
        let (path, _) = keygen(&d.join("a/b/c")).unwrap();
        for sub in ["a", "a/b", "a/b/c"] {
            let m = fs::symlink_metadata(d.join(sub)).unwrap();
            assert!(m.file_type().is_dir());
            assert_eq!(m.mode() & 0o077, 0, "{sub}");
        }
        assert!(path.starts_with(fs::canonicalize(&d).unwrap()));
        // A symlink to a private directory resolves to it; a symlink to an open one is refused.
        let real = scratch("keygenreal");
        let link = d.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (p, _) = keygen(&link).unwrap();
        assert_eq!(p.parent().unwrap(), fs::canonicalize(&real).unwrap());
        fs::set_permissions(&real, std::os::unix::fs::PermissionsExt::from_mode(0o750)).unwrap();
        assert!(keygen(&link).unwrap_err().to_string().contains("chmod 700"));
        fs::remove_dir_all(&d).unwrap();
        fs::remove_dir_all(&real).unwrap();
    }

    #[test]
    fn instructions_send_ci_through_stdin() {
        let t = keygen_instructions(Path::new("/k/key.hex"), &public(&SEED));
        assert!(t.contains("--key-stdin"), "{t}");
        assert!(t.contains("env -u EM_OTA_SIGNING_KEY"), "{t}");
        assert!(t.contains("for CI"), "{t}");
    }
}
