//! `cargo xtask menu`: choose a board, a role and a flavour, then build and flash.
//!
//! Every step is a small numbered prompt (see [`crate::pick`]). The build and the flash are the
//! ones `cargo xtask build` and `cargo xtask flash` run, so every check they make still applies.
//! Only EmberMesh images built from the table are offered: no foreign files, no tool images, no
//! bench or experimental variants, no bootloader or erase options, and the board is always
//! chosen explicitly (USB cannot tell most boards apart).

use std::path::Path;

use crate::cli::{BuildArgs, FlashArgs, Selection};
use crate::pick::{Candidate, Io, Item, Scan, boards_for, chip_name, render_list, render_summary};
use crate::table::{Board, Chip, IMAGES, Image};
use crate::{Error, Result};

/// One way to build a role: the release image, or a development variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flavour {
    /// The nRF54L15 `--dev` variant.
    pub dev: bool,
    /// What the menu says about it.
    pub label: String,
    /// Whether the image accepts unsigned updates or debug access, and so must not go on a node in
    /// use.
    pub flagged: bool,
}

/// The images the menu offers for `board`: node images only. Tool images (`maint`, `wipe`) and the
/// debug-only images are left out.
pub fn roles_for(board: Board) -> Vec<&'static Image> {
    IMAGES
        .iter()
        .filter(|i| i.board == board && i.shipped && !i.role.is_tool())
        .collect()
}

/// The flavours of `image`. The ESP32-S3 build is decided by `EM_OTA_PUBKEY` (set: a release
/// build for that key; unset: a dev build that accepts unsigned OTA packages), so the menu shows
/// the one the environment gives instead of choosing for you.
pub fn flavours(image: &Image, ota_key_set: bool) -> Vec<Flavour> {
    match image.chip {
        Chip::Nrf52840 => vec![Flavour {
            dev: false,
            label: "release".into(),
            flagged: false,
        }],
        Chip::Nrf54l15 => vec![
            Flavour {
                dev: false,
                label: "release".into(),
                flagged: false,
            },
            Flavour {
                dev: true,
                label: "DEV (uart-companion, debug-awake, rtt, hang-test; not for a node in use)"
                    .into(),
                flagged: true,
            },
        ],
        Chip::Esp32s3 if ota_key_set => vec![Flavour {
            dev: false,
            label:
                "signed with the key in EM_OTA_PUBKEY (a stand-in or throwaway key is not for a \
                    node in use)"
                    .into(),
            flagged: false,
        }],
        Chip::Esp32s3 => vec![Flavour {
            dev: false,
            label: "DEV, UNSIGNED (EM_OTA_PUBKEY is not set: accepts unsigned OTA packages from \
                     anyone in range; not for a node in use)"
                .into(),
            flagged: true,
        }],
    }
}

/// What the user chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The board found.
    pub cand: Candidate,
    /// The board type chosen.
    pub board: Board,
    /// The image.
    pub image: &'static Image,
    /// The `--dev` variant.
    pub dev: bool,
}

fn pick<T: Clone>(io: &mut Io<'_>, what: &str, items: &[T]) -> Result<T> {
    if let [one] = items {
        return Ok(one.clone());
    }
    let i = io.choose(
        &format!("{what} [1-{}, q to quit] ", items.len()),
        items.len(),
    )?;
    Ok(items[i].clone())
}

fn role_line(i: usize, img: &Image) -> String {
    let note = if img.release {
        ""
    } else {
        "  (test only, never released)"
    };
    format!("  {}) {}{note}\n", i + 1, img.role)
}

