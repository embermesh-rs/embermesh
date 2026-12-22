//! The pure-Rust part of the exports: checks and encoders with no JS values, so `cargo test`
//! covers them on the host.

use em_backup::sha256::sha256;
use em_maint::args::{ReadArgs, ShaArgs, WriteArgs};
use em_maint::{Cmd, MAX_DATA, MAX_FRAME, MAX_PAYLOAD, Region, SECTOR_LEN};
use embermesh::ota_image::{
    self, HEADER_LEN, HeaderError, KeyPolicy, OtaHeader, check_app_prefix, check_header,
    check_signature,
};
use embermesh::role::RoleKind;

use crate::error::WebError;

/// The largest manifest looked at (the limit of `cargo xtask sign-manifest`).
pub const MANIFEST_MAX: usize = em_manifest::MAX_MANIFEST;
/// The largest OTA package looked at.
pub const OTA_MAX: usize = em_flashrules::MAX_IMAGE_LEN + HEADER_LEN;

/// A JS number as an unsigned integer no larger than `max`.
///
/// # Errors
///
/// `E_INPUT` for NaN, an infinity, a fraction, a negative number or one above `max`.
pub fn uint(name: &str, v: f64, max: u64) -> Result<u64, WebError> {
    // `max` is at most u32::MAX in every caller, so the comparison is exact in f64.
    if v.is_finite() && v.fract() == 0.0 && v >= 0.0 && v <= max as f64 {
        Ok(v as u64)
    } else {
        Err(WebError::input(format!(
            "{name} must be an integer from 0 to {max}"
        )))
    }
}

/// The canonical board name `name` (aliases are not accepted).
///
/// # Errors
///
/// `E_BOARD_UNKNOWN`.
pub fn canonical_board(name: &str) -> Result<&'static em_flashrules::BoardSpec, WebError> {
    em_flashrules::BOARDS
        .iter()
        .find(|b| b.name == name)
        .ok_or_else(|| WebError::board(name))
}

/// The backup layout of the canonical board `name`.
///
/// # Errors
///
/// `E_BOARD_UNKNOWN`.
pub fn canonical_layout(name: &str) -> Result<&'static em_backup::layout::Layout, WebError> {
    em_backup::layout::layout(name).ok_or_else(|| WebError::board(name))
}

// ---- manifest signature ----

/// Whether `sig` is a valid Ed25519 signature of the manifest under `pubkey` (the check of
/// [`em_manifest::verify`], the one `cargo xtask verify-manifest` runs). A key that is not a
/// usable (non-weak) Ed25519 key never verifies.
///
/// # Errors
///
/// `E_INPUT` for a key that is not 32 bytes, a signature that is not 64, or a manifest over
/// [`MANIFEST_MAX`]; `E_NO_MEMORY` if the signed message cannot be allocated.
pub fn verify_manifest(pubkey: &[u8], manifest: &[u8], sig: &[u8]) -> Result<bool, WebError> {
    let key: &[u8; 32] = pubkey
        .try_into()
        .map_err(|_| WebError::input("the manifest public key must be 32 bytes"))?;
    let sig: &[u8; 64] = sig
        .try_into()
        .map_err(|_| WebError::input("the manifest signature must be 64 bytes"))?;
    if manifest.len() > MANIFEST_MAX {
        return Err(WebError::input("the manifest is too large"));
    }
    match em_manifest::verify(key, manifest, sig) {
        Ok(()) => Ok(true),
        Err(em_manifest::VerifyError::NoMemory) => Err(WebError::no_memory()),
        Err(_) => Ok(false),
    }
}

/// The 64 signature bytes in the text of a `.sig` file.
///
/// # Errors
///
/// `E_SIG` unless the text is exactly 128 lowercase hex digits and at most one final `\n`.
pub fn parse_manifest_sig(text: &str) -> Result<Vec<u8>, WebError> {
    em_manifest::parse_sig(text.as_bytes())
        .map(|s| s.to_vec())
        .map_err(|e| WebError::new("E_SIG", e.to_string()))
}

// ---- OTA package ----

