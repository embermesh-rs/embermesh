//! Command-line parsing.

use crate::table::{self, Board, Image, Role};

/// Usage text.
pub const USAGE: &str = "\
usage: cargo xtask <command>

  build <board> <role> [--dev] [--target-kib N] [--fail-kib N]
  build all [--bringup] [--p256-selftest] [--bringup-nrf54] [--p256-selftest-nrf54]
            [--no-esp] [--target-kib N] [--fail-kib N]
  list [--json]
  menu
  flash <board> <role> [--build] [--dev] [--serial <SERIAL>] [--port <PORT>]
        [--erase-data --backup <dir> | --backup <dir>] [--allow-unknown-bootloader]
  flash <board> --image <elf> [--serial <SERIAL>] [--port <PORT>] [--erase-data] [--backup <dir>]
  flash <board> --foreign <file> --image-for <board> --serial <SERIAL> [--port <PORT>]
        --backup <dir> [--replace-bootloader]
  backup <board> [--serial <SERIAL>] [--port <PORT>] <dir>
  restore <board> [--serial <SERIAL>] [--port <PORT>] <dir> [--app backup|none|<role> | --image <file>]
          [--data-only] [--safety-backup <dir>] [--clone-identity]
          (--app and --image are nRF52840 options; --data-only, --safety-backup and
          --clone-identity are nRF52840 and ESP32-S3 options)
  recover <board> [--serial <SERIAL>] [--port <PORT>] <dir> [--restore-full | --stock-hex]
          [--clone-identity]
          (--clone-identity is an nRF52840 and ESP32-S3 option; --stock-hex is for xiao54)
  backup-seal <dir> <file.embackup> [--passphrase-stdin]
  backup-open <file.embackup> <dir> [--passphrase-stdin]
  sign <file.ota>... [--key-file <path> | --key-stdin]
  ota-keygen <dir>
  sign-manifest <file> (--key-file <path> | --key-stdin)
  verify-manifest --pubkey <64 hex> <file>
  otafix-pack --board <board> --uf2 <update.uf2> --out <package.zip> --version <v>
              --board-id <id> --softdevice <text>
  gdfu-pack --board <board> --uf2 <update.uf2> --out <package.zip> --version <v>
            --board-id <id> --softdevice <text> --gdfu-board <n> --band <433|868|915>

menu (also: no command at all, in a terminal) lists the connected boards and asks for the board,
the role and release or dev, then builds and flashes it. Without --serial, flash, backup, restore
and recover do the same for the board: in a terminal they list the connected boards (by serial or
MAC, with what USB says each is) and ask which one, then show it and ask before they write. With no
terminal (CI, a pipe), or with CI or EMBERMESH_NO_PROMPT set, nothing is asked and --serial is
required as before.

boards: xiao-nrf52840 (xiao), heltec-t1 (t1), rak3401-1w (rak), lilygo-techo (techo),
        xiao-nrf54l15 (xiao54), ablabs-xiao-nrf54l15-lr2021 (xiao54lr), xiao-esp32s3 (xiaos3),
        rak3112, rak4631, lilygo-tdeck (tdeck), heltec-t096 (t096), heltec-v3 (hv3), heltec-v4 (hv4),
        heltec-v4r8 (hv4r8), seeed-t1000e (t1000e), lilygo-tbeam-1w (tbeam1w),
        seeed-sensecap-solar (solar-p1), heltec-t114 (t114), seeed-wio-tracker-l1 (wio-l1),
        rak-wismesh-tag (wismesh-tag), station-g2 (g2), lilygo-tbeam-supreme (tbeams3),
        elecrow-thinknode-m3 (m3), elecrow-thinknode-m1 (m1), lilygo-techo-lite (techo-lite)
roles:  companion repeater room-server repeater-uplink room-server-uplink repeater-bridge-rs232
        repeater-bridge-espnow sensor kiss observer maint wipe bringup p256-selftest
(room-uplink is a short name of room-server-uplink)