/// Runs the prompts and returns the confirmed plan.
///
/// # Errors
///
/// No board connected, the user quits or declines, or input ends.
pub fn choose(io: &mut Io<'_>, sc: &Scan, ota_key_set: bool) -> Result<Plan> {
    if sc.boards.is_empty() {
        return Err(Error::from(
            "no board found: plug one in (an nRF52840 shows up running EmberMesh firmware or in \
             its UF2 bootloader), or use `cargo xtask build` and `flash` with --serial",
        ));
    }
    let items: Vec<Item> = sc.boards.iter().cloned().map(Item::Board).collect();
    io.say(&render_list("Connected boards:", &items, &sc.other_lines()))?;
    let cand = pick(io, "Which board?", &sc.boards)?;
    let boards = boards_for(&cand);
    if boards.is_empty() {
        return Err(Error::from(
            "this probe is the default probe of xiao-nrf54l15, which the menu does not offer for \
             another board; pass --serial to the commands",
        ));
    }
    io.say(&format!(
        "USB shows a {}; which board is it?\n",
        chip_name(cand.chip)
    ))?;
    for (i, b) in boards.iter().enumerate() {
        io.say(&format!("  {}) {b}\n", i + 1))?;
    }
    let board = pick(io, "Board type?", &boards)?;
    let roles = roles_for(board);
    io.say(&format!("Roles for {board}:\n"))?;
    for (i, r) in roles.iter().enumerate() {
        io.say(&role_line(i, r))?;
    }
    let image = pick(io, "Role?", &roles)?;
    let fl = flavours(image, ota_key_set);
    io.say("Build:\n")?;
    for (i, f) in fl.iter().enumerate() {
        io.say(&format!("  {}) {}\n", i + 1, f.label))?;
    }
    let flavour = pick(io, "Build?", &fl)?;
    let plan = Plan {
        cand,
        board,
        image,
        dev: flavour.dev,
    };
    let what = format!(
        "build and flash {} ({})",
        image.role,
        image.stem(flavour.dev)
    );
    io.say(&render_summary(
        &what,
        board,
        &Item::Board(plan.cand.clone()),
    ))?;
    io.say(&format!("  build     {}\n", flavour.label))?;
    if !image.release {
        io.say("  note      test image: built for development, never released\n")?;
    }
    if flavour.flagged {
        io.say("  WARNING   this build is not for a node you use\n")?;
    }
    if board.chip() == Chip::Esp32s3 {
        io.say(
            "  note      a node that runs another image (ZephCore, MeshCore, blank) is refused \
             unless you first run `cargo xtask backup <board> --serial <MAC> <dir>` and then \
             `cargo xtask flash ... --backup <dir>`; this menu does not do that\n",
        )?;
    }
    precheck(&plan)?;
    if !io.confirm("Build, then write it to this board?")? {
        return Err(Error::from("cancelled; nothing was written"));
    }
    Ok(plan)
}

impl Scan {
    fn other_lines(&self) -> Vec<String> {
        self.other.iter().map(|o| o.0.clone()).collect()
    }
}

/// Checks that need no build and no board access, so a refusal comes before the build: the board
/// and the image are the same chip as the device, the serial is well formed for the chip, and the
/// board accepts that probe. These are the checks `flash` runs first.
///
/// # Errors
///
/// What `flash` would refuse.
pub fn precheck(plan: &Plan) -> Result<()> {
    let c = &plan.cand;
    if plan.board.chip() != c.chip || plan.image.chip != c.chip || plan.image.board != plan.board {
        return Err(Error::from(format!(
            "{} is a {} board; {} is not one: nothing was built",
            c.serial,
            chip_name(c.chip),
            plan.board
        )));
    }
    match c.chip {
        Chip::Nrf52840 => {
            if !crate::flash::valid_serial(&c.value) {
                return Err(Error::from(format!("`{}` is not a board serial", c.value)));
            }
        }
        Chip::Nrf54l15 => {
            if !crate::flash::valid_probe(&c.value) {
                return Err(Error::from(format!(
                    "`{}` is not a probe selector (VID:PID:SERIAL)",
                    c.value
                )));
            }
            crate::backup::require_probe_serial(plan.board, Some(&c.value))?;
        }
        Chip::Esp32s3 => {
            crate::backup::esp32s3::mac_arg(&c.value)?;
        }
    }
    Ok(())
}