/// What a checked OTA package says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaChecked {
    /// The canonical board name. The header may carry a shorter one
    /// ([`ota_image::header_board`]).
    pub board: String,
    /// The role field (the header spelling).
    pub role: String,
    /// The version field.
    pub version: String,
    /// Bytes after the header.
    pub body_len: u32,
}

/// The role the OTA header carries for an image of xtask role `role`: the uplink and bridge
/// images carry the role of the plain image, so they replace each other over the air.
pub fn header_role(role: &str) -> Option<&'static str> {
    let kind = match role {
        "companion" => RoleKind::Companion,
        "repeater" | "repeater-uplink" | "repeater-bridge-rs232" | "repeater-bridge-espnow" => {
            RoleKind::Repeater
        }
        "room-server" | "room-server-uplink" => RoleKind::RoomServer,
        "sensor" => RoleKind::Sensor,
        "kiss" => RoleKind::KissModem,
        "observer" => RoleKind::Observer,
        _ => return None,
    };
    Some(ota_image::role_name(kind))
}

fn ota_code(e: HeaderError) -> &'static str {
    match e {
        HeaderError::Magic => "E_OTA_MAGIC",
        HeaderError::Format => "E_OTA_FORMAT",
        HeaderError::Board => "E_OTA_BOARD",
        HeaderError::Role => "E_OTA_ROLE",
        HeaderError::TooLarge => "E_OTA_TOO_LARGE",
        HeaderError::LengthMismatch => "E_OTA_LENGTH",
        HeaderError::NotAppImage => "E_OTA_NOT_APP",
        HeaderError::Unsigned => "E_OTA_UNSIGNED",
        HeaderError::BadSignature => "E_OTA_SIGNATURE",
    }
}

fn ota_err(e: HeaderError) -> WebError {
    WebError::new(ota_code(e), e.to_string())
}

/// Checks an OTA package the way the device does, in the device's order: header, board and role,
/// length, signature under `pubkey` (a package flagged unsigned is refused), the app prefix; then
/// the SHA-256 of the body against the header.
///
/// # Errors
///
/// `E_INPUT` (bad key length, unknown board or role, package too large), `E_OTA_*` for each
/// way a package fails, `E_OTA_HASH` and `E_OTA_TEXT`.
pub fn verify_ota(
    pkg: &[u8],
    board: &str,
    role: &str,
    pubkey: &[u8],
) -> Result<OtaChecked, WebError> {
    let key: [u8; 32] = pubkey
        .try_into()
        .map_err(|_| WebError::input("the OTA public key must be 32 bytes"))?;
    check_ota(pkg, board, role, Some(&key)).map(|(c, _)| c)
}

/// What [`inspect_ota`] finds in a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtaInspected {
    /// The checked fields.
    pub checked: OtaChecked,
    /// The image's SHA-256 (from the header, matched by the body), 64 lowercase hex digits.
    pub sha256: String,
    /// The package says it is not signed.
    pub unsigned: bool,
}

/// Checks an OTA package for `board` and `role` without its signature (the device checks that
/// itself): the header, board and role, the length, the app prefix and the body's SHA-256. For a
/// page that sends a local file to a device, so it refuses a wrong file before the transfer.
///
/// # Errors
///
/// As [`verify_ota`], without `E_OTA_SIGNATURE` and `E_OTA_UNSIGNED`.
pub fn inspect_ota(pkg: &[u8], board: &str, role: &str) -> Result<OtaInspected, WebError> {
    let (checked, header) = check_ota(pkg, board, role, None)?;
    let sha256 = header
        .image_sha256
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(OtaInspected {
        checked,
        sha256,
        unsigned: header.flags & ota_image::FLAG_UNSIGNED != 0,
    })
}