build writes fw-nrf/out/<bin>.{elf,bin,uf2} (nRF52840) or <bin>.{elf,hex} (nRF54L15), and
fw-esp/out/<bin>.{elf,bin} and <bin>-merged.bin (ESP32-S3; needs the Espressif toolchain, see
docs/building.md). The xiao54lr images are for development and test, not released; the rak3112,
heltec-v3, heltec-v4, heltec-v4r8, seeed-sensecap-solar, heltec-t114,
seeed-wio-tracker-l1, rak-wismesh-tag, station-g2, lilygo-tbeam-supreme, elecrow-thinknode-m3,
elecrow-thinknode-m1 and lilygo-techo-lite images are released, marked untested.
ESP32-S3 companion, repeater, room-server, their -uplink images and observer builds also write fw-esp/out/<bin>.ota,
an unsigned OTA package. EM_OTA_PUBKEY (64 hex digits) builds the OTA public key into the
ESP32-S3 images (a release build); unset, they are dev builds that accept unsigned packages.
backup-seal encrypts a backup directory into one .embackup file, the file the web flasher writes
(Argon2id m=64 MiB t=3 p=1, AES-256-GCM); the passphrase has at least 10 characters and is typed
twice. backup-open decrypts a .embackup (from here or from the browser) into a new, empty or absent
directory that `restore` reads. Both take the passphrase from the terminal, or from one line of
standard input with --passphrase-stdin. Neither overwrites a file or a non-empty directory.
sign signs .ota packages in place with --key-file <path> (mode 600, outside any git work tree)
or --key-stdin (64 hex digits on standard input; what CI uses); EM_OTA_SIGNING_KEY, read when
neither is given, is for CI only. It refuses dev images and images built for another key.
ota-keygen writes a new signing key to <dir> (outside any git work tree) and prints its public key.
sign-manifest signs a release manifest.json with the manifest key (a separate key from the OTA key,
made with ota-keygen) and writes <file>.sig; verify-manifest checks <file>.sig against a public key.
otafix-pack turns an OTAFIX bootloader updater (`update-*_nosd.uf2`, pinned in .github/otafix.lock)
into a legacy DFU bootloader package for the web flasher. It checks the UF2, that the image says the
given version, Board-ID and SoftDevice (which must be the board's), and does not overwrite <package.zip>.
gdfu-pack does the same for a GDFU updater (pinned in .github/gdfu.lock). In place of the SoftDevice
string, the image must carry exactly the radio marker of --gdfu-board and --band.
--dev builds the nRF54L15 `-dev` variant (uart-companion, debug-awake, rtt,
hang-test; a companion also keeps its logs at DEBUG, as with VERBOSE=1).
--target-kib and --fail-kib replace the warn and fail size gates of every image built.
--settings-probe (build and flash, lilygo-tdeck companion only) is a bench image that changes
the node's settings on a script (fw-esp/out/lilygo_tdeck_companion-settings-probe.*); never in
`build all` or a signed image, never on a node in use.
--ota-bench (build and flash, lilygo-tdeck companion only) is the update bench image: its USB
console drives the update flow, PRINTS the web upload window's code and sends a picture of what
the UI draws (`ui shot`; it shows whatever the allowed pages show, a password written in a chat included: keep it out of logs, issues and commits)
(fw-esp/out/lilygo_tdeck_companion-ota-bench.*); never in `build all` or a signed image, never on
a node in use.
--lua-bench (build and flash, lilygo-tdeck companion only) is the Lua bench image: its USB
console opens built-in test apps, hostile ones among them
(fw-esp/out/lilygo_tdeck_companion-lua-bench.*); never in `build all` or a
signed image, never on a node in use.
--rx-fix-8b5 (build only, one nRF52840 companion or repeater with an SX1262) builds a BENCH image,
<bin>-rx-fix-8b5, with the earlier strong-signal receive fix; flash it with --image.
--ext-probe (build and flash, the repeater of xiao-nrf52840, xiao-nrf54l15 and xiao-esp32s3 only)
is a bench image: a repeater with a test extension that crashes the node on command
(<bin>-ext-probe.*; docs/extensions.md); never in `build all`, a release or a signed image, never
on a node in use.
`build all` also builds the ESP32-S3 images; --no-esp leaves them out (it says so).
Environment: ONLY=\"bin ...\" (build all), VERBOSE=1, UF2CONV=<path>, SOURCE_DATE_EPOCH,
EMBERMESH_ALLOW_NO_GIT=1, EM_RELEASE_TAG=<tag> (for a release: a pre-release's images then report
its number, as v1.19.0.1-rc.8; it must be a tag of the version in embermesh/src/version.rs).
flash <board> <role> builds the image first if there is none or if it reports another version than
a build would now, and uses the one that is there otherwise (it prints its version and age);
--build always builds it. An ESP32-S3 image is built without --build only when EM_OTA_PUBKEY is
set. backup, restore and recover build a missing `maint` image (and the image of --app <role>) in
the same way.
flash: nRF52840 boards need --serial; for the nRF54L15 --serial is an optional probe selector
VID:PID:SERIAL (required for xiao54lr: no default probe); for the ESP32-S3 boards --serial is required, the board's MAC. An ESP32-S3
node that runs another image (no ESP-IDF partition table, or other bond and /lfs windows) is
flashed only with --backup <dir>, a verified backup of that very node. --erase-data erases
the bond store and /lfs first (also needs --backup). On nRF52840 the bootloader's INFO_UF2.TXT
is checked before the copy, as backup does: a Model or Board-ID of another board is refused, and
one this tool does not know only goes with --allow-unknown-bootloader (nRF52840 only).
flash --foreign writes firmware not built here (for example a MeshCore release file), checked
against the board first. ESP32-S3: an app `.bin`, written to the app slot of the node's own
partition table, or a `-merged.bin` from 0x0, which also needs --replace-bootloader. nRF52840: a
`.uf2` inside the app area (DFU `.zip` packages are refused). nRF54L15: Intel HEX, ELF or raw
`.bin` below the bond store. xtask cannot check which board a file was built for, so
--image-for <board> is your statement of it; it must be the board flashed. --serial and --backup <dir>, a current
`cargo xtask backup` of this node, are required. Go back with `cargo xtask restore`. It takes no role, --image, --dev,
--dmg-test, --crypto-v2, --settings-probe, --ota-bench, --lua-bench, --ext-probe or --erase-data.
backup, restore, recover: the nRF54L15 (xiao54), the nRF52840 and the ESP32-S3 boards work.
For xiao54, --serial is the probe selector VID:PID:SERIAL (default: NRF54_PROBE); xiao54lr
(its LR2021 images differ from the default probe's SX1262 board) requires --serial, with no
default probe; on xiao54 and xiao54lr
`recover` erases the whole chip, so run `backup` first; `restore` puts the backup's full.bin
back without an erase and takes none of the options in [].
ESP32-S3: --serial is required, the board's MAC (AA:BB:CC:DD:EE:FF). The Heltec V3 (heltec-v3)
has no native USB port, only a CP2102 USB-UART bridge whose name carries no MAC: it also needs
--port /dev/serial/by-id/usb-Silicon_Labs_CP210x_..., its by-id path (no other port is opened;
the MAC, the 8 MB flash and the chip's PSRAM are checked once it answers). --port is for the
Heltec V3 only. backup reads the whole
flash twice; restore takes a safety backup, writes full.bin (--data-only: bond.bin, lfs.bin)
and reads it back; `recover` erases the whole flash and writes full.bin back, with no safety
backup of the backup's own node: use it only if restore fails. --app, --image and --stock-hex are
not for ESP32-S3.
nRF52840: --serial is required. The tool flashes the `maint` image (built if it is
missing), reads or writes the bond store, /lfs and /ext over USB, and flashes the
app back. restore first takes a safety backup into <dir>.before-<UTC> (or --safety-backup),
writes only the sectors that differ, compares SHA-256, then puts the app given by --app
(default: the backup's app.bin; `none` leaves the board in the bootloader; --data-only keeps the
app that was on the board). recover is restore from a drive you opened by double-tapping reset;
it never erases the whole chip. A backup is bound to its node: --clone-identity restores
it on another one (two nodes then share a key). --allow-unknown-bootloader accepts a Board-ID
this tool does not know.";

/// A parsed command line.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Build images.
    Build(BuildArgs),
    /// Print the table; `json` prints it as one JSON document (for the release scripts and the
    /// web flasher).
    List { json: bool },
    /// The interactive build-and-flash menu.
    Menu,
    /// Flash one image.
    Flash(FlashArgs),
    /// Flash an ELF given by path.
    FlashImage(FlashImageArgs),
    /// Flash firmware that was not built here, after checking it against the board.
    FlashForeign(FlashForeignArgs),
    /// Back up, restore or recover a board.
    Backup(crate::backup::args::BackupCommand),
    /// Encrypt a backup directory into a `.embackup` file.
    BackupSeal(SealArgs),
    /// Decrypt a `.embackup` file into a backup directory.
    BackupOpen(OpenArgs),
    /// Sign ESP32-S3 OTA packages in place.
    Sign(SignArgs),
    /// Generate an OTA signing key in a directory.
    OtaKeygen(std::path::PathBuf),
    /// Sign a release manifest.
    SignManifest(SignManifestArgs),
    /// Verify the signature of a release manifest.
    VerifyManifest(VerifyManifestArgs),
    /// Package an OTAFIX bootloader updater as a DFU zip.
    OtafixPack(OtafixPackArgs),
    /// Package a GDFU bootloader updater as a DFU zip.
    GdfuPack(GdfuPackArgs),
    /// Print usage.
    Help,
}

/// Arguments of `backup-seal`.
#[derive(Debug, PartialEq, Eq)]
pub struct SealArgs {
    /// The backup directory.
    pub dir: std::path::PathBuf,
    /// The new `.embackup` file.
    pub file: std::path::PathBuf,
    /// Where the passphrase comes from.
    pub pass: crate::backup::sealed::PassSource,
}

/// Arguments of `backup-open`.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenArgs {
    /// The `.embackup` file.
    pub file: std::path::PathBuf,
    /// The new (or empty) directory.
    pub dir: std::path::PathBuf,
    /// Where the passphrase comes from.
    pub pass: crate::backup::sealed::PassSource,
}

/// Arguments of `sign-manifest`.
#[derive(Debug, PartialEq, Eq)]
pub struct SignManifestArgs {
    /// The manifest; the signature goes to `<file>.sig`.
    pub file: std::path::PathBuf,
    /// Where the key comes from (a file or standard input, never the environment).
    pub key: crate::ota::KeySource,
}

/// Arguments of `otafix-pack`.
#[derive(Debug, PartialEq, Eq)]
pub struct OtafixPackArgs {
    /// The board the package is for.
    pub board: Board,
    /// The updater UF2.
    pub uf2: std::path::PathBuf,
    /// The new package; it must not exist.
    pub out: std::path::PathBuf,
    /// The bootloader version after the update.
    pub version: String,
    /// The Board-ID after the update.
    pub board_id: String,
    /// The SoftDevice the build is for (`S140 6.1.1`).
    pub softdevice: String,
}

/// Arguments of `gdfu-pack`.
#[derive(Debug, PartialEq, Eq)]
pub struct GdfuPackArgs {
    /// What `otafix-pack` takes too.
    pub package: OtafixPackArgs,
    /// The GDFU board number in the radio marker.
    pub gdfu_board: u8,
    /// The radio band of the build.
    pub band: crate::gdfu::Band,
}

/// Arguments of `verify-manifest`.
#[derive(Debug, PartialEq, Eq)]
pub struct VerifyManifestArgs {
    /// The manifest; the signature is read from `<file>.sig`.
    pub file: std::path::PathBuf,
    /// The public key, 64 hex digits.
    pub pubkey: String,
}

/// Arguments of `sign`.
#[derive(Debug, PartialEq, Eq)]
pub struct SignArgs {
    /// The `.ota` packages, signed in place.
    pub files: Vec<std::path::PathBuf>,
    /// Where the signing key comes from.
    pub key: crate::ota::KeySource,
}

/// What `build` was asked to build.
#[derive(Debug, PartialEq, Eq)]
pub enum Selection {
    /// Every shipped image, plus the debug-only images named in [`BuildArgs::extras`].
    All,
    /// One image.
    One(&'static Image, bool),
}

/// Arguments of `build`.
#[derive(Debug, PartialEq, Eq)]
pub struct BuildArgs {
    /// What to build.
    pub selection: Selection,
    /// Debug-only images to add to `all`.
    pub extras: Vec<&'static Image>,
    /// Replaces every image's warn target (KiB).
    pub target_kib: Option<u32>,
    /// Replaces the fail gate (KiB).
    pub fail_kib: Option<u32>,
    /// `build all` leaves out the ESP32-S3 images.
    pub no_esp: bool,
    /// Bench only: one nRF52840 companion image with the radio's `dmg-test` feature, written
    /// under a `-dmg-test` name. Never part of `build all`.
    pub dmg_test: bool,
    /// Experimental: one nRF52840 companion image with the `crypto-v2` feature, written under a
    /// `-cryptov2` name. Never part of `build all`.
    pub crypto_v2: bool,
    /// Bench only: the T-Deck companion with the `settings-probe` feature (it changes the node's
    /// settings), written under a `-settings-probe` name. Never part of `build all`.
    pub settings_probe: bool,
    /// Bench only: the T-Deck companion with the `ota-bench` feature (its console drives the
    /// update flow and prints the web window's code), written under a `-ota-bench` name. Never
    /// part of `build all`.
    pub ota_bench: bool,
    /// Bench only: the T-Deck companion with the `lua-bench` feature (its console opens
    /// test apps), written under a `-lua-bench` name. Never part of `build all`.
    pub lua_bench: bool,
    /// Bench only: a XIAO repeater with the `ext-probe` feature (a test extension that crashes the
    /// node on command), written under an `-ext-probe` name. Never part of `build all`.
    pub ext_probe: bool,
    /// Bench only: an nRF52840 companion or repeater with the SX1262's earlier strong-signal
    /// receive fix, written under an `-rx-fix-8b5` name. Never part of `build all`. `flash` takes
    /// the file with `--image`.
    pub rx_fix_8b5: bool,
}

/// Arguments of `flash`.
#[derive(Debug, PartialEq, Eq)]
pub struct FlashArgs {
    /// The image to flash.
    pub image: &'static Image,
    /// Flash the `-dev` variant (nRF54L15).
    pub dev: bool,
    /// Board serial (nRF52840), probe selector (nRF54L15) or MAC (ESP32-S3).
    pub serial: Option<String>,
    /// `--port`: the by-id port of a board behind a USB-UART bridge (the Heltec V3).
    pub port: Option<std::path::PathBuf>,
    /// Erase the bond store and `/lfs` first (ESP32-S3; needs `backup`).
    pub erase_data: bool,
    /// A verified backup of the node (ESP32-S3).
    pub backup: Option<std::path::PathBuf>,
    /// Bench only: flash the `-dmg-test` image `build --dmg-test` wrote (nRF52840 companion).
    pub dmg_test: bool,
    /// Experimental: flash the `-cryptov2` image `build --crypto-v2` wrote (nRF52840 companion).
    pub crypto_v2: bool,
    /// Bench only: flash the `-settings-probe` image `build --settings-probe` wrote (T-Deck
    /// companion).
    pub settings_probe: bool,
    /// Bench only: flash the `-ota-bench` image `build --ota-bench` wrote (T-Deck companion).
    pub ota_bench: bool,
    /// Bench only: flash the `-lua-bench` image `build --lua-bench` wrote (T-Deck companion).
    pub lua_bench: bool,
    /// Bench only: flash the `-ext-probe` image `build --ext-probe` wrote (XIAO repeaters).
    pub ext_probe: bool,
    /// Accept a bootloader Model and Board-ID this tool does not know (nRF52840).
    pub allow_unknown_bootloader: bool,
    /// Build the image even if there is one.
    pub build: bool,
}

/// Arguments of `flash <board> --foreign <file>`.
#[derive(Debug, PartialEq, Eq)]
pub struct FlashForeignArgs {
    /// The board.
    pub board: Board,
    /// The firmware file to write.
    pub file: std::path::PathBuf,
    /// Board serial (nRF52840), probe selector (nRF54L15) or MAC (ESP32-S3).
    pub serial: String,
    /// `--port` (the Heltec V3).
    pub port: Option<std::path::PathBuf>,
    /// A current backup of the node.
    pub backup: std::path::PathBuf,
    /// Also replace the ESP32-S3 bootloader and partition table (a merged image).
    pub replace_bootloader: bool,
    /// The board the user says the image was built for (`--image-for`); flashing goes ahead only
    /// when it is `board`.
    pub image_for: Board,
}

/// Arguments of `flash <board> --image <file>`.
#[derive(Debug, PartialEq, Eq)]
pub struct FlashImageArgs {
    /// The board.
    pub board: Board,
    /// The ELF to flash.
    pub elf: std::path::PathBuf,
    /// Probe selector (nRF54L15) or MAC (ESP32-S3).
    pub serial: Option<String>,
    /// `--port` (the Heltec V3).
    pub port: Option<std::path::PathBuf>,
    /// Erase the bond store and `/lfs` first (ESP32-S3; needs `backup`).
    pub erase_data: bool,
    /// A verified backup of the node (ESP32-S3).
    pub backup: Option<std::path::PathBuf>,
}

pub(crate) fn image_for(board: &str, role: &str) -> Result<&'static Image, String> {
    let b = Board::parse(board).ok_or_else(|| format!("unknown board `{board}`"))?;
    let r = Role::parse(role).ok_or_else(|| format!("unknown role `{role}`"))?;
    table::find(b, r).ok_or_else(|| format!("{b} has no {r} image (see `cargo xtask list`)"))
}

fn kib(flag: &str, value: Option<String>) -> Result<u32, String> {
    let v = value.ok_or_else(|| format!("{flag} needs a value"))?;
    let n: u32 = v
        .parse()
        .map_err(|_| format!("{flag} wants a number of KiB, got `{v}`"))?;
    crate::image::kib_bytes(flag, n).map_err(|e| e.to_string())?;
    Ok(n)
}

fn extra(board: Board, role: Role) -> &'static Image {
    table::find(board, role).expect("the table holds every debug-only image")
}

fn push_once(v: &mut Vec<&'static Image>, i: &'static Image) {
    if !v.contains(&i) {
        v.push(i);
    }
}