/// The build and the flash the plan stands for: the serial is set and every option beyond the
/// image, the `--dev` choice and the serial is off.
pub fn args_for(plan: &Plan) -> (BuildArgs, FlashArgs) {
    (
        BuildArgs {
            selection: Selection::One(plan.image, plan.dev),
            extras: Vec::new(),
            target_kib: None,
            fail_kib: None,
            no_esp: false,
            dmg_test: false,
            crypto_v2: false,
            settings_probe: false,
            ota_bench: false,
            lua_bench: false,
            ext_probe: false,
            rx_fix_8b5: false,
        },
        FlashArgs {
            image: plan.image,
            dev: plan.dev,
            serial: Some(plan.cand.value.clone()),
            port: None,
            erase_data: false,
            backup: None,
            dmg_test: false,
            crypto_v2: false,
            settings_probe: false,
            ota_bench: false,
            lua_bench: false,
            ext_probe: false,
            allow_unknown_bootloader: false,
            build: false,
        },
    )
}

/// Prompts, then calls `build` and `flash` with the arguments of the confirmed plan.
///
/// # Errors
///
/// A cancelled menu, a refused pre-check, or an error of `build` or `flash` (the flash does not
/// run after a failed build).
pub fn run_with(
    io: &mut Io<'_>,
    sc: &Scan,
    ota_key_set: bool,
    build: &mut dyn FnMut(&BuildArgs) -> Result<()>,
    flash: &mut dyn FnMut(&FlashArgs) -> Result<()>,
) -> Result<()> {
    let plan = choose(io, sc, ota_key_set)?;
    let (b, f) = args_for(&plan);
    build(&b)?;
    flash(&f)
}