/// [`verify_ota`]'s checks; the signature only with a `key`.
fn check_ota(
    pkg: &[u8],
    board: &str,
    role: &str,
    key: Option<&[u8; 32]>,
) -> Result<(OtaChecked, OtaHeader), WebError> {
    let header_name = ota_image::header_board(board)
        .ok_or_else(|| WebError::new("E_OTA_BOARD", "this board has no OTA package"))?;
    let role =
        header_role(role).ok_or_else(|| WebError::input("not a role of an OTA package image"))?;
    if pkg.len() > OTA_MAX {
        return Err(WebError::new("E_OTA_TOO_LARGE", "the package is too large"));
    }
    let Some((raw, body)) = pkg.split_first_chunk::<HEADER_LEN>() else {
        return Err(WebError::new(
            "E_OTA_MAGIC",
            "shorter than an OTA package header",
        ));
    };
    let header = OtaHeader::parse(raw).map_err(ota_err)?;
    // The size was bounded above, so it fits.
    let body_len = u32::try_from(body.len())
        .map_err(|_| WebError::new("E_OTA_TOO_LARGE", "the package is too large"))?;
    check_header(&header, header_name, role, body_len, u32::MAX).map_err(ota_err)?;
    if let Some(key) = key {
        check_signature(raw, &header, &KeyPolicy::Release(*key)).map_err(ota_err)?;
    }
    let prefix = body
        .first_chunk::<{ ota_image::APP_PREFIX_LEN }>()
        .ok_or(HeaderError::NotAppImage)
        .map_err(ota_err)?;
    check_app_prefix(prefix).map_err(ota_err)?;
    if sha256(body) != header.image_sha256 {
        return Err(WebError::new(
            "E_OTA_HASH",
            "the image's SHA-256 does not match the header",
        ));
    }
    let text = |s: Option<&str>| {
        s.map(str::to_owned)
            .ok_or_else(|| WebError::new("E_OTA_TEXT", "a header text field is not printable"))
    };
    let checked = OtaChecked {
        // `check_header` matched the header's board field against this board's header name.
        board: board.to_owned(),
        role: text(header.role_str())?,
        version: text(header.version_str())?,
        body_len,
    };
    Ok((checked, header))
}

// ---- maint codec ----

/// The maint region of wire code `r`.
///
/// # Errors
///
/// `E_INPUT` unless 1 to 3.
pub fn maint_region(r: f64) -> Result<Region, WebError> {
    u8::try_from(uint("region", r, 3)?)
        .ok()
        .and_then(Region::from_code)
        .ok_or_else(|| WebError::input("region must be 1, 2 or 3"))
}

/// A request frame.
///
/// # Errors
///
/// `E_INPUT` for a command outside 1 to 5, a sequence outside 0 to 255 or a payload over
/// [`MAX_PAYLOAD`].
pub fn maint_encode(cmd: f64, seq: f64, payload: &[u8]) -> Result<Vec<u8>, WebError> {
    let cmd = u8::try_from(uint("cmd", cmd, 5)?)
        .ok()
        .and_then(Cmd::from_code)
        .ok_or_else(|| WebError::input("cmd must be 1 to 5"))?;
    let seq = u8::try_from(uint("seq", seq, 255)?)
        .map_err(|_| WebError::input("seq must be 0 to 255"))?;
    if payload.len() > MAX_PAYLOAD {
        return Err(WebError::input("the payload is too large"));
    }
    let mut out = vec![0u8; MAX_FRAME];
    let n = em_maint::frame::encode_request(&mut out, cmd, seq, payload)
        .map_err(|e| WebError::input(e.to_string()))?;
    out.truncate(n);
    Ok(out)
}

fn range32(offset: f64, len: f64, max_len: u64) -> Result<(u32, u32), WebError> {
    let offset = uint("offset", offset, u64::from(u32::MAX))?;
    let len = uint("len", len, max_len)?;
    if len == 0 {
        return Err(WebError::input("len must be at least 1"));
    }
    if offset + len > u64::from(u32::MAX) {
        return Err(WebError::input("offset + len is past 4 GiB"));
    }
    // Both were checked against u32::MAX.
    Ok((offset as u32, len as u32))
}

/// The payload of READ: 1 to 4096 bytes at `offset`.
///
/// # Errors
///
/// `E_INPUT`.
pub fn maint_read_args(r: f64, offset: f64, len: f64) -> Result<Vec<u8>, WebError> {
    let region = maint_region(r)?;
    let (offset, len) = range32(offset, len, MAX_DATA as u64)?;
    let args = ReadArgs {
        region,
        offset,
        // At most MAX_DATA (4096).
        len: len as u16,
    };
    Ok(args.encode().to_vec())
}