/// Parses the arguments after the program name.
pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Command, String> {
    let mut it = args.into_iter();
    let Some(cmd) = it.next() else {
        return Ok(Command::Help);
    };
    match cmd.as_str() {
        "help" | "--help" | "-h" => Ok(Command::Help),
        "list" => match it.next().as_deref() {
            None => Ok(Command::List { json: false }),
            Some("--json") => match it.next() {
                None => Ok(Command::List { json: true }),
                Some(a) => Err(format!("list takes only `--json`, got `{a}`")),
            },
            Some(a) => Err(format!("list takes only `--json`, got `{a}`")),
        },
        "menu" => match it.next() {
            None => Ok(Command::Menu),
            Some(a) => Err(format!("menu takes no arguments, got `{a}`")),
        },
        "build" => parse_build(it),
        "flash" => parse_flash(it),
        sub @ ("backup" | "restore" | "recover") => {
            crate::backup::args::parse(sub, it).map(Command::Backup)
        }
        sub @ ("backup-seal" | "backup-open") => parse_sealed(sub, it),
        "sign" => parse_sign(it),
        "ota-keygen" => {
            let dir = it.next().ok_or("usage: ota-keygen <dir>")?;
            if dir.starts_with('-') || dir.is_empty() {
                return Err(
                    "ota-keygen needs a directory name that does not start with '-'".into(),
                );
            }
            match it.next() {
                None => Ok(Command::OtaKeygen(dir.into())),
                Some(a) => Err(format!("ota-keygen takes one directory, got also `{a}`")),
            }
        }
        "sign-manifest" => parse_sign_manifest(it),
        "verify-manifest" => parse_verify_manifest(it),
        "otafix-pack" => parse_otafix_pack(it),
        "gdfu-pack" => parse_gdfu_pack(it),
        other => Err(format!("unknown command `{other}`")),
    }
}

fn parse_sealed(sub: &str, it: impl Iterator<Item = String>) -> Result<Command, String> {
    use crate::backup::sealed::PassSource;
    let usage = if sub == "backup-seal" {
        "usage: backup-seal <dir> <file.embackup> [--passphrase-stdin]"
    } else {
        "usage: backup-open <file.embackup> <dir> [--passphrase-stdin]"
    };
    let (mut paths, mut pass) = (Vec::new(), PassSource::Tty);
    for a in it {
        match a.as_str() {
            "--passphrase-stdin" => pass = PassSource::Stdin,
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`; {usage}")),
            _ => paths.push(std::path::PathBuf::from(a)),
        }
    }
    let [first, second] = <[std::path::PathBuf; 2]>::try_from(paths).map_err(|_| usage)?;
    Ok(if sub == "backup-seal" {
        Command::BackupSeal(SealArgs {
            dir: first,
            file: second,
            pass,
        })
    } else {
        Command::BackupOpen(OpenArgs {
            file: first,
            dir: second,
            pass,
        })
    })
}

fn parse_sign_manifest(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    const USAGE: &str = "usage: sign-manifest <file> (--key-file <path> | --key-stdin)";
    let (mut file, mut key) = (None, None);
    while let Some(a) = it.next() {
        let k = match a.as_str() {
            "--key-stdin" => crate::ota::KeySource::Stdin,
            "--key-file" => {
                let k = it.next().ok_or("--key-file needs a path")?;
                if k.starts_with('-') || k.is_empty() {
                    return Err("--key-file needs a path that does not start with '-'".into());
                }
                crate::ota::KeySource::File(k.into())
            }
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`")),
            _ => {
                if file.replace(std::path::PathBuf::from(a)).is_some() {
                    return Err("sign-manifest takes one file".into());
                }
                continue;
            }
        };
        if key.replace(k).is_some() {
            return Err("give one of --key-file and --key-stdin, once".into());
        }
    }
    match (file, key) {
        (Some(file), Some(key)) => Ok(Command::SignManifest(SignManifestArgs { file, key })),
        _ => Err(USAGE.into()),
    }
}