/// The `cargo xtask menu` command: choose, then build and flash through the usual code paths.
///
/// # Errors
///
/// Not a terminal, a cancelled menu, or any error of the build or the flash.
pub fn run(root: &Path) -> Result<()> {
    if !crate::pick::interactive() {
        return Err(Error::from(
            "menu needs a terminal (and neither CI nor EMBERMESH_NO_PROMPT set); use `cargo xtask \
             build` and `cargo xtask flash ... --serial`",
        ));
    }
    let sc = crate::pick::scan_system();
    let key = std::env::var_os(crate::ota::PUBKEY_ENV).is_some_and(|v| !v.is_empty());
    let stdin = std::io::stdin();
    let (mut input, mut out) = (stdin.lock(), std::io::stdout().lock());
    run_with(
        &mut Io {
            input: &mut input,
            out: &mut out,
        },
        &sc,
        key,
        &mut |b| crate::build(b),
        &mut |f| crate::flash::flash(root, f),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pick::{UsbDev, scan};
    use crate::table::Role;

    fn dev(vid: u16, pid: u16, m: &str, p: &str, s: &str) -> UsbDev {
        UsbDev {
            vid,
            pid,
            manufacturer: m.into(),
            product: p.into(),
            serial: s.into(),
        }
    }

    fn sc() -> Scan {
        scan(
            &[
                dev(
                    0x2FE3,
                    6,
                    "EmberMesh",
                    "EmberMesh Companion",
                    "0123456789ABCDEF",
                ),
                dev(
                    0x303A,
                    0x1001,
                    "Espressif",
                    "USB JTAG/serial debug unit",
                    "AA:BB:CC:DD:EE:01",
                ),
            ],
            &[],
        )
    }

    fn run_menu(answers: &str, key: bool) -> (Result<Plan>, String) {
        let mut input = answers.as_bytes();
        let mut out = Vec::new();
        let r = choose(
            &mut Io {
                input: &mut input,
                out: &mut out,
            },
            &sc(),
            key,
        );
        (r, String::from_utf8(out).unwrap())
    }

    #[test]
    fn roles_leave_out_tools_and_debug_images() {
        for b in Board::ALL {
            let r = roles_for(b);
            assert!(!r.is_empty(), "{b}");
            assert!(
                r.iter()
                    .all(|i| !i.role.is_tool() && !i.role.is_dev() && i.shipped)
            );
        }
        assert!(
            roles_for(Board::Xiao)
                .iter()
                .all(|i| !matches!(i.role, Role::Maint | Role::Wipe | Role::Bringup))
        );
        assert_eq!(roles_for(Board::LilygoTdeck).len(), 1);
    }

    #[test]
    fn flavours_flag_unsigned_and_dev_builds() {
        let nrf52 = roles_for(Board::Xiao)[0];
        assert_eq!(flavours(nrf52, false).len(), 1);
        assert!(!flavours(nrf52, false)[0].flagged);
        let nrf54 = roles_for(Board::Xiao54)[0];
        let f = flavours(nrf54, false);
        assert!(!f[0].dev && f[1].dev && f[1].flagged);
        let esp = roles_for(Board::XiaoEsp32s3)[0];
        let unsigned = flavours(esp, false);
        assert!(unsigned[0].flagged && unsigned[0].label.contains("UNSIGNED"));
        let keyed = flavours(esp, true);
        assert!(!keyed[0].flagged && keyed[0].label.contains("EM_OTA_PUBKEY"));
    }

    #[test]
    fn the_menu_walks_board_type_role_build_and_confirms() {
        // Board 1 (nRF52840), board type 1 (xiao-nrf52840), role 1, y.
        let (r, out) = run_menu("1\n1\n1\ny\n", false);
        let p = r.unwrap();
        assert_eq!(p.cand.value, "0123456789ABCDEF");
        assert_eq!(p.board, Board::Xiao);
        assert_eq!(p.image.board, Board::Xiao);
        assert!(!p.dev);
        assert!(out.contains("About to build and flash"), "{out}");
        assert!(out.contains("serial    0123456789ABCDEF"), "{out}");
        assert!(!out.contains("ttyACM"));
    }

    #[test]
    fn an_esp_build_without_a_key_is_flagged_before_the_confirm() {
        let (r, out) = run_menu("2\n1\n1\ny\n", false);
        let p = r.unwrap();
        assert_eq!(p.board, Board::XiaoEsp32s3);
        assert!(out.contains("UNSIGNED") && out.contains("WARNING"), "{out}");
        let (_, out) = run_menu("2\n1\n1\ny\n", true);
        assert!(!out.contains("UNSIGNED"), "{out}");
    }

    #[test]
    fn declining_quitting_and_no_board_write_nothing() {
        assert!(run_menu("1\n1\n1\nn\n", false).0.is_err());
        assert!(run_menu("q\n", false).0.is_err());
        assert!(run_menu("1\n", false).0.is_err());
        let mut input: &[u8] = b"";
        let mut out = Vec::new();
        let e = choose(
            &mut Io {
                input: &mut input,
                out: &mut out,
            },
            &Scan::default(),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("no board found"), "{e}");
    }

    fn probe_scan() -> Scan {
        scan(
            &[dev(
                0x2886,
                0x66,
                "Seeed",
                "XIAO nrf54 CMSIS-DAP",
                "11112222",
            )],
            &[],
        )
    }

    #[test]
    fn nrf54_dev_goes_through_build_and_flash_with_only_the_serial_set() {
        // Board 1 of 1 and the type are auto, role 1, flavour 2 (DEV), then y; the xiao54
        // is the first of its two boards.
        let sc = probe_scan();
        let mut input: &[u8] = b"1\n1\n2\ny\n";
        let mut out = Vec::new();
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let (mut built, mut flashed) = (None, None);
        run_with(
            &mut Io {
                input: &mut input,
                out: &mut out,
            },
            &sc,
            false,
            &mut |b| {
                calls.borrow_mut().push("build".into());
                built = Some((
                    matches!(b.selection, Selection::One(_, true)),
                    b.extras.is_empty()
                        && !b.no_esp
                        && !b.dmg_test
                        && !b.crypto_v2
                        && !b.settings_probe
                        && !b.ota_bench
                        && !b.lua_bench
                        && !b.ext_probe,
                ));
                Ok(())
            },
            &mut |f| {
                calls.borrow_mut().push("flash".into());
                flashed = Some(f.image.bin);
                assert_eq!(f.serial.as_deref(), Some("2886:0066:11112222"));
                assert!(f.dev && f.backup.is_none() && !f.erase_data);
                assert!(
                    !f.dmg_test
                        && !f.crypto_v2
                        && !f.settings_probe
                        && !f.ota_bench
                        && !f.lua_bench
                        && !f.ext_probe
                );
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*calls.borrow(), ["build", "flash"]);
        assert_eq!(built, Some((true, true)));
        assert_eq!(flashed, Some("xiao_nrf54l15_companion"));
        let o = String::from_utf8(out).unwrap();
        assert!(
            o.contains("DEV") && o.contains("probe     2886:0066:11112222"),
            "{o}"
        );
    }

    #[test]
    fn a_failed_build_never_flashes() {
        let sc = probe_scan();
        let mut input: &[u8] = b"1\n1\n1\ny\n";
        let mut out = Vec::new();
        let mut flashed = false;
        let r = run_with(
            &mut Io {
                input: &mut input,
                out: &mut out,
            },
            &sc,
            false,
            &mut |_| Err(Error::from("boom")),
            &mut |_| {
                flashed = true;
                Ok(())
            },
        );
        assert!(r.is_err() && !flashed);
    }

    #[test]
    fn args_for_sets_the_serial_and_turns_every_extra_off() {
        let sc = sc();
        let image = roles_for(Board::Xiao)[1];
        let plan = Plan {
            cand: sc.boards[0].clone(),
            board: Board::Xiao,
            image,
            dev: false,
        };
        let (b, f) = args_for(&plan);
        assert_eq!(b.selection, Selection::One(image, false));
        assert!(b.extras.is_empty() && b.target_kib.is_none() && b.fail_kib.is_none());
        assert!(
            !b.no_esp
                && !b.dmg_test
                && !b.crypto_v2
                && !b.settings_probe
                && !b.ota_bench
                && !b.lua_bench
                && !b.ext_probe
        );
        assert_eq!(f.serial.as_deref(), Some("0123456789ABCDEF"));
        assert!(f.backup.is_none() && !f.erase_data && !f.dev);
    }

    #[test]
    fn a_plan_for_the_wrong_chip_is_refused_before_the_build() {
        let sc = sc();
        let plan = Plan {
            cand: sc.boards[0].clone(),
            board: Board::Xiao54,
            image: roles_for(Board::Xiao54)[0],
            dev: false,
        };
        let e = precheck(&plan).unwrap_err().to_string();
        assert!(e.contains("nothing was built"), "{e}");
        let good = Plan {
            cand: sc.boards[0].clone(),
            board: Board::Xiao,
            image: roles_for(Board::Xiao)[0],
            dev: false,
        };
        assert!(precheck(&good).is_ok());
        // The LR2021 carrier refuses the default probe even if a plan names it.
        let mut c = probe_scan().boards[0].clone();
        c.value = crate::backup::probe::DEFAULT_PROBE.to_owned();
        let lr = Plan {
            cand: c,
            board: Board::Xiao54Lr2021,
            image: roles_for(Board::Xiao54Lr2021)[0],
            dev: false,
        };
        assert!(precheck(&lr).is_err());
    }

    #[test]
    fn an_esp_summary_tells_how_to_flash_over_another_image() {
        let (_, out) = run_menu("2\n1\n1\ny\n", true);
        assert!(
            out.contains("cargo xtask backup") && out.contains("--backup"),
            "{out}"
        );
        assert!(
            out.contains("signed with the key in EM_OTA_PUBKEY"),
            "{out}"
        );
    }

    #[test]
    fn the_default_probe_is_not_offered_the_lr2021_carrier() {
        let s = scan(
            &[dev(
                0x2886,
                0x66,
                "Seeed",
                "XIAO nrf54 CMSIS-DAP",
                "69C403A1",
            )],
            &[],
        );
        let mut input: &[u8] = b"1\n1\ny\n";
        let mut out = Vec::new();
        let p = choose(
            &mut Io {
                input: &mut input,
                out: &mut out,
            },
            &s,
            false,
        )
        .unwrap();
        // Only the xiao54 is left for the default probe, so the board type is not asked.
        assert_eq!(p.board, Board::Xiao54);
    }
}