/// The payload of SHA256: `len` (at least 1) bytes at `offset`.
///
/// # Errors
///
/// `E_INPUT`.
pub fn maint_sha_args(r: f64, offset: f64, len: f64) -> Result<Vec<u8>, WebError> {
    let region = maint_region(r)?;
    let (offset, len) = range32(offset, len, u64::from(u32::MAX))?;
    Ok(ShaArgs {
        region,
        offset,
        len,
    }
    .encode()
    .to_vec())
}

/// The payload of WRITE_SECTOR: the arguments and the sector.
///
/// # Errors
///
/// `E_INPUT` unless `offset` is a multiple of 4096 and `sector` is exactly 4096 bytes.
pub fn maint_write_args(r: f64, offset: f64, sector: &[u8]) -> Result<Vec<u8>, WebError> {
    let region = maint_region(r)?;
    let offset = uint("offset", offset, u64::from(u32::MAX))?;
    if offset % SECTOR_LEN as u64 != 0 {
        return Err(WebError::input("offset must be a multiple of 4096"));
    }
    if sector.len() != SECTOR_LEN {
        return Err(WebError::input("a sector is exactly 4096 bytes"));
    }
    let args = WriteArgs {
        region,
        // Checked against u32::MAX.
        offset: offset as u32,
    };
    let mut out = Vec::with_capacity(WriteArgs::LEN + SECTOR_LEN);
    out.extend_from_slice(&args.encode());
    out.extend_from_slice(sector);
    Ok(out)
}