fn parse_verify_manifest(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    const USAGE: &str = "usage: verify-manifest --pubkey <64 hex> <file>";
    let (mut file, mut pubkey) = (None, None);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--pubkey" => {
                let k = it.next().ok_or("--pubkey needs a value")?;
                if pubkey.replace(k).is_some() {
                    return Err("--pubkey given twice".into());
                }
            }
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`")),
            _ => {
                if file.replace(std::path::PathBuf::from(a)).is_some() {
                    return Err("verify-manifest takes one file".into());
                }
            }
        }
    }
    match (file, pubkey) {
        (Some(file), Some(pubkey)) => {
            Ok(Command::VerifyManifest(VerifyManifestArgs { file, pubkey }))
        }
        _ => Err(USAGE.into()),
    }
}

fn parse_gdfu_pack(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    const USAGE: &str = "usage: gdfu-pack --board <board> --uf2 <file> --out <zip> --version <v> \
                         --board-id <id> --softdevice <text> --gdfu-board <n> --band <433|868|915>";
    let (mut gdfu_board, mut band) = (None, None);
    let mut rest = Vec::new();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--gdfu-board" => {
                let v = it.next().ok_or("--gdfu-board needs a value")?;
                let n = v
                    .parse::<u8>()
                    .map_err(|_| format!("`{v}` is not a GDFU board number"))?;
                if gdfu_board.replace(n).is_some() {
                    return Err("--gdfu-board given twice".into());
                }
            }
            "--band" => {
                let v = it.next().ok_or("--band needs a value")?;
                let b = crate::gdfu::Band::parse(&v).ok_or(format!("unknown band `{v}`"))?;
                if band.replace(b).is_some() {
                    return Err("--band given twice".into());
                }
            }
            // An option of `otafix-pack`, with its value.
            _ => {
                rest.push(a);
                rest.extend(it.next());
            }
        }
    }
    match (gdfu_board, band, parse_otafix_pack(rest.into_iter())) {
        (Some(gdfu_board), Some(band), Ok(Command::OtafixPack(package))) => {
            Ok(Command::GdfuPack(GdfuPackArgs {
                package,
                gdfu_board,
                band,
            }))
        }
        _ => Err(USAGE.into()),
    }
}

fn parse_otafix_pack(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    const USAGE: &str = "usage: otafix-pack --board <board> --uf2 <file> --out <zip> \
                         --version <v> --board-id <id> --softdevice <text>";
    let (mut board, mut uf2, mut out) = (None, None, None);
    let (mut version, mut board_id, mut softdevice) = (None, None, None);
    while let Some(a) = it.next() {
        let name = a.clone();
        let mut value = || it.next().ok_or(format!("{name} needs a value"));
        let dup = |name: &str| format!("{name} given twice");
        match a.as_str() {
            "--board" => {
                let v = value()?;
                let b = Board::parse(&v).ok_or(format!("unknown board `{v}`"))?;
                if board.replace(b).is_some() {
                    return Err(dup("--board"));
                }
            }
            "--uf2" => {
                if uf2.replace(std::path::PathBuf::from(value()?)).is_some() {
                    return Err(dup("--uf2"));
                }
            }
            "--out" => {
                if out.replace(std::path::PathBuf::from(value()?)).is_some() {
                    return Err(dup("--out"));
                }
            }
            "--version" => {
                if version.replace(value()?).is_some() {
                    return Err(dup("--version"));
                }
            }
            "--board-id" => {
                if board_id.replace(value()?).is_some() {
                    return Err(dup("--board-id"));
                }
            }
            "--softdevice" => {
                if softdevice.replace(value()?).is_some() {
                    return Err(dup("--softdevice"));
                }
            }
            s => return Err(format!("unknown argument `{s}`\n{USAGE}")),
        }
    }
    match (board, uf2, out, version, board_id, softdevice) {
        (Some(board), Some(uf2), Some(out), Some(version), Some(board_id), Some(softdevice)) => {
            Ok(Command::OtafixPack(OtafixPackArgs {
                board,
                uf2,
                out,
                version,
                board_id,
                softdevice,
            }))
        }
        _ => Err(USAGE.into()),
    }
}

fn parse_build(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    let first = it.next().ok_or("build needs `all` or <board> <role>")?;
    let all = first == "all";
    let mut positional = Vec::new();
    if !all {
        positional.push(first);
    }
    let (mut dev, mut target_kib, mut fail_kib, mut no_esp) = (false, None, None, false);
    let (mut dmg_test, mut crypto_v2, mut settings_probe) = (false, false, false);
    let (mut ota_bench, mut lua_bench, mut ext_probe) = (false, false, false);
    let mut rx_fix_8b5 = false;
    let mut extras = Vec::new();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dev" => dev = true,
            "--no-esp" => no_esp = true,
            "--dmg-test" => dmg_test = true,
            "--crypto-v2" => crypto_v2 = true,
            "--settings-probe" => settings_probe = true,
            "--ota-bench" => ota_bench = true,
            "--lua-bench" => lua_bench = true,
            "--ext-probe" => ext_probe = true,
            "--rx-fix-8b5" => rx_fix_8b5 = true,
            "--target-kib" => target_kib = Some(kib("--target-kib", it.next())?),
            "--fail-kib" => fail_kib = Some(kib("--fail-kib", it.next())?),
            "--bringup" => push_once(&mut extras, extra(Board::Xiao, Role::Bringup)),
            "--p256-selftest" => push_once(&mut extras, extra(Board::HeltecT1, Role::P256Selftest)),
            "--bringup-nrf54" => push_once(&mut extras, extra(Board::Xiao54, Role::Bringup)),
            "--p256-selftest-nrf54" => {
                push_once(&mut extras, extra(Board::Xiao54, Role::P256Selftest))
            }
            s if s.starts_with("--") => return Err(format!("unknown option `{s}`")),
            _ => positional.push(a),
        }
    }
    let selection = if all {
        if let Some(p) = positional.first() {
            return Err(format!("`build all` takes no board or role, got `{p}`"));
        }
        if dev {
            return Err("`build all` already builds the nRF54L15 -dev variants".into());
        }
        if dmg_test {
            return Err(
                "--dmg-test is a bench option: it builds one companion image, never \
                        `build all`"
                    .into(),
            );
        }
        if crypto_v2 {
            return Err(
                "--crypto-v2 is experimental: it builds one companion image, never \
                        `build all`"
                    .into(),
            );
        }
        if settings_probe {
            return Err(
                "--settings-probe is a bench option: it builds the T-Deck companion only, never \
                        `build all`"
                    .into(),
            );
        }
        if ota_bench {
            return Err(
                "--ota-bench is a bench option: it builds the T-Deck companion only, never \
                        `build all`"
                    .into(),
            );
        }
        if lua_bench {
            return Err(
                "--lua-bench is a bench option: it builds the T-Deck companion only, never \
                        `build all`"
                    .into(),
            );
        }
        if ext_probe {
            return Err(
                "--ext-probe is a bench option: it builds one repeater image, never `build all`"
                    .into(),
            );
        }
        if rx_fix_8b5 {
            return Err(
                "--rx-fix-8b5 is a bench option: it builds one image, never `build all`".into(),
            );
        }
        Selection::All
    } else {
        if no_esp {
            return Err("--no-esp belongs to `build all`".into());
        }
        if !extras.is_empty() {
            return Err(
                "--bringup, --p256-selftest and their -nrf54 forms belong to `build all`; \
                        name the image instead"
                    .into(),
            );
        }
        let [board, role] = positional.as_slice() else {
            return Err("build needs `all` or <board> <role>".into());
        };
        let image = image_for(board, role)?;
        if dev && image.chip != crate::table::Chip::Nrf54l15 {
            return Err(format!(
                "--dev only exists for nRF54L15 images, not {}",
                image.bin
            ));
        }
        check_nrf52_companion("--dmg-test", dmg_test, image)?;
        check_nrf52_companion("--crypto-v2", crypto_v2, image)?;
        check_tdeck_companion("--settings-probe", settings_probe, image)?;
        check_tdeck_companion("--ota-bench", ota_bench, image)?;
        check_tdeck_companion("--lua-bench", lua_bench, image)?;
        check_one_bench(settings_probe, ota_bench, lua_bench)?;
        check_ext_probe(ext_probe, image)?;
        if rx_fix_8b5 && !crate::image::has_rx_fix_8b5(image) {
            return Err(format!(
                "--rx-fix-8b5 only exists for nRF52840 companion and repeater images with an \
                 SX1262, not {}",
                image.bin
            ));
        }
        Selection::One(image, dev)
    };
    Ok(Command::Build(BuildArgs {
        selection,
        extras,
        target_kib,
        fail_kib,
        no_esp,
        dmg_test,
        crypto_v2,
        settings_probe,
        ota_bench,
        lua_bench,
        ext_probe,
        rx_fix_8b5,
    }))
}

fn parse_sign(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    let (mut files, mut key_file, mut stdin) = (Vec::new(), None, false);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--key-stdin" => stdin = true,
            "--key-file" => {
                let k = it.next().ok_or("--key-file needs a path")?;
                if k.starts_with('-') || k.is_empty() {
                    return Err("--key-file needs a path that does not start with '-'".into());
                }
                if key_file.replace(k).is_some() {
                    return Err("--key-file given twice".into());
                }
            }
            s if s.starts_with('-') => return Err(format!("unknown option `{s}`")),
            _ => files.push(std::path::PathBuf::from(a)),
        }
    }
    if files.is_empty() {
        return Err("usage: sign <file.ota>... [--key-file <path> | --key-stdin]".into());
    }
    let key = match (key_file, stdin) {
        (Some(_), true) => return Err("--key-file and --key-stdin exclude each other".into()),
        (Some(k), false) => crate::ota::KeySource::File(k.into()),
        (None, true) => crate::ota::KeySource::Stdin,
        (None, false) => crate::ota::KeySource::Env,
    };
    Ok(Command::Sign(SignArgs { files, key }))
}

fn parse_flash(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    let (mut dev, mut serial, mut positional, mut file) = (false, None, Vec::new(), None);
    let mut port: Option<String> = None;
    let (mut erase_data, mut backup) = (false, None);
    let (mut dmg_test, mut crypto_v2, mut settings_probe) = (false, false, false);
    let (mut ota_bench, mut allow_unknown_bootloader) = (false, false);
    let (mut lua_bench, mut ext_probe) = (false, false);
    let mut build = false;
    let (mut foreign, mut replace_bootloader, mut built_for) = (None, false, None);
    // Flags the --foreign path refuses to see twice (the other paths keep the last value).
    const ONCE: [&str; 6] = [
        "--foreign",
        "--image-for",
        "--backup",
        "--serial",
        "--port",
        "--replace-bootloader",
    ];
    let mut twice = None;
    let mut seen: Vec<&str> = Vec::new();
    while let Some(a) = it.next() {
        if let Some(f) = ONCE.iter().find(|f| **f == a) {
            if seen.contains(f) {
                twice = twice.or(Some(*f));
            }
            seen.push(f);
        }
        match a.as_str() {
            "--foreign" => foreign = Some(it.next().ok_or("--foreign needs a file")?),
            "--replace-bootloader" => replace_bootloader = true,
            "--build" => build = true,
            "--image-for" => built_for = Some(it.next().ok_or("--image-for needs a board")?),
            "--dev" => dev = true,
            "--dmg-test" => dmg_test = true,
            "--crypto-v2" => crypto_v2 = true,
            "--settings-probe" => settings_probe = true,
            "--ota-bench" => ota_bench = true,
            "--lua-bench" => lua_bench = true,
            "--ext-probe" => ext_probe = true,
            "--allow-unknown-bootloader" => allow_unknown_bootloader = true,
            "--erase-data" => erase_data = true,
            "--backup" => backup = Some(it.next().ok_or("--backup needs a directory")?),
            "--image" => file = Some(it.next().ok_or("--image needs a file")?),
            "--serial" => serial = Some(it.next().ok_or("--serial needs a value")?),
            "--port" => {
                let p = it.next().ok_or("--port needs a value")?;
                if p.is_empty() || p.starts_with('-') {
                    return Err("--port needs a path that does not start with '-'".into());
                }
                if port.replace(p).is_some() {
                    return Err("--port given twice".into());
                }
            }
            s if s.starts_with("--") => return Err(format!("unknown option `{s}`")),
            _ => positional.push(a),
        }
    }
    if let Some(foreign) = foreign {
        if let Some(flag) = twice {
            return Err(format!("{flag} given twice"));
        }
        let refused = [
            (file.is_some(), "--image"),
            (build, "--build"),
            (dev, "--dev"),
            (dmg_test, "--dmg-test"),
            (crypto_v2, "--crypto-v2"),
            (settings_probe, "--settings-probe"),
            (ota_bench, "--ota-bench"),
            (lua_bench, "--lua-bench"),
            (ext_probe, "--ext-probe"),
            (erase_data, "--erase-data"),
            (allow_unknown_bootloader, "--allow-unknown-bootloader"),
        ];
        if let Some((_, flag)) = refused.iter().find(|(set, _)| *set) {
            return Err(format!("--foreign cannot be combined with {flag}"));
        }
        let [board] = positional.as_slice() else {
            return Err(
                "usage: flash <board> --foreign <file> --image-for <board> --serial <SERIAL> \
                 --backup <dir> [--replace-bootloader] (no role)"
                    .into(),
            );
        };
        return parse_foreign(
            board,
            foreign,
            (serial, port),
            backup,
            replace_bootloader,
            built_for,
        );
    }
    if replace_bootloader {
        return Err("--replace-bootloader only goes with --foreign".into());
    }
    if built_for.is_some() {
        return Err("--image-for only goes with --foreign".into());
    }
    if let Some(file) = file {
        let [board] = positional.as_slice() else {
            return Err("usage: flash <board> --image <elf>".into());
        };
        if dev {
            return Err("--dev goes with <board> <role>, not with --image".into());
        }
        if build {
            return Err("--build goes with <board> <role>, not with --image".into());
        }
        if dmg_test {
            return Err("--dmg-test goes with <board> <role>, not with --image".into());
        }
        if crypto_v2 {
            return Err("--crypto-v2 goes with <board> <role>, not with --image".into());
        }
        if settings_probe {
            return Err("--settings-probe goes with <board> <role>, not with --image".into());
        }
        if ota_bench {
            return Err("--ota-bench goes with <board> <role>, not with --image".into());
        }
        if lua_bench {
            return Err("--lua-bench goes with <board> <role>, not with --image".into());
        }
        if ext_probe {
            return Err("--ext-probe goes with <board> <role>, not with --image".into());
        }
        if allow_unknown_bootloader {
            return Err(
                "--allow-unknown-bootloader goes with an nRF52840 <board> <role>, not with --image"
                    .into(),
            );
        }
        if file.starts_with('-') {
            return Err("file name must not start with '-'".into());
        }
        let board = Board::parse(board).ok_or_else(|| format!("unknown board `{board}`"))?;
        check_esp_options(board, erase_data, backup.as_deref())?;
        let port = port_arg(board, serial.as_deref(), port)?;
        return Ok(Command::FlashImage(FlashImageArgs {
            board,
            elf: file.into(),
            serial,
            port,
            erase_data,
            backup: backup.map(Into::into),
        }));
    }
    let [board, role] = positional.as_slice() else {
        return Err("flash needs <board> <role>".into());
    };
    let image = image_for(board, role)?;
    if dev && image.chip != crate::table::Chip::Nrf54l15 {
        return Err(format!(
            "--dev only exists for nRF54L15 images, not {}",
            image.bin
        ));
    }
    check_nrf52_companion("--dmg-test", dmg_test, image)?;
    check_nrf52_companion("--crypto-v2", crypto_v2, image)?;
    if allow_unknown_bootloader && image.chip != crate::table::Chip::Nrf52840 {
        return Err(format!(
            "--allow-unknown-bootloader is an nRF52840 option (the UF2 bootloader's Board-ID), \
             not for {}",
            image.bin
        ));
    }
    check_tdeck_companion("--settings-probe", settings_probe, image)?;
    check_tdeck_companion("--ota-bench", ota_bench, image)?;
    check_tdeck_companion("--lua-bench", lua_bench, image)?;
    check_one_bench(settings_probe, ota_bench, lua_bench)?;
    check_ext_probe(ext_probe, image)?;
    check_esp_options(image.board, erase_data, backup.as_deref())?;
    let port = port_arg(image.board, serial.as_deref(), port)?;
    Ok(Command::Flash(FlashArgs {
        image,
        dev,
        serial,
        port,
        erase_data,
        backup: backup.map(Into::into),
        dmg_test,
        crypto_v2,
        settings_probe,
        ota_bench,
        lua_bench,
        ext_probe,
        allow_unknown_bootloader,
        build,
    }))
}

/// The `flash <board> --foreign <file>` arguments. Unlike the other flash paths, `--serial` and
/// `--backup` are required on every chip, and `--backup` is not an ESP32-S3-only option here.
fn parse_foreign(
    board: &str,
    file: String,
    (serial, port): (Option<String>, Option<String>),
    backup: Option<String>,
    replace_bootloader: bool,
    image_for: Option<String>,
) -> Result<Command, String> {
    use crate::backup::esp32s3::espflash::mac_arg;
    use crate::flash::{valid_probe, valid_serial};
    if file.is_empty() || file.starts_with('-') {
        return Err("file name must not start with '-'".into());
    }
    let board = Board::parse(board).ok_or_else(|| format!("unknown board `{board}`"))?;
    let image_for = image_for.ok_or(
        "flash --foreign needs --image-for <board>: xtask cannot check which board the file was \
         built for, so you state it",
    )?;
    let image_for = Board::parse(&image_for)
        .ok_or_else(|| format!("--image-for: unknown board `{image_for}`"))?;
    let serial = serial.ok_or("flash --foreign needs --serial <SERIAL>")?;
    let backup = backup.ok_or(
        "flash --foreign needs --backup <dir>, a current `cargo xtask backup` of this node",
    )?;
    if backup.is_empty() || backup.starts_with('-') {
        return Err("--backup needs a directory name that does not start with '-'".into());
    }
    let port = port_arg(board, Some(&serial), port)?;
    match board {
        Board::XiaoEsp32s3
        | Board::Rak3112
        | Board::LilygoTdeck
        | Board::HeltecV3
        | Board::HeltecV4
        | Board::HeltecV4R8
        | Board::LilygoTbeam1w
        | Board::StationG2
        | Board::LilygoTbeamSupreme => {
            mac_arg(&serial).map_err(|e| e.to_string())?;
        }
        Board::Xiao54 | Board::Xiao54Lr2021 => {
            if !valid_probe(&serial) {
                return Err(format!(
                    "--serial for {board} is a probe selector VID:PID:SERIAL, not `{serial}`"
                ));
            }
            crate::backup::require_probe_serial(board, Some(&serial)).map_err(|e| e.to_string())?;
        }
        Board::Xiao
        | Board::HeltecT1
        | Board::HeltecT096
        | Board::Rak3401
        | Board::Rak4631
        | Board::SeeedT1000e
        | Board::SeeedSensecapSolar
        | Board::HeltecT114
        | Board::SeeedWioTrackerL1
        | Board::RakWismeshTag
        | Board::ElecrowThinkNodeM3
        | Board::ElecrowThinkNodeM1
        | Board::LilygoTechoLite
        | Board::Techo => {
            if !valid_serial(&serial) {
                return Err(format!("--serial `{serial}` is not a board serial"));
            }
        }
    }
    Ok(Command::FlashForeign(FlashForeignArgs {
        board,
        file: file.into(),
        serial,
        port,
        backup: backup.into(),
        replace_bootloader,
        image_for,
    }))
}

/// The `--port` of a flash command, checked against the board: only the Heltec V3 takes it, and
/// it needs both `--port` and `--serial` (see `esp32s3::check_port_arg`).
fn port_arg(
    board: Board,
    serial: Option<&str>,
    port: Option<String>,
) -> Result<Option<std::path::PathBuf>, String> {
    let port = port.map(std::path::PathBuf::from);
    crate::backup::esp32s3::check_port_arg(board, serial, port.as_deref())
        .map_err(|e| e.to_string())?;
    Ok(port)
}

/// `flag` (a bench or experimental image option) only goes with an nRF52840 companion.
fn check_nrf52_companion(flag: &str, set: bool, image: &Image) -> Result<(), String> {
    if set
        && (image.chip != crate::table::Chip::Nrf52840
            || image.role != crate::table::Role::Companion)
    {
        return Err(format!(
            "{flag} only exists for nRF52840 companion images, not {}",
            image.bin
        ));
    }
    Ok(())
}

/// `flag` (a T-Deck bench option) only goes with the T-Deck companion.
fn check_tdeck_companion(flag: &str, set: bool, image: &Image) -> Result<(), String> {
    if set && (image.board != Board::LilygoTdeck || image.role != crate::table::Role::Companion) {
        return Err(format!(
            "{flag} only exists for the LilyGo T-Deck companion image, not {}",
            image.bin
        ));
    }
    Ok(())
}

/// The T-Deck bench images are one each: `--settings-probe`, `--ota-bench` and `--lua-bench` do
/// not combine.
fn check_one_bench(settings_probe: bool, ota_bench: bool, lua_bench: bool) -> Result<(), String> {
    if u8::from(settings_probe) + u8::from(ota_bench) + u8::from(lua_bench) > 1 {
        return Err(
            "--settings-probe, --ota-bench and --lua-bench are separate bench images; pick one"
                .into(),
        );
    }
    Ok(())
}

/// `--ext-probe` only goes with the repeaters whose binary has the test extension.
fn check_ext_probe(set: bool, image: &Image) -> Result<(), String> {
    if set && !crate::image::has_ext_probe(image) {
        return Err(format!(
            "--ext-probe only exists for the XIAO nRF52840, XIAO nRF54L15 and XIAO ESP32-S3 \
             repeater images, not {}",
            image.bin
        ));
    }
    Ok(())
}

/// `--erase-data` and `--backup` are for the ESP32-S3 boards; `--erase-data` needs `--backup`.
fn check_esp_options(board: Board, erase_data: bool, backup: Option<&str>) -> Result<(), String> {
    if backup.is_some_and(|b| b.starts_with('-') || b.is_empty()) {
        return Err("--backup needs a directory name that does not start with '-'".into());
    }
    crate::backup::esp32s3::FlashOpts {
        erase_data,
        backup: backup.map(std::path::Path::new),
        port: None,
    }
    .check_board(board)
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Command, String> {
        parse(s.split_whitespace().map(String::from))
    }

    #[test]
    fn backup_seal_and_open_take_two_paths_and_one_option() {
        use crate::backup::sealed::PassSource::{Stdin, Tty};
        let seal = |dir: &str, file: &str, pass| {
            Ok(Command::BackupSeal(SealArgs {
                dir: dir.into(),
                file: file.into(),
                pass,
            }))
        };
        assert_eq!(p("backup-seal d f.embackup"), seal("d", "f.embackup", Tty));
        assert_eq!(
            p("backup-seal --passphrase-stdin d f.embackup"),
            seal("d", "f.embackup", Stdin)
        );
        assert_eq!(
            p("backup-open f.embackup d --passphrase-stdin"),
            Ok(Command::BackupOpen(OpenArgs {
                file: "f.embackup".into(),
                dir: "d".into(),
                pass: Stdin,
            }))
        );
        for bad in [
            "backup-seal",
            "backup-seal d",
            "backup-seal d f g",
            "backup-open f",
            "backup-open f d --nope",
            "backup-open f d -x",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn menu_takes_nothing() {
        assert_eq!(p("menu"), Ok(Command::Menu));
        assert!(p("menu x").is_err());
    }

    #[test]
    fn empty_and_help() {
        assert_eq!(p(""), Ok(Command::Help));
        assert_eq!(p("--help"), Ok(Command::Help));
    }

    #[test]
    fn the_lr2021_carrier_parses_by_name_and_alias() {
        for b in ["xiao54lr", "ablabs-xiao-nrf54l15-lr2021"] {
            for (cmd, role, bin) in [
                (
                    "build",
                    "companion",
                    "ablabs_xiao_nrf54l15_lr2021_companion",
                ),
                ("flash", "repeater", "ablabs_xiao_nrf54l15_lr2021_repeater"),
                ("build", "bringup", "bringup_nrf54_lr2021"),
            ] {
                let got = p(&format!("{cmd} {b} {role}")).unwrap();
                let image = match got {
                    Command::Build(BuildArgs {
                        selection: Selection::One(i, false),
                        ..
                    }) => i,
                    Command::Flash(FlashArgs {
                        image,
                        serial: None,
                        port: None,
                        ..
                    }) => image,
                    other => panic!("{other:?}"),
                };
                assert_eq!((image.board, image.bin), (Board::Xiao54Lr2021, bin));
            }
        }
        // Roles it has no image for.
        assert!(p("build xiao54lr kiss").is_err());
        assert!(p("build xiao54lr sensor").is_err());
        // Parsing does not supply a serial; the flash and backup commands refuse its absence.
        assert!(p("backup xiao54lr d").is_ok());
        assert!(p("backup xiao54lr --serial 2886:0066:0123ABCD d").is_ok());
    }

    #[test]
    fn build_goes_with_a_board_and_a_role() {
        for (line, want) in [
            ("flash t1 companion", false),
            ("flash t1 companion --build", true),
        ] {
            let Ok(Command::Flash(a)) = p(line) else {
                panic!("{line}")
            };
            assert_eq!(a.build, want);
        }
        assert!(p("flash xiao54 --image a.elf --build").is_err());
        assert!(
            p("flash t1 --foreign a.uf2 --image-for t1 --serial ABC123 --backup d --build")
                .is_err()
        );
    }

    #[test]
    fn flash_image_takes_a_board_and_an_elf() {
        assert_eq!(
            p("flash xiao54 --image a.elf --serial 2886:0066:0123ABCD"),
            Ok(Command::FlashImage(FlashImageArgs {
                board: Board::Xiao54,
                elf: "a.elf".into(),
                serial: Some("2886:0066:0123ABCD".into()),
                port: None,
                erase_data: false,
                backup: None,
            }))
        );
        assert!(
            p("flash xiao54 --image")
                .unwrap_err()
                .contains("needs a file")
        );
        assert!(p("flash xiao54 companion --image a.elf").is_err());
        assert!(
            p("flash xiao54 --image a.elf --dev")
                .unwrap_err()
                .contains("--dev")
        );
        assert!(
            p("flash bogus --image a.elf")
                .unwrap_err()
                .contains("unknown board")
        );
        assert!(p("flash xiao54 --image -x").unwrap_err().contains("-"));
    }

    #[test]
    fn esp_flash_options() {
        let Ok(Command::Flash(f)) =
            p("flash xiaos3 repeater --serial 12:34:56:78:9A:BC --erase-data --backup /b/dir")
        else {
            panic!("parse failed")
        };
        assert_eq!(f.image.bin, "xiao_esp32s3_repeater");
        assert!(f.erase_data && f.backup.as_deref() == Some(std::path::Path::new("/b/dir")));
        let Ok(Command::FlashImage(a)) = p("flash rak3112 --image a.elf --backup d") else {
            panic!("parse failed")
        };
        assert!(!a.erase_data && a.backup.is_some());
        let e = p("flash xiaos3 repeater --erase-data").unwrap_err();
        assert!(e.contains("needs --backup"), "{e}");
        assert!(
            p("flash xiaos3 repeater --backup")
                .unwrap_err()
                .contains("needs a dir")
        );
        assert!(p("flash xiaos3 repeater --backup --dev").is_err());
        for s in [
            "flash xiao companion --backup d",
            "flash rak companion --erase-data --backup d",
            "flash xiao54 kiss --backup d",
            "flash xiao54 --image a.elf --erase-data --backup d",
        ] {
            assert!(p(s).unwrap_err().contains("are for the ESP32-S3"), "{s}");
        }
        assert!(
            p("flash xiaos3 repeater --dev")
                .unwrap_err()
                .contains("nRF54L15")
        );
        assert!(
            p("flash tdeck repeater")
                .unwrap_err()
                .contains("no repeater image")
        );
    }

    #[test]
    fn no_esp_is_for_build_all() {
        let Ok(Command::Build(a)) = p("build all --no-esp") else {
            panic!("parse failed")
        };
        assert!(a.no_esp);
        assert!(
            p("build xiaos3 kiss --no-esp")
                .unwrap_err()
                .contains("build all")
        );
        let Ok(Command::Build(a)) = p("build all") else {
            panic!("parse failed")
        };
        assert!(!a.no_esp);
    }

    #[test]
    fn esp_boards_build_and_name_their_images() {
        let Ok(Command::Build(a)) = p("build xiaos3 room_server") else {
            panic!("parse failed")
        };
        let Selection::One(img, false) = a.selection else {
            panic!("wrong selection")
        };
        assert_eq!(img.bin, "xiao_esp32s3_room_server");
        assert_eq!(p("build rak3112 kiss"), p("build rak3112 kiss"));
        assert!(
            p("build rak3112 kiss --dev")
                .unwrap_err()
                .contains("nRF54L15")
        );
        assert!(matches!(
            p("backup xiaos3 d --serial 12:34:56:78:9A:BC"),
            Ok(Command::Backup(_))
        ));
    }

    #[test]
    fn list_takes_nothing() {
        assert_eq!(p("list"), Ok(Command::List { json: false }));
        assert_eq!(p("list --json"), Ok(Command::List { json: true }));
        assert!(p("list x").is_err());
        assert!(p("list --json x").is_err());
        assert!(p("list --json --json").is_err());
    }

    #[test]
    fn backup_restore_recover_are_top_level_and_nrf54_is_gone() {
        for s in [
            "backup xiao54 d",
            "backup xiao54 --serial 2886:0066:0123ABCD d",
            "restore rak d --serial 0123456789ABCDEF",
            "recover xiao54 d --stock-hex",
        ] {
            assert!(matches!(p(s), Ok(Command::Backup(_))), "{s}");
        }
        assert!(p("backup").unwrap_err().starts_with("usage:"));
        assert!(p("nrf54 backup d").unwrap_err().contains("unknown command"));
    }

    #[test]
    fn build_one_by_alias_and_name() {
        let Ok(Command::Build(a)) = p("build rak companion") else {
            panic!("parse failed")
        };
        let Selection::One(img, false) = a.selection else {
            panic!("wrong selection")
        };
        assert_eq!(img.bin, "rak3401_1w_companion");
        assert_eq!(p("build rak companion"), p("build rak3401-1w companion"));
        assert_eq!(p("build xiao room_server"), p("build xiao room-server"));
    }

    #[test]
    fn rak4631_is_named_in_full_and_never_takes_the_rak_alias() {
        let Ok(Command::Build(a)) = p("build rak4631 companion") else {
            panic!("parse failed")
        };
        let Selection::One(img, false) = a.selection else {
            panic!("wrong selection")
        };
        assert_eq!(img.bin, "rak4631_companion");
        assert_eq!(img.board, Board::Rak4631);
        assert_ne!(p("build rak companion"), p("build rak4631 companion"));
        assert_eq!(Board::parse("rak"), Some(Board::Rak3401));
        assert_eq!(Board::parse("rak4631"), Some(Board::Rak4631));
        for short in ["rak46", "rak4", "rak-4631", "rak4631-1w"] {
            assert_eq!(Board::parse(short), None, "{short}");
        }
    }

    #[test]
    fn dmg_test_is_a_bench_option_for_one_nrf52_companion() {
        for ok in [
            "build rak companion --dmg-test",
            "build techo companion --dmg-test",
        ] {
            match p(ok).unwrap() {
                Command::Build(a) => assert!(a.dmg_test, "{ok}"),
                other => panic!("{other:?}"),
            }
        }
        match p("build rak companion").unwrap() {
            Command::Build(a) => assert!(!a.dmg_test),
            other => panic!("{other:?}"),
        }
        for bad in [
            "build all --dmg-test",
            "build rak repeater --dmg-test",
            "build xiao54 companion --dmg-test --dev",
            "build xiaos3 companion --dmg-test",
        ] {
            assert!(p(bad).unwrap_err().contains("--dmg-test"), "{bad}");
        }
    }

    #[test]
    fn settings_probe_is_a_bench_option_for_the_tdeck_companion() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        match parse(s(&[
            "build",
            "lilygo-tdeck",
            "companion",
            "--settings-probe",
        ])) {
            Ok(Command::Build(a)) => assert!(a.settings_probe),
            other => panic!("{other:?}"),
        }
        match parse(s(&["build", "lilygo-tdeck", "companion"])) {
            Ok(Command::Build(a)) => assert!(!a.settings_probe),
            other => panic!("{other:?}"),
        }
        let all = parse(s(&["build", "all", "--settings-probe"])).unwrap_err();
        assert!(all.contains("never"), "{all}");
        for bad in [
            ["build", "xiao-esp32s3", "companion", "--settings-probe"],
            ["build", "xiao", "companion", "--settings-probe"],
        ] {
            let e = parse(s(&bad)).unwrap_err();
            assert!(e.contains("T-Deck"), "{e}");
        }
        match parse(s(&[
            "flash",
            "lilygo-tdeck",
            "companion",
            "--settings-probe",
            "--serial",
            "AA:BB:CC:DD:EE:FF",
        ])) {
            Ok(Command::Flash(a)) => assert!(a.settings_probe),
            other => panic!("{other:?}"),
        }
        let e = parse(s(&[
            "flash",
            "xiao-esp32s3",
            "companion",
            "--settings-probe",
            "--serial",
            "AA:BB:CC:DD:EE:FF",
        ]))
        .unwrap_err();
        assert!(e.contains("T-Deck"), "{e}");
    }

    #[test]
    fn lua_bench_is_a_bench_option_for_the_tdeck_companion() {
        let p = |line: &str| parse(line.split(' ').map(String::from).collect::<Vec<_>>());
        const FLASH: &str = "flash lilygo-tdeck companion --serial AA:BB:CC:DD:EE:FF";
        match p("build lilygo-tdeck companion --lua-bench") {
            Ok(Command::Build(a)) => assert!(a.lua_bench && !a.ota_bench && !a.settings_probe),
            other => panic!("{other:?}"),
        }
        match p(&format!("{FLASH} --lua-bench")) {
            Ok(Command::Flash(a)) => assert!(a.lua_bench && !a.ota_bench),
            other => panic!("{other:?}"),
        }
        match p(FLASH) {
            Ok(Command::Flash(a)) => assert!(!a.lua_bench),
            other => panic!("{other:?}"),
        }
        for (line, why) in [
            ("build all --lua-bench", "never"),
            ("build xiao-esp32s3 companion --lua-bench", "T-Deck"),
            ("build lilygo-tdeck bringup --lua-bench", "T-Deck"),
            (
                "build lilygo-tdeck companion --lua-bench --ota-bench",
                "pick one",
            ),
            (
                "build lilygo-tdeck companion --lua-bench --settings-probe",
                "pick one",
            ),
            (
                "flash xiao-esp32s3 companion --serial AA:BB:CC:DD:EE:FF --lua-bench",
                "T-Deck",
            ),
            ("flash lilygo-tdeck --image x.elf --lua-bench", "--image"),
            (
                "flash lilygo-tdeck --foreign x.bin --lua-bench",
                "--foreign",
            ),
        ] {
            let e = p(line).unwrap_err();
            assert!(e.contains(why), "{line}: {e}");
        }
    }

    #[test]
    fn ota_bench_is_a_bench_option_for_the_tdeck_companion() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        match parse(s(&["build", "lilygo-tdeck", "companion", "--ota-bench"])) {
            Ok(Command::Build(a)) => assert!(a.ota_bench && !a.settings_probe),
            other => panic!("{other:?}"),
        }
        match parse(s(&["build", "lilygo-tdeck", "companion"])) {
            Ok(Command::Build(a)) => assert!(!a.ota_bench),
            other => panic!("{other:?}"),
        }
        let all = parse(s(&["build", "all", "--ota-bench"])).unwrap_err();
        assert!(all.contains("never"), "{all}");
        for bad in [
            ["build", "xiao-esp32s3", "companion", "--ota-bench"],
            ["build", "xiao", "companion", "--ota-bench"],
            ["build", "lilygo-tdeck", "bringup", "--ota-bench"],
        ] {
            let e = parse(s(&bad)).unwrap_err();
            assert!(e.contains("T-Deck"), "{e}");
        }
        let both = [
            "build",
            "lilygo-tdeck",
            "companion",
            "--ota-bench",
            "--settings-probe",
        ];
        assert!(parse(s(&both)).unwrap_err().contains("pick one"));
        let flash = |extra: &[&str]| {
            let mut v = vec![
                "flash",
                "lilygo-tdeck",
                "companion",
                "--serial",
                "AA:BB:CC:DD:EE:FF",
            ];
            v.extend_from_slice(extra);
            parse(s(&v))
        };
        match flash(&["--ota-bench"]) {
            Ok(Command::Flash(a)) => assert!(a.ota_bench && !a.settings_probe),
            other => panic!("{other:?}"),
        }
        match flash(&[]) {
            Ok(Command::Flash(a)) => assert!(!a.ota_bench),
            other => panic!("{other:?}"),
        }
        assert!(
            flash(&["--ota-bench", "--settings-probe"])
                .unwrap_err()
                .contains("pick one")
        );
        let e = parse(s(&[
            "flash",
            "xiao-esp32s3",
            "companion",
            "--ota-bench",
            "--serial",
            "AA:BB:CC:DD:EE:FF",
        ]))
        .unwrap_err();
        assert!(e.contains("T-Deck"), "{e}");
        let e = parse(s(&[
            "flash",
            "lilygo-tdeck",
            "--image",
            "x.elf",
            "--ota-bench",
        ]))
        .unwrap_err();
        assert!(e.contains("--image"), "{e}");
        let e = parse(s(&[
            "flash",
            "lilygo-tdeck",
            "--foreign",
            "x.bin",
            "--ota-bench",
        ]))
        .unwrap_err();
        assert!(e.contains("--ota-bench"), "{e}");
    }

    #[test]
    fn ext_probe_is_a_bench_option_for_the_xiao_repeaters() {
        for (board, serial) in [
            ("xiao", "--serial S1"),
            ("xiao54", ""),
            ("xiaos3", "--serial AA:BB:CC:DD:EE:FF"),
        ] {
            match p(&format!("build {board} repeater --ext-probe")).unwrap() {
                Command::Build(a) => assert!(a.ext_probe, "{board}"),
                other => panic!("{other:?}"),
            }
            match p(&format!("flash {board} repeater --ext-probe {serial}")).unwrap() {
                Command::Flash(a) => assert!(a.ext_probe, "{board}"),
                other => panic!("{other:?}"),
            }
            match p(&format!("build {board} repeater")).unwrap() {
                Command::Build(a) => assert!(!a.ext_probe, "{board}"),
                other => panic!("{other:?}"),
            }
        }
        for bad in [
            "build all --ext-probe",
            "build xiao companion --ext-probe",
            "build xiao room-server --ext-probe",
            "build xiao repeater-bridge-rs232 --ext-probe",
            "build xiaos3 repeater-uplink --ext-probe",
            "build rak repeater --ext-probe",
            "build xiao54lr repeater --ext-probe",
            "build rak3112 repeater --ext-probe",
            "flash xiao companion --ext-probe --serial S1",
            "flash rak repeater --ext-probe --serial S1",
            "flash xiao --image x.elf --ext-probe",
        ] {
            assert!(p(bad).unwrap_err().contains("--ext-probe"), "{bad}");
        }
    }

    #[test]
    fn the_earlier_receive_fix_is_a_bench_option_for_one_sx1262_image() {
        for ok in ["build rak4631 repeater", "build techo companion"] {
            match p(&format!("{ok} --rx-fix-8b5")).unwrap() {
                Command::Build(a) => assert!(a.rx_fix_8b5, "{ok}"),
                c => panic!("{c:?}"),
            }
            match p(ok).unwrap() {
                Command::Build(a) => assert!(!a.rx_fix_8b5, "{ok}"),
                c => panic!("{c:?}"),
            }
        }
        for bad in [
            "build all --rx-fix-8b5",
            "build t1000e companion --rx-fix-8b5",
            "build rak4631 room-server --rx-fix-8b5",
            "build xiao54 repeater --rx-fix-8b5",
            "build xiaos3 repeater --rx-fix-8b5",
            "flash rak4631 repeater --rx-fix-8b5 --serial S1",
        ] {
            assert!(p(bad).unwrap_err().contains("--rx-fix-8b5"), "{bad}");
        }
    }

    #[test]
    fn flash_dmg_test_is_for_one_nrf52_companion() {
        for ok in [
            "flash rak companion --dmg-test --serial S1",
            "flash techo companion --dmg-test --serial S1",
        ] {
            match p(ok).unwrap() {
                Command::Flash(a) => assert!(a.dmg_test, "{ok}"),
                other => panic!("{other:?}"),
            }
        }
        match p("flash rak companion --serial S1").unwrap() {
            Command::Flash(a) => assert!(!a.dmg_test),
            other => panic!("{other:?}"),
        }
        for bad in [
            "flash rak repeater --dmg-test --serial S1",
            "flash xiao54 companion --dmg-test",
            "flash xiaos3 companion --dmg-test",
            "flash rak --image x.elf --dmg-test",
        ] {
            assert!(p(bad).unwrap_err().contains("--dmg-test"), "{bad}");
        }
        // `flash` has no `all`; it wants a board and a role.
        assert!(p("flash all --dmg-test").is_err());
    }

    #[test]
    fn crypto_v2_is_an_experimental_option_for_one_nrf52_companion() {
        for ok in [
            "build xiao companion --crypto-v2",
            "build techo companion --crypto-v2 --dmg-test",
        ] {
            match p(ok).unwrap() {
                Command::Build(a) => assert!(a.crypto_v2, "{ok}"),
                other => panic!("{other:?}"),
            }
        }
        match p("build rak companion").unwrap() {
            Command::Build(a) => assert!(!a.crypto_v2),
            other => panic!("{other:?}"),
        }
        for bad in [
            "build all --crypto-v2",
            "build all --no-esp --crypto-v2",
            "build rak repeater --crypto-v2",
            "build xiao54 companion --crypto-v2 --dev",
            "build xiaos3 companion --crypto-v2",
        ] {
            assert!(p(bad).unwrap_err().contains("--crypto-v2"), "{bad}");
        }
        for ok in [
            "flash xiao companion --crypto-v2 --serial S1",
            "flash rak companion --crypto-v2 --dmg-test --serial S1",
        ] {
            match p(ok).unwrap() {
                Command::Flash(a) => assert!(a.crypto_v2, "{ok}"),
                other => panic!("{other:?}"),
            }
        }
        match p("flash rak companion --serial S1").unwrap() {
            Command::Flash(a) => assert!(!a.crypto_v2),
            other => panic!("{other:?}"),
        }
        for bad in [
            "flash rak repeater --crypto-v2 --serial S1",
            "flash xiao54 companion --crypto-v2",
            "flash xiaos3 companion --crypto-v2",
            "flash rak --image x.elf --crypto-v2",
        ] {
            assert!(p(bad).unwrap_err().contains("--crypto-v2"), "{bad}");
        }
    }

    #[test]
    fn build_dev_only_for_nrf54() {
        assert!(p("build xiao54 kiss --dev").is_ok());
        assert!(p("build xiao kiss --dev").unwrap_err().contains("nRF54L15"));
    }

    #[test]
    fn build_errors() {
        assert!(p("build").is_err());
        assert!(p("build rak").is_err());
        assert!(p("build rak companion extra").is_err());
        assert!(p("build bogus companion").unwrap_err().contains("bogus"));
        assert!(p("build rak bogus").unwrap_err().contains("bogus"));
        assert!(p("build rak kiss").unwrap_err().contains("no kiss"));
        assert!(p("build rak companion --bringup").is_err());
        assert!(
            p("build rak companion --nope")
                .unwrap_err()
                .contains("--nope")
        );
        assert!(p("build all rak").is_err());
        assert!(p("build all --dev").is_err());
    }

    #[test]
    fn build_all_collects_extras_in_order() {
        let Ok(Command::Build(a)) = p("build all --p256-selftest --bringup --bringup-nrf54") else {
            panic!("parse failed")
        };
        assert_eq!(a.selection, Selection::All);
        let bins: Vec<_> = a.extras.iter().map(|i| i.bin).collect();
        assert_eq!(bins, ["p256_selftest", "bringup", "bringup_nrf54"]);
    }

    #[test]
    fn size_overrides() {
        let Ok(Command::Build(a)) = p("build all --target-kib 1 --fail-kib 700") else {
            panic!("parse failed")
        };
        assert_eq!((a.target_kib, a.fail_kib), (Some(1), Some(700)));
        assert!(p("build all --target-kib").is_err());
        assert!(p("build all --target-kib x").is_err());
        assert!(p("build all --fail-kib -1").is_err());
        assert!(p("build all --fail-kib 4194303").is_ok());
        let err = p("build all --fail-kib 4194304").unwrap_err();
        assert!(err.contains("too large"), "{err}");
        assert!(p("build rak companion --target-kib 99999999999").is_err());
    }

    #[test]
    fn foreign_flash_parses_on_every_chip() {
        for (b, serial) in [
            ("xiaos3", "AA:BB:CC:DD:EE:FF"),
            ("rak3112", "aabbccddeeff"),
            ("hv4", "aabbccddeeff"),
            ("hv4r8", "AA:BB:CC:DD:EE:FF"),
            ("xiao", "0123456789ABCDEF"),
            ("rak", "0123456789ABCDEF"),
            ("xiao54", "2886:0066:0123ABCD"),
            ("xiao54lr", "2886:0066:0123ABCD"),
        ] {
            let Ok(Command::FlashForeign(f)) = p(&format!(
                "flash {b} --foreign f.bin --image-for {b} --serial {serial} --backup /d"
            )) else {
                panic!("{b}: parse failed")
            };
            assert_eq!(f.board, Board::parse(b).unwrap());
            assert_eq!(f.file, std::path::Path::new("f.bin"));
            assert_eq!(f.serial, serial);
            assert_eq!(f.backup, std::path::Path::new("/d"));
            assert!(!f.replace_bootloader);
            assert_eq!(f.image_for, f.board);
        }
        // --image-for takes a canonical name or an alias, and may name another board: the
        // dispatcher refuses that, with both names.
        let Ok(Command::FlashForeign(f)) = p(
            "flash xiao54lr --foreign z.hex --image-for xiao-nrf54l15 --serial 2886:0066:0123ABCD \
             --backup d",
        ) else {
            panic!("parse failed")
        };
        assert_eq!((f.board, f.image_for), (Board::Xiao54Lr2021, Board::Xiao54));
        let Ok(Command::FlashForeign(f)) = p(
            "flash --replace-bootloader xiaos3 --foreign m.bin --image-for xiaos3 --serial \
             AA:BB:CC:DD:EE:FF --backup d",
        ) else {
            panic!("parse failed")
        };
        assert!(f.replace_bootloader);
    }

    const V3_PORT: &str =
        "/dev/serial/by-id/usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00-port0";

    /// The Heltec V3 is flashed with `--serial` and `--port`; every flash form takes the port.
    #[test]
    fn the_heltec_v3_takes_serial_and_port() {
        let port = Some(std::path::PathBuf::from(V3_PORT));
        let m = "AA:BB:CC:DD:EE:FF";
        match p(&format!("flash hv3 repeater --serial {m} --port {V3_PORT}")).unwrap() {
            Command::Flash(a) => {
                assert_eq!(
                    (a.image.board, a.port.clone()),
                    (Board::HeltecV3, port.clone())
                );
                assert_eq!(a.serial.as_deref(), Some(m));
            }
            other => panic!("{other:?}"),
        }
        match p(&format!(
            "flash heltec-v3 --image a.elf --port {V3_PORT} --serial {m}"
        ))
        .unwrap()
        {
            Command::FlashImage(a) => assert_eq!(a.port, port),
            other => panic!("{other:?}"),
        }
        let f = format!(
            "flash hv3 --foreign f.bin --image-for hv3 --serial {m} --port {V3_PORT} --backup /d"
        );
        match p(&f).unwrap() {
            Command::FlashForeign(a) => assert_eq!(a.port, port),
            other => panic!("{other:?}"),
        }
        // A foreign image still needs a MAC for --serial.
        let e = p(&format!(
            "flash hv3 --foreign f.bin --image-for hv3 --serial 0123456789ABCDEF --port {V3_PORT} \
             --backup /d"
        ))
        .unwrap_err();
        assert!(e.contains("not a MAC address"), "{e}");
    }

    /// Without `--port` or `--serial` the V3 is refused at the command line (no board is picked
    /// from a list for it); `--port` is refused on every other board, and given twice or empty.
    #[test]
    fn port_refusals_at_the_command_line() {
        let m = "AA:BB:CC:DD:EE:FF";
        for line in [
            format!("flash hv3 repeater --serial {m}"),
            format!("flash hv3 repeater --port {V3_PORT}"),
            "flash hv3 repeater".to_owned(),
            format!("flash hv3 --image a.elf --serial {m}"),
            format!("flash hv3 --foreign f.bin --image-for hv3 --serial {m} --backup /d"),
            format!("backup hv3 --serial {m} d"),
            format!("restore hv3 --port {V3_PORT} d"),
            "recover hv3 d".to_owned(),
        ] {
            let e = p(&line).unwrap_err();
            assert!(
                e.contains("needs both --serial <MAC> and --port"),
                "{line}: {e}"
            );
        }
        for b in [
            "xiaos3", "rak3112", "tdeck", "hv4", "hv4r8", "xiao", "t1", "rak4631", "xiao54",
            "xiao54lr",
        ] {
            for line in [
                format!("flash {b} companion --serial {m} --port {V3_PORT}"),
                format!("flash {b} --image a.elf --serial {m} --port {V3_PORT}"),
                format!(
                    "flash {b} --foreign f.bin --image-for {b} --serial {m} --port {V3_PORT} \
                     --backup /d"
                ),
                format!("backup {b} --serial {m} --port {V3_PORT} d"),
                format!("restore {b} --port {V3_PORT} d"),
                format!("recover {b} --port {V3_PORT} d"),
            ] {
                let e = p(&line).unwrap_err();
                assert!(e.contains("--port is only for heltec-v3"), "{line}: {e}");
            }
        }
        for line in [
            format!("flash hv3 repeater --serial {m} --port {V3_PORT} --port {V3_PORT}"),
            format!("backup hv3 --serial {m} --port {V3_PORT} --port {V3_PORT} d"),
        ] {
            assert!(
                p(&line).unwrap_err().contains("--port given twice"),
                "{line}"
            );
        }
        let e = p(&format!(
            "flash hv3 --foreign f.bin --image-for hv3 --serial {m} --port {V3_PORT} --port x \
             --backup /d"
        ))
        .unwrap_err();
        assert!(e.contains("--port given twice"), "{e}");
        for line in [
            format!("flash hv3 repeater --serial {m} --port"),
            format!("flash hv3 repeater --serial {m} --port -x"),
            format!("backup hv3 --serial {m} d --port"),
            format!("backup hv3 --serial {m} --port -x d"),
        ] {
            assert!(p(&line).unwrap_err().contains("--port needs"), "{line}");
        }
    }

    #[test]
    fn foreign_flash_refusals() {
        let ok = "--image-for xiaos3 --serial AA:BB:CC:DD:EE:FF --backup d";
        for (s, want) in [
            ("flash xiaos3 repeater --foreign f.bin", "role"),
            ("flash xiaos3 --foreign f.bin --image a.elf", "--image"),
            ("flash xiao54 --foreign f.bin --dev", "--dev"),
            ("flash xiao --foreign f.bin --dmg-test", "--dmg-test"),
            ("flash xiao --foreign f.bin --crypto-v2", "--crypto-v2"),
            ("flash xiao --foreign f.bin --ext-probe", "--ext-probe"),
            ("flash xiaos3 --foreign f.bin --erase-data", "--erase-data"),
            ("flash xiaos3 --foreign -x", "'-'"),
            ("flash bogus --foreign f.bin", "unknown board"),
            ("flash --foreign f.bin", "usage:"),
        ] {
            let e = p(&format!("{s} {ok}")).unwrap_err();
            assert!(e.contains(want), "{s}: {e}");
        }
        assert!(
            p("flash xiaos3 --foreign")
                .unwrap_err()
                .contains("needs a file")
        );
        // --serial and --backup are required on every chip.
        for b in ["xiaos3", "xiao", "xiao54", "xiao54lr"] {
            let e = p(&format!("flash {b} --foreign f --image-for {b} --backup d")).unwrap_err();
            assert!(e.contains("--serial"), "{b}: {e}");
            let e = p(&format!("flash {b} --foreign f --image-for {b} --serial x")).unwrap_err();
            assert!(e.contains("--backup"), "{b}: {e}");
            // --image-for is required too, and must name a board.
            let e = p(&format!("flash {b} --foreign f --serial x --backup d")).unwrap_err();
            assert!(e.contains("needs --image-for <board>"), "{b}: {e}");
            let e = p(&format!(
                "flash {b} --foreign f --image-for bogus --serial x --backup d"
            ))
            .unwrap_err();
            assert!(e.contains("--image-for: unknown board `bogus`"), "{b}: {e}");
        }
        assert!(
            p("flash xiaos3 --foreign f --image-for")
                .unwrap_err()
                .contains("needs a board")
        );
        assert!(p("flash xiaos3 --foreign f --image-for xiaos3 --serial AA:BB:CC:DD:EE:FF --backup --dev").is_err());
        assert!(
            p("flash xiaos3 --foreign f --image-for xiaos3 --serial AA:BB:CC:DD:EE:FF --backup")
                .is_err()
        );
        // Board-appropriate serial validation.
        assert!(
            p("flash xiaos3 --foreign f --image-for xiaos3 --serial 0123456789ABCDEF --backup d")
                .is_err()
        );
        assert!(p("flash xiao --foreign f --image-for xiao --serial a/b --backup d").is_err());
        assert!(
            p("flash xiao --foreign f --image-for xiao --serial 2886:0066:AB --backup d").is_err()
        );
        assert!(
            p("flash xiao54 --foreign f --image-for xiao54 --serial 0123ABCD --backup d").is_err()
        );
        let e = p(&format!(
            "flash xiao54lr --foreign f --image-for xiao54lr --serial {} --backup d",
            "2886:0066:69C403A1" // the xiao54 default probe
        ))
        .unwrap_err();
        assert!(e.contains("default probe"), "{e}");
    }

    #[test]
    fn foreign_flags_given_twice_are_refused() {
        let base =
            "flash xiaos3 --foreign f --image-for xiaos3 --serial AA:BB:CC:DD:EE:FF --backup d";
        for (extra, flag) in [
            ("--foreign g", "--foreign"),
            ("--image-for rak3112", "--image-for"),
            ("--backup e", "--backup"),
            ("--serial AA:BB:CC:DD:EE:00", "--serial"),
            (
                "--replace-bootloader --replace-bootloader",
                "--replace-bootloader",
            ),
        ] {
            let e = p(&format!("{base} {extra}")).unwrap_err();
            assert_eq!(e, format!("{flag} given twice"), "{extra}");
        }
        // The other flash paths are unchanged: the last --serial wins there.
        let Ok(Command::Flash(f)) =
            p("flash rak companion --serial 0123456789ABCDEF --serial FEDCBA9876543210")
        else {
            panic!("parse failed")
        };
        assert_eq!(f.serial.as_deref(), Some("FEDCBA9876543210"));
    }

    #[test]
    fn replace_bootloader_needs_foreign() {
        for s in [
            "flash xiaos3 repeater --replace-bootloader --serial AA:BB:CC:DD:EE:FF",
            "flash xiaos3 --image a.elf --replace-bootloader",
            "flash xiaos3 repeater --image-for xiaos3 --serial AA:BB:CC:DD:EE:FF",
            "flash xiaos3 --image a.elf --image-for xiaos3",
        ] {
            let e = p(s).unwrap_err();
            assert!(e.contains("only goes with --foreign"), "{s}: {e}");
        }
    }

    #[test]
    fn flash_allow_unknown_bootloader_is_an_nrf52_option() {
        match p("flash t114 repeater --serial S1 --allow-unknown-bootloader").unwrap() {
            Command::Flash(a) => assert!(a.allow_unknown_bootloader),
            other => panic!("{other:?}"),
        }
        match p("flash t114 repeater --serial S1").unwrap() {
            Command::Flash(a) => assert!(!a.allow_unknown_bootloader),
            other => panic!("{other:?}"),
        }
        for bad in [
            "flash xiao54 companion --allow-unknown-bootloader",
            "flash xiaos3 companion --serial AA:BB:CC:DD:EE:FF --allow-unknown-bootloader",
            "flash xiao54 --image a.elf --allow-unknown-bootloader",
            "flash t114 --foreign a.uf2 --image-for t114 --serial S1 --backup d \
             --allow-unknown-bootloader",
        ] {
            assert!(
                p(bad).unwrap_err().contains("--allow-unknown-bootloader"),
                "{bad}"
            );
        }
    }

    #[test]
    fn flash_arguments() {
        let Ok(Command::Flash(f)) = p("flash rak companion --serial 0123456789ABCDEF") else {
            panic!("parse failed")
        };
        assert_eq!(f.image.bin, "rak3401_1w_companion");
        assert_eq!(f.serial.as_deref(), Some("0123456789ABCDEF"));
        assert!(!f.dev);
        assert!(p("flash rak").is_err());
        assert!(p("flash rak companion --serial").is_err());
        assert!(p("flash xiao kiss --dev").is_err());
        assert!(p("flash all").is_err());
        assert!(
            p("flash bogus companion")
                .unwrap_err()
                .contains("unknown board")
        );
        assert!(p("flash rak kiss").unwrap_err().contains("no kiss"));
        assert!(p("flash rak bogus").unwrap_err().contains("unknown role"));
        assert!(p("flash rak companion --nope").is_err());
    }

    #[test]
    fn sign_and_keygen() {
        assert_eq!(
            p("sign a.ota b.ota --key-file /k/key.hex"),
            Ok(Command::Sign(SignArgs {
                files: vec!["a.ota".into(), "b.ota".into()],
                key: crate::ota::KeySource::File("/k/key.hex".into()),
            }))
        );
        assert_eq!(
            p("sign a.ota"),
            Ok(Command::Sign(SignArgs {
                files: vec!["a.ota".into()],
                key: crate::ota::KeySource::Env,
            }))
        );
        assert_eq!(
            p("sign --key-stdin a.ota"),
            Ok(Command::Sign(SignArgs {
                files: vec!["a.ota".into()],
                key: crate::ota::KeySource::Stdin,
            }))
        );
        assert!(
            p("sign a.ota --key-stdin --key-file k")
                .unwrap_err()
                .contains("exclude")
        );
        assert!(p("sign").unwrap_err().starts_with("usage:"));
        assert!(p("sign --key-file k").unwrap_err().starts_with("usage:"));
        assert!(
            p("sign a.ota --key-file")
                .unwrap_err()
                .contains("needs a path")
        );
        assert!(p("sign a.ota --key-file -x").is_err());
        assert!(
            p("sign a.ota --key-file k --key-file j")
                .unwrap_err()
                .contains("twice")
        );
        assert!(p("sign a.ota --nope").unwrap_err().contains("--nope"));
        assert!(p("sign -a.ota").is_err());
        assert_eq!(p("ota-keygen /k"), Ok(Command::OtaKeygen("/k".into())));
        assert!(p("ota-keygen").unwrap_err().starts_with("usage:"));
        assert!(p("ota-keygen -d").is_err());
        assert!(p("ota-keygen a b").is_err());
    }

    #[test]
    fn otafix_pack_command() {
        let ok = "otafix-pack --board t1 --uf2 u.uf2 --out o.zip --version 0.9.2 \
                  --board-id X --softdevice s140";
        assert_eq!(
            p(ok),
            Ok(Command::OtafixPack(OtafixPackArgs {
                board: Board::HeltecT1,
                uf2: "u.uf2".into(),
                out: "o.zip".into(),
                version: "0.9.2".into(),
                board_id: "X".into(),
                softdevice: "s140".into(),
            }))
        );
        for bad in [
            "otafix-pack",
            "otafix-pack --board t1 --uf2 u --out o --version v --board-id i",
            "otafix-pack --board nope --uf2 u --out o --version v --board-id i --softdevice s",
            "otafix-pack --board t1 --board t1 --uf2 u --out o --version v --board-id i --softdevice s",
            "otafix-pack --board t1 --uf2 u --out o --version v --board-id i --softdevice",
            "otafix-pack --board t1 --uf2 u --out o --version v --board-id i --softdevice s extra",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn gdfu_pack_command() {
        let base = "gdfu-pack --board t114 --uf2 u.uf2 --out o.zip --version gdfu-1.2.3 \
                    --board-id X --softdevice s140";
        assert_eq!(
            p(&format!("{base} --gdfu-board 1 --band 915")),
            Ok(Command::GdfuPack(GdfuPackArgs {
                package: OtafixPackArgs {
                    board: Board::HeltecT114,
                    uf2: "u.uf2".into(),
                    out: "o.zip".into(),
                    version: "gdfu-1.2.3".into(),
                    board_id: "X".into(),
                    softdevice: "s140".into(),
                },
                gdfu_board: 1,
                band: crate::gdfu::Band::B915,
            }))
        );
        for tail in [
            "",
            "--gdfu-board 1",
            "--band 915",
            "--gdfu-board 1 --band 900",
            "--gdfu-board 256 --band 915",
            "--gdfu-board x --band 915",
            "--gdfu-board 1 --gdfu-board 1 --band 915",
            "--gdfu-board 1 --band 915 --band 915",
            "--gdfu-board 1 --band 915 extra",
            "--gdfu-board 1 --band",
        ] {
            assert!(p(&format!("{base} {tail}")).is_err(), "{tail}");
        }
    }

    #[test]
    fn manifest_commands() {
        assert_eq!(
            p("sign-manifest m.json --key-stdin"),
            Ok(Command::SignManifest(SignManifestArgs {
                file: "m.json".into(),
                key: crate::ota::KeySource::Stdin,
            }))
        );
        assert_eq!(
            p("sign-manifest --key-file /k m.json"),
            Ok(Command::SignManifest(SignManifestArgs {
                file: "m.json".into(),
                key: crate::ota::KeySource::File("/k".into()),
            }))
        );
        for bad in [
            "sign-manifest",
            "sign-manifest m.json",
            "sign-manifest --key-stdin",
            "sign-manifest a b --key-stdin",
            "sign-manifest a --key-stdin --key-file k",
            "sign-manifest a --key-stdin --key-stdin",
            "sign-manifest a --key-file -x",
            "sign-manifest a --nope",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
        assert_eq!(
            p("verify-manifest --pubkey ab m.json"),
            Ok(Command::VerifyManifest(VerifyManifestArgs {
                file: "m.json".into(),
                pubkey: "ab".into(),
            }))
        );
        for bad in [
            "verify-manifest m.json",
            "verify-manifest --pubkey ab",
            "verify-manifest --pubkey",
            "verify-manifest --pubkey a --pubkey b m",
            "verify-manifest --pubkey a m n",
            "verify-manifest --pubkey a m --x",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_command() {
        assert!(p("deploy").unwrap_err().contains("deploy"));
    }
}