/// The code and text of a maint frame decode error.
pub fn maint_decode_error(e: em_maint::DecodeError) -> WebError {
    use em_maint::DecodeError as D;
    let code = match e {
        D::BadMagic => "E_MAINT_MAGIC",
        D::Truncated { .. } => "E_MAINT_TRUNCATED",
        D::Oversize { .. } => "E_MAINT_OVERSIZE",
        D::BadCrc => "E_MAINT_CRC",
        D::UnknownCmd { .. } | D::UnknownStatus { .. } => "E_MAINT_UNKNOWN",
    };
    WebError::new(code, e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use em_maint::frame::decode_request;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn sign_manifest(k: &SigningKey, m: &[u8]) -> [u8; 64] {
        let mut msg = em_manifest::DOMAIN.to_vec();
        msg.extend_from_slice(m);
        k.sign(&msg).to_bytes()
    }

    #[test]
    fn uint_is_strict() {
        assert_eq!(uint("x", 0.0, 5).unwrap(), 0);
        assert_eq!(uint("x", 5.0, 5).unwrap(), 5);
        for bad in [-1.0, 5.5, 6.0, f64::NAN, f64::INFINITY, -0.5] {
            assert_eq!(uint("x", bad, 5).unwrap_err().code, "E_INPUT", "{bad}");
        }
    }

    #[test]
    fn boards_are_canonical_only() {
        assert!(canonical_board("xiao-nrf52840").is_ok());
        assert_eq!(canonical_board("xiao").unwrap_err().code, "E_BOARD_UNKNOWN");
        assert_eq!(canonical_layout("").unwrap_err().code, "E_BOARD_UNKNOWN");
        let e = canonical_board("a\u{1b}[2J").unwrap_err();
        assert!(!e.message.chars().any(char::is_control));
    }

    #[test]
    fn manifest_signature_checks_domain_bytes_and_key() {
        let k = key(3);
        let pk = k.verifying_key().to_bytes();
        let m = b"{\"format\":1}";
        let sig = sign_manifest(&k, m);
        assert!(verify_manifest(&pk, m, &sig).unwrap());
        assert!(!verify_manifest(&pk, b"{\"format\":2}", &sig).unwrap());
        // Another key of the set does not verify.
        assert!(!verify_manifest(&key(4).verifying_key().to_bytes(), m, &sig).unwrap());
        // A signature over the bare bytes (no domain) does not verify.
        let bare = k.sign(m).to_bytes();
        assert!(!verify_manifest(&pk, m, &bare).unwrap());
        // Weak and non-point keys never verify; they do not throw either.
        assert!(!verify_manifest(&[0; 32], m, &sig).unwrap());
        assert!(!verify_manifest(&[0xFF; 32], m, &sig).unwrap());
        // Wrong lengths throw.
        assert_eq!(
            verify_manifest(&pk[..31], m, &sig).unwrap_err().code,
            "E_INPUT"
        );
        assert_eq!(
            verify_manifest(&pk, m, &sig[..63]).unwrap_err().code,
            "E_INPUT"
        );
        assert_eq!(verify_manifest(&[], m, &[]).unwrap_err().code, "E_INPUT");
        // A zero signature and an empty manifest are plain failures.
        assert!(!verify_manifest(&pk, b"", &[0; 64]).unwrap());
        let big = vec![0u8; MANIFEST_MAX + 1];
        assert_eq!(
            verify_manifest(&pk, &big, &sig).unwrap_err().code,
            "E_INPUT"
        );
    }

    #[test]
    fn manifest_sig_text_is_strict_and_throws_e_sig() {
        let hex = "ab".repeat(64);
        assert_eq!(parse_manifest_sig(&hex).unwrap(), vec![0xAB; 64]);
        assert_eq!(
            parse_manifest_sig(&format!("{hex}\n")).unwrap(),
            vec![0xAB; 64]
        );
        for bad in [
            format!("{hex}\n\n"),
            format!("{hex}\r\n"),
            format!(" {hex}"),
            hex.to_uppercase(),
            hex[..126].to_owned(),
            format!("{hex}ab"),
            format!("{}zz", &hex[..126]),
            "\u{e9}".repeat(64),
            String::new(),
            "\n".to_owned(),
        ] {
            assert_eq!(
                parse_manifest_sig(&bad).unwrap_err().code,
                "E_SIG",
                "{bad:?}"
            );
        }
    }

    /// A signed package for `board`/`role` with a body of `body`.
    fn package(k: &SigningKey, board: &str, role: &str, body: &[u8]) -> Vec<u8> {
        let mut h = OtaHeader {
            flags: 0,
            board: ota_image::text_field(board).unwrap(),
            role: ota_image::text_field(role).unwrap(),
            version: ota_image::text_field("1.19.0.2").unwrap(),
            image_len: body.len() as u32,
            image_sha256: sha256(body),
            signature: [0; 64],
        };
        let raw = h.encode();
        h.signature = k.sign(&raw[..ota_image::SIGNED_LEN]).to_bytes();
        let mut pkg = h.encode().to_vec();
        pkg.extend_from_slice(body);
        pkg
    }

    fn app() -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[0] = 0xE9;
        b[12] = 9;
        b
    }

    #[test]
    fn inspect_checks_everything_but_the_signature() {
        let k = key(7);
        let body = app();
        let pkg = package(&k, "lilygo-tdeck", "companion", &body);
        let i = inspect_ota(&pkg, "lilygo-tdeck", "companion").unwrap();
        assert_eq!(
            (
                i.checked.board.as_str(),
                i.checked.role.as_str(),
                i.checked.body_len
            ),
            ("lilygo-tdeck", "companion", 64)
        );
        let hex: String = sha256(&body).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(i.sha256, hex);
        assert_eq!(i.sha256.len(), 64);
        assert!(
            i.sha256
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        );
        assert!(!i.unsigned);
        // Any signature, or none: the device decides.
        let mut forged = pkg.clone();
        forged[100] ^= 1;
        assert!(inspect_ota(&forged, "lilygo-tdeck", "companion").is_ok());
        let mut unsigned = pkg.clone();
        unsigned[10] |= 1;
        assert!(
            inspect_ota(&unsigned, "lilygo-tdeck", "companion")
                .unwrap()
                .unsigned
        );
        // Everything else as verify_ota.
        let code = |p: &[u8], b: &str, r: &str| inspect_ota(p, b, r).unwrap_err().code;
        assert_eq!(code(&pkg, "lilygo-tdeck", "repeater"), "E_OTA_ROLE");
        assert_eq!(code(&pkg, "xiao-esp32s3", "companion"), "E_OTA_BOARD");
        assert_eq!(code(&pkg, "xiao-nrf52840", "companion"), "E_OTA_BOARD");
        assert_eq!(code(&pkg, "lilygo-tdeck", "bringup"), "E_INPUT");
        assert_eq!(code(&[], "lilygo-tdeck", "companion"), "E_OTA_MAGIC");
        assert_eq!(
            code(&pkg[..159], "lilygo-tdeck", "companion"),
            "E_OTA_MAGIC"
        );
        let mut cut = pkg.clone();
        cut.pop();
        assert_eq!(code(&cut, "lilygo-tdeck", "companion"), "E_OTA_LENGTH");
        let mut flipped = pkg.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert_eq!(code(&flipped, "lilygo-tdeck", "companion"), "E_OTA_HASH");
        let not_app = package(&k, "lilygo-tdeck", "companion", &[0u8; 64]);
        assert_eq!(code(&not_app, "lilygo-tdeck", "companion"), "E_OTA_NOT_APP");
        let mut flags = pkg.clone();
        flags[11] = 0x80;
        assert_eq!(code(&flags, "lilygo-tdeck", "companion"), "E_OTA_FORMAT");
        let mut big = pkg.clone();
        big.resize(OTA_MAX + 1, 0);
        assert_eq!(code(&big, "lilygo-tdeck", "companion"), "E_OTA_TOO_LARGE");
    }

    #[test]
    fn the_supreme_takes_the_short_header_name_and_reports_the_canonical_one() {
        const SUPREME: &str = "lilygo-tbeam-supreme";
        let k = key(7);
        let pk = k.verifying_key().to_bytes();
        let pkg = package(&k, "tbeam-supreme", "repeater", &app());
        assert_eq!(
            verify_ota(&pkg, SUPREME, "repeater", &pk).unwrap().board,
            SUPREME
        );
        assert_eq!(
            inspect_ota(&pkg, SUPREME, "repeater")
                .unwrap()
                .checked
                .board,
            SUPREME
        );
        let code = |p: &[u8], b: &str| verify_ota(p, b, "repeater", &pk).unwrap_err().code;
        // Not for another board, and not under the header name: boards are canonical names.
        assert_eq!(code(&pkg, "heltec-v3"), "E_OTA_BOARD");
        assert_eq!(code(&pkg, "tbeam-supreme"), "E_OTA_BOARD");
        let other = package(&k, "heltec-v3", "repeater", &app());
        assert_eq!(code(&other, SUPREME), "E_OTA_BOARD");
        assert_eq!(
            inspect_ota(&other, SUPREME, "repeater").unwrap_err().code,
            "E_OTA_BOARD"
        );
    }

    #[test]
    fn ota_package_verifies_and_every_failure_has_its_code() {
        let k = key(7);
        let pk = k.verifying_key().to_bytes();
        let pkg = package(&k, "xiao-esp32s3", "repeater", &app());
        let ok = verify_ota(&pkg, "xiao-esp32s3", "repeater", &pk).unwrap();
        assert_eq!(
            (
                ok.board.as_str(),
                ok.role.as_str(),
                ok.version.as_str(),
                ok.body_len
            ),
            ("xiao-esp32s3", "repeater", "1.19.0.2", 64)
        );
        // The uplink image of a role carries the plain role.
        assert!(verify_ota(&pkg, "xiao-esp32s3", "repeater-uplink", &pk).is_ok());
        let code = |p: &[u8], b: &str, r: &str, k: &[u8]| verify_ota(p, b, r, k).unwrap_err().code;
        assert_eq!(code(&pkg, "xiao-esp32s3", "sensor", &pk), "E_OTA_ROLE");
        assert_eq!(code(&pkg, "rak3112", "repeater", &pk), "E_OTA_BOARD");
        assert_eq!(code(&pkg, "xiao-nrf52840", "repeater", &pk), "E_OTA_BOARD");
        assert_eq!(code(&pkg, "xiao-esp32s3", "bringup", &pk), "E_INPUT");
        assert_eq!(code(&pkg, "xiao-esp32s3", "repeater", &pk[..5]), "E_INPUT");
        let other = key(8).verifying_key().to_bytes();
        assert_eq!(
            code(&pkg, "xiao-esp32s3", "repeater", &other),
            "E_OTA_SIGNATURE"
        );
        assert_eq!(
            code(&pkg, "xiao-esp32s3", "repeater", &[0; 32]),
            "E_OTA_SIGNATURE"
        );
        assert_eq!(code(&[], "xiao-esp32s3", "repeater", &pk), "E_OTA_MAGIC");
        assert_eq!(
            code(&pkg[..100], "xiao-esp32s3", "repeater", &pk),
            "E_OTA_MAGIC"
        );
        let mut bad = pkg.clone();
        bad[0] ^= 1;
        assert_eq!(code(&bad, "xiao-esp32s3", "repeater", &pk), "E_OTA_MAGIC");
        let mut cut = pkg.clone();
        cut.pop();
        assert_eq!(code(&cut, "xiao-esp32s3", "repeater", &pk), "E_OTA_LENGTH");
        // A flipped body byte keeps the signature (it covers the hash) but not the hash.
        let mut flipped = pkg.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert_eq!(
            code(&flipped, "xiao-esp32s3", "repeater", &pk),
            "E_OTA_HASH"
        );
        // A body that is not an app image.
        let not_app = package(&k, "xiao-esp32s3", "repeater", &[0u8; 64]);
        assert_eq!(
            code(&not_app, "xiao-esp32s3", "repeater", &pk),
            "E_OTA_NOT_APP"
        );
        // An unsigned package is refused by a release key.
        let mut unsigned = pkg.clone();
        unsigned[10] |= 1;
        assert_eq!(
            code(&unsigned, "xiao-esp32s3", "repeater", &pk),
            "E_OTA_UNSIGNED"
        );
        // Unknown flag bits.
        let mut flags = pkg.clone();
        flags[11] = 0x80;
        assert_eq!(
            code(&flags, "xiao-esp32s3", "repeater", &pk),
            "E_OTA_FORMAT"
        );
    }

    #[test]
    fn maint_encoding_is_strict_and_round_trips() {
        let f = maint_encode(1.0, 7.0, &[]).unwrap();
        let (req, used) = decode_request(&f).unwrap();
        assert_eq!((req.cmd, req.seq, used), (Cmd::Info, 7, f.len()));
        let sector = vec![0xAB; 4096];
        let p = maint_write_args(2.0, 0x1000 as f64, &sector).unwrap();
        assert_eq!(p.len(), 5 + 4096);
        assert!(maint_encode(3.0, 0.0, &p).is_ok());
        for (c, s) in [
            (0.0, 0.0),
            (6.0, 0.0),
            (1.0, 256.0),
            (1.5, 0.0),
            (1.0, -1.0),
            (f64::NAN, 0.0),
        ] {
            assert_eq!(
                maint_encode(c, s, &[]).unwrap_err().code,
                "E_INPUT",
                "{c} {s}"
            );
        }
        let big = vec![0u8; MAX_PAYLOAD + 1];
        assert!(maint_encode(3.0, 0.0, &big).is_err());
        assert!(maint_encode(3.0, 0.0, &big[..MAX_PAYLOAD]).is_ok());

        assert_eq!(maint_read_args(2.0, 16.0, 4096.0).unwrap().len(), 7);
        assert!(maint_read_args(2.0, 16.0, 4097.0).is_err());
        assert!(maint_read_args(2.0, 16.0, 0.0).is_err());
        assert!(maint_read_args(0.0, 0.0, 1.0).is_err());
        assert!(maint_read_args(4.0, 0.0, 1.0).is_err());
        assert!(maint_read_args(1.0, 4294967295.0, 1.0).is_err());
        assert!(maint_read_args(1.0, 4294967294.0, 1.0).is_ok());
        assert_eq!(maint_sha_args(3.0, 0.0, 2097152.0).unwrap().len(), 9);
        assert!(maint_sha_args(3.0, 1.0, 4294967295.0).is_err());
        assert!(maint_write_args(1.0, 1.0, &sector).is_err());
        assert!(maint_write_args(1.0, 0.0, &sector[..4095]).is_err());
        assert!(maint_write_args(9.0, 0.0, &sector).is_err());
    }

    #[test]
    fn header_roles_cover_the_xtask_roles() {
        for (r, h) in [
            ("companion", "companion"),
            ("repeater-bridge-espnow", "repeater"),
            ("room-server-uplink", "room-server"),
            ("observer", "observer"),
            ("kiss", "kiss"),
        ] {
            assert_eq!(header_role(r), Some(h));
        }
        assert_eq!(header_role("maint"), None);
        assert_eq!(header_role(""), None);
    }
}
