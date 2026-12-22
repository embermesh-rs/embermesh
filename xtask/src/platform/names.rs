//! The by-id names of Windows' USB devices.
//!
//! Linux names a USB port or drive by its strings, `usb-<vendor>_<product>_<serial>-if00`, and the
//! rest of xtask finds boards by parsing those names. Windows has no such names. This module makes
//! them from what Windows reports (instance ids, the bus-reported description, the drive's inquiry
//! strings), each tied to its COM port or drive letter, so the same parsers and the same refusals
//! serve both systems.
//!
//! Nothing here calls Windows: the records come from `windows::device`, and the tests feed made-up
//! ones on every system.

use std::io;
use std::path::PathBuf;

use crate::backup::esp32s3::espflash::check_bridge_name;
use crate::pick::UsbDev;
use crate::{Error, Result};

/// The vendor id of the EmberMesh firmware (and of ZephCore, with other strings).
const VID_EMBERMESH: u16 = 0x2FE3;
/// Adafruit, whose UF2 bootloader the nRF52840 boards run.
const VID_ADAFRUIT: u16 = 0x239A;
/// Espressif, the ESP32-S3's own USB-Serial-JTAG port.
const VID_ESPRESSIF: u16 = 0x303A;
/// Silicon Labs, the CP210x USB-UART bridges.
const VID_SILABS: u16 = 0x10C4;

/// A device node: its instance id and the product string the device itself reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    /// The instance id, such as `USB\VID_2FE3&PID_0006\0123456789ABCDEF`.
    pub instance: String,
    /// `DEVPKEY_Device_BusReportedDeviceDesc`: the USB product string of a USB device. (The
    /// friendly name comes from the driver and says nothing about the board.)
    pub product: String,
}

/// A serial port that is present.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Port {
    /// The port name, such as `COM7`.
    pub com: String,
    /// The port's device node, then its parents, nearest first.
    pub nodes: Vec<Node>,
}

/// A mounted volume of a disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Volume {
    /// The root of the drive letter, such as `E:\`: for messages only, as Windows can give the
    /// letter to another drive at any time.
    pub root: String,
    /// The root of the volume itself, `\\?\Volume{<guid>}\`, which stays with it.
    pub path: String,
    /// The disk's device node, then its parents, nearest first.
    pub nodes: Vec<Node>,
    /// The vendor string of the disk's inquiry data.
    pub vendor: String,
    /// The product string of the disk's inquiry data.
    pub product: String,
}

/// What Windows says is plugged in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct System {
    /// The USB device nodes, interfaces of composite devices included.
    pub devices: Vec<Node>,
    /// The serial ports.
    pub ports: Vec<Port>,
    /// The volumes on removable disks.
    pub volumes: Vec<Volume>,
}

/// What a USB instance id says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UsbId {
    vid: u16,
    pid: u16,
    /// The interface number, if this node is one interface of a composite device.
    interface: Option<u8>,
    /// The USB serial number in upper case (Windows does not always keep its case). `None` for an
    /// interface, and for a device without a serial: Windows then makes up an id with `&` in it.
    serial: Option<String>,
}

/// `s` without `prefix`, in any letter case.
pub fn strip_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Parses `USB\VID_vvvv&PID_pppp[&MI_ii]\<id>`; `None` for any other instance id (a hub's root, a
/// disk, a port of another bus).
fn usb_id(instance: &str) -> Option<UsbId> {
    let (hardware, id) = strip_ci(instance, r"USB\")?.split_once('\\')?;
    let mut parts = hardware.split('&');
    let hex = |s: &str, digits: usize| {
        (s.len() == digits && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u16::from_str_radix(s, 16).ok())
            .flatten()
    };
    let vid = hex(strip_ci(parts.next()?, "VID_")?, 4)?;
    let pid = hex(strip_ci(parts.next()?, "PID_")?, 4)?;
    let mut interface = None;
    for p in parts {
        if let Some(n) = strip_ci(p, "MI_") {
            interface = Some(u8::try_from(hex(n, 2)?).ok()?);
        }
    }
    let made_up = id.is_empty() || id.contains(['&', '\\']);
    let serial = (interface.is_none() && !made_up).then(|| id.to_ascii_uppercase());
    Some(UsbId {
        vid,
        pid,
        interface,
        serial,
    })
}

/// The USB device behind a port or disk (the nearest node that is a whole device, not one
/// interface of it), and the interface number the chain passed through, 0 if none.
fn usb_device(nodes: &[Node]) -> Option<(UsbId, u8, &Node)> {
    let mut interface = None;
    for n in nodes {
        match usb_id(&n.instance) {
            Some(id) if id.interface.is_some() => interface = interface.or(id.interface),
            Some(id) => return Some((id, interface.unwrap_or(0), n)),
            None => {}
        }
    }
    None
}

/// The manufacturer string of a device, as far as its vendor id and product string prove it:
/// Windows does not report the string itself. EmberMesh shares its vendor id with other firmware,
/// and all its product strings start with its name.
fn vendor(id: &UsbId, product: &str) -> &'static str {
    match id.vid {
        VID_EMBERMESH if product.starts_with("EmberMesh") => "EmberMesh",
        VID_ADAFRUIT => "Adafruit",
        VID_ESPRESSIF => "Espressif",
        VID_SILABS => "Silicon Labs",
        _ => "",
    }
}

/// A string as udev puts it into a name: runs of white space become one `_`, and so does any
/// character but ASCII letters, digits and `#+-.:=@_`.
fn field(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "#+-.:=@_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `COMn` in its usual form, for a name in any letter case. Anything else (a path, `COM0`, a
/// leading zero) is `None`.
pub fn com_name(s: &str) -> Option<String> {
    let digits = strip_ci(s, "COM")?;
    let ok = (1..=3).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0');
    ok.then(|| format!("COM{digits}"))
}

impl Port {
    /// The by-id name of this port. A device without a serial number has none (no board could be
    /// told by it), except a CP210x bridge, which the user names by its port anyway.
    fn name(&self) -> Option<String> {
        let (id, interface, device) = usb_device(&self.nodes)?;
        let product = device.product.as_str();
        let bridge = id.vid == VID_SILABS;
        if id.serial.is_none() && !bridge {
            return None;
        }
        let vendor = match vendor(&id, product) {
            "" => format!("{:04x}", id.vid),
            v => field(v),
        };
        let product = match field(product) {
            p if p.is_empty() => format!("{:04x}", id.pid),
            p => p,
        };
        let serial = id
            .serial
            .map(|s| format!("_{}", field(&s)))
            .unwrap_or_default();
        // The Linux driver of the bridge adds a port number.
        let tail = if bridge { "-port0" } else { "" };
        Some(format!(
            "usb-{vendor}_{product}{serial}-if{interface:02x}{tail}"
        ))
    }

    /// Whether this port is on the USB device with the instance id `device`.
    pub fn is_on(&self, device: &str) -> bool {
        usb_device(&self.nodes).is_some_and(|(_, _, n)| n.instance.eq_ignore_ascii_case(device))
    }

    /// What stays the same while the same device is on this port: the port and the device's
    /// instance id. Opaque; only compared.
    fn identity(&self) -> PathBuf {
        let ids: Vec<&str> = self.nodes.iter().map(|n| n.instance.as_str()).collect();
        PathBuf::from(format!("{}|{}", self.com, ids.join("|")))
    }
}

impl Volume {
    /// The by-id name of this volume's disk; `None` if it is not a USB disk with a serial number.
    fn name(&self) -> Option<String> {
        // `USBSTOR\DISK&VEN_..&PROD_..&REV_..\<id>&<lun>`: the id is the USB serial number of
        // a plain stick, and one Windows made up for the disk of a composite device.
        let disk = strip_ci(&self.nodes.first()?.instance, r"USBSTOR\")?;
        let lun: u8 = disk.rsplit_once('&')?.1.parse().ok()?;
        let serial = usb_device(&self.nodes)?.0.serial?;
        Some(format!(
            "usb-{}_{}_{}-0:{lun}",
            field(&self.vendor),
            field(&self.product),
            field(&serial)
        ))
    }

    /// The serial number of the USB device this volume is on.
    pub fn serial(&self) -> Option<String> {
        usb_device(&self.nodes)?.0.serial
    }

    /// The instance id of the USB device this volume is on.
    pub fn device(&self) -> Option<&str> {
        usb_device(&self.nodes).map(|(_, _, n)| n.instance.as_str())
    }
}

/// Whether the USB device with the instance id `device` has gone, given the ids of the present
/// ones. A failed query proves nothing, so it has not. (The firmware that starts after a flash has
/// the same serial number and another product id, so another instance id.)
pub fn has_left(present: &io::Result<Vec<String>>, device: &str) -> bool {
    present
        .as_ref()
        .is_ok_and(|ids| !ids.iter().any(|id| id.eq_ignore_ascii_case(device)))
}

/// The device path of the volume in `\\?\Volume{<guid>}\<file>`.
pub fn volume_device(path: &str) -> Option<&str> {
    strip_ci(path, r"\\?\Volume{")?;
    path.find('}').map(|end| &path[..=end])
}

/// The one of `all` called `name`. Two are refused: they could be two boards.
fn only<'a, T>(all: &'a [T], name: &str, name_of: fn(&T) -> Option<String>) -> Result<&'a T> {
    let mut same = all
        .iter()
        .filter(|x| name_of(x).is_some_and(|n| n.eq_ignore_ascii_case(name)));
    match (same.next(), same.next()) {
        (Some(one), None) => Ok(one),
        (None, _) => Err(Error::from(format!("{name} is not connected"))),
        (Some(_), Some(_)) => Err(Error::from(format!(
            "two devices are called {name}; unplug one of them"
        ))),
    }
}

impl System {
    /// The by-id names of the serial ports. A name two devices share is listed twice, so that the
    /// callers see that it is ambiguous.
    pub fn serial_names(&self) -> Vec<String> {
        self.ports.iter().filter_map(Port::name).collect()
    }

    /// The by-id names of the USB drives.
    pub fn disk_names(&self) -> Vec<String> {
        self.volumes.iter().filter_map(Volume::name).collect()
    }

    /// The port with this by-id name.
    ///
    /// # Errors
    ///
    /// There is none, or more than one, or another device claims its COM port too: the `COMn` that
    /// is then opened could be either.
    pub fn port(&self, name: &str) -> Result<&Port> {
        let port = only(&self.ports, name, Port::name)?;
        if self.ports.iter().filter(|p| p.com == port.com).count() > 1 {
            return Err(Error::from(format!(
                "two devices claim {}, the port of {name}; unplug one of them",
                port.com
            )));
        }
        Ok(port)
    }

    /// The volume with this by-id name.
    ///
    /// # Errors
    ///
    /// There is none, or more than one.
    pub fn volume(&self, name: &str) -> Result<&Volume> {
        only(&self.volumes, name, Volume::name)
    }

    /// The volume whose own root is `path`.
    pub fn volume_at(&self, path: &str) -> Option<&Volume> {
        self.volumes.iter().find(|v| v.path == path)
    }

    /// The whole USB devices, as the board picker takes them. A made-up id leaves the serial
    /// empty.
    pub fn usb_devices(&self) -> Vec<UsbDev> {
        self.devices
            .iter()
            .filter_map(|n| {
                let id = usb_id(&n.instance).filter(|id| id.interface.is_none())?;
                Some(UsbDev {
                    vid: id.vid,
                    pid: id.pid,
                    manufacturer: vendor(&id, &n.product).to_owned(),
                    product: n.product.clone(),
                    serial: id.serial.unwrap_or_default(),
                })
            })
            .collect()
    }

    /// Checks a `--port` for a board behind a CP210x bridge: a present `COMn` that is one. Returns
    /// the port name and the identity of the device on it.
    ///
    /// # Errors
    ///
    /// `given` is not `COMn`, no such port is present, or it is not a CP210x bridge.
    pub fn bridge(&self, given: &str) -> Result<(String, PathBuf)> {
        let shown = crate::pick::clean(given);
        let com = com_name(given).ok_or_else(|| {
            Error::from(format!(
                "--port `{shown}` is not a port name: give the bridge's port as COMn (Device \
                 Manager, \"Ports (COM & LPT)\", shows it)"
            ))
        })?;
        let mut same = self.ports.iter().filter(|p| p.com == com);
        let port = match (same.next(), same.next()) {
            (Some(p), None) => p,
            (None, _) => {
                return Err(Error::from(format!(
                    "--port {com}: no such port; is the board plugged in?"
                )));
            }
            (Some(_), Some(_)) => {
                return Err(Error::from(format!(
                    "--port {com}: two devices claim this port; refusing"
                )));
            }
        };
        let name = port
            .name()
            .ok_or_else(|| Error::from(format!("--port {com} is not a CP210x USB-UART bridge")))?;
        check_bridge_name(&format!("{com} ({})", crate::pick::clean(&name)), &name)?;
        Ok((com, port.identity()))
    }

    /// The identity of the device now on port `com`, to compare with what [`System::bridge`] gave.
    pub fn identity(&self, com: &str) -> Option<PathBuf> {
        let mut same = self.ports.iter().filter(|p| p.com == com);
        match (same.next(), same.next()) {
            (Some(p), None) => Some(p.identity()),
            _ => None,
        }
    }
}

/// The absolute path `path` with the prefix that lets Windows take it at any length: `\\?\C:\..`
/// for a drive, `\\?\UNC\server\share\..` for a network path. One that has the prefix, or names a
/// device (`\\.\`), is returned as it is. `path` must be in the form Windows gives a full path (`\`
/// only, no `.` or `..`): after the prefix nothing is changed any more.
pub fn to_verbatim(path: &[u16]) -> Vec<u16> {
    let slash = u16::from(b'\\');
    let (prefix, rest) = match path {
        [a, b, c, ..] if *a == slash && *b == slash && !(*b"?.").map(u16::from).contains(c) => {
            (r"\\?\UNC\", &path[2..])
        }
        [_, colon, s, ..] if *colon == u16::from(b':') && *s == slash => (r"\\?\", path),
        _ => return path.to_vec(),
    };
    prefix.encode_utf16().chain(rest.iter().copied()).collect()
}

/// A canonical Windows path without its `\\?\` prefix, where the plain form names the same file:
/// git, esptool and others do not take the prefix. A long path, or one with a name that Windows
/// reads differently without the prefix, is returned as it is.
pub fn strip_verbatim(path: &str) -> String {
    let plain = match path.strip_prefix(r"\\?\") {
        Some(rest) => match strip_ci(rest, r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None if rest.as_bytes().get(1) == Some(&b':') => rest.to_owned(),
            None => return path.to_owned(),
        },
        None => return path.to_owned(),
    };
    let reserved = |c: &str| {
        let stem = c.split('.').next().unwrap_or("").trim_end();
        let device = ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .any(|d| stem.eq_ignore_ascii_case(d));
        let numbered = ["COM", "LPT"]
            .iter()
            .any(|d| strip_ci(stem, d).is_some_and(|n| n.chars().count() == 1));
        c.ends_with(['.', ' ']) || c.contains('/') || device || numbered
    };
    if plain.len() >= 248 || plain.split('\\').any(reserved) {
        return path.to_owned();
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::esp32s3::espflash::choose_port;
    use crate::flash::{cdc_serial, drive_serial, touch_name};
    use crate::pick::{Mode, scan_with};

    const S: &str = "0123456789ABCDEF";

    fn node(instance: &str, product: &str) -> Node {
        Node {
            instance: instance.into(),
            product: product.into(),
        }
    }

    /// Interface `mi` of an EmberMesh companion (a composite device) with this device instance.
    fn companion(com: &str, mi: u8, instance: &str) -> Port {
        Port {
            com: com.into(),
            nodes: vec![
                node(
                    &format!(r"USB\VID_2FE3&PID_0006&MI_{mi:02X}\7&1a2b3c4d&0&00{mi:02X}"),
                    "USB Serial Device",
                ),
                node(
                    &format!(r"USB\VID_2FE3&PID_0006\{instance}"),
                    "EmberMesh Companion",
                ),
                node(r"USB\ROOT_HUB30\4&1&0&0", ""),
            ],
        }
    }

    fn jtag(com: &str, mac: &str) -> Port {
        Port {
            com: com.into(),
            nodes: vec![
                node(r"USB\VID_303A&PID_1001&MI_00\7&9&0&0000", "USB JTAG"),
                node(
                    &format!(r"USB\VID_303A&PID_1001\{mac}"),
                    "USB JTAG/serial debug unit",
                ),
            ],
        }
    }

    fn cp2102(com: &str, serial: &str) -> Port {
        Port {
            com: com.into(),
            nodes: vec![node(
                &format!(r"USB\VID_10C4&PID_EA60\{serial}"),
                "CP2102 USB to UART Bridge Controller",
            )],
        }
    }

    /// A made-up volume path for the drive letter `root`.
    fn volume_path(root: &str) -> String {
        format!(r"\\?\Volume{{0000-{}}}\", &root[..1])
    }

    fn uf2(root: &str, serial: &str) -> Volume {
        Volume {
            root: root.into(),
            path: volume_path(root),
            nodes: vec![
                node(
                    r"USBSTOR\DISK&VEN_ADAFRUIT&PROD_NRF_UF2&REV_1.0\7&5&0&0002&0",
                    "",
                ),
                node(r"USB\VID_239A&PID_0029&MI_02\7&5&0&0002", ""),
                node(&format!(r"USB\VID_239A&PID_0029\{serial}"), "nRF UF2"),
            ],
            vendor: "Adafruit".into(),
            product: "nRF UF2".into(),
        }
    }

    /// `ports` and `volumes`, with the USB devices they are on.
    fn system(ports: Vec<Port>, volumes: Vec<Volume>) -> System {
        let mut devices: Vec<Node> = Vec::new();
        for n in ports
            .iter()
            .flat_map(|p| &p.nodes)
            .chain(volumes.iter().flat_map(|v| &v.nodes))
        {
            if !devices.contains(n) {
                devices.push(n.clone());
            }
        }
        System {
            devices,
            ports,
            volumes,
        }
    }

    #[test]
    fn instance_ids() {
        let id = usb_id(r"USB\VID_2FE3&PID_0006\0123456789abcdef").unwrap();
        assert_eq!((id.vid, id.pid, id.interface), (0x2FE3, 6, None));
        assert_eq!(id.serial.as_deref(), Some(S), "upper case");
        // The interface of a composite device: its id is Windows' own, never a serial.
        let id = usb_id(r"usb\vid_2fe3&pid_0006&mi_02\7&1a2b3c4d&0&0002").unwrap();
        assert_eq!((id.interface, id.serial), (Some(2), None));
        assert_eq!(
            usb_id(r"USB\VID_2FE3&PID_0006&MI_00\0123456789ABCDEF")
                .unwrap()
                .serial,
            None
        );
        // A device without a serial: the id Windows makes up has `&` in it.
        for made_up in [r"5&2f1c&0&4", "&", "", r"A\B"] {
            let id = usb_id(&format!(r"USB\VID_2FE3&PID_0006\{made_up}")).unwrap();
            assert_eq!(id.serial, None, "{made_up}");
        }
        for other in [
            r"USB\ROOT_HUB30\4&1&0&0",
            r"USB\VID_2FE3&PID_0006",
            r"USB\VID_2FE&PID_0006\1",
            r"USB\VID_+FE3&PID_0006\1",
            r"USBSTOR\DISK&VEN_A&PROD_B\1&0",
            r"ACPI\PNP0501\1",
            "",
            "USB\u{e9}",
        ] {
            assert_eq!(usb_id(other), None, "{other}");
        }
    }

    #[test]
    fn a_composite_device_is_named_by_its_parents_serial() {
        let p = companion("COM7", 0, S);
        assert_eq!(
            p.name().as_deref(),
            Some("usb-EmberMesh_EmberMesh_Companion_0123456789ABCDEF-if00")
        );
        assert_eq!(cdc_serial(&p.name().unwrap()), Some(S));
        // A lower-case instance id gives the same name.
        let lower = companion("COM7", 0, &S.to_ascii_lowercase());
        assert_eq!(lower.name(), p.name());
    }

    #[test]
    fn a_device_without_a_serial_gets_no_name() {
        let sys = system(vec![companion("COM7", 0, "5&2f1c&0&4")], vec![]);
        assert!(sys.serial_names().is_empty());
        // The picker sees the device, but its serial is no use.
        let devs = sys.usb_devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].serial, "");
        let scan = scan_with(&devs, &[], Some(&[]));
        assert!(scan.boards.is_empty());
        assert!(scan.other[0].0.contains("not usable"), "{:?}", scan.other);
        // Nor does a drive.
        assert_eq!(uf2(r"E:\", "6&77&0").name(), None);
    }

    #[test]
    fn the_trace_port_is_never_the_one_that_is_touched() {
        // The trace port has the lower COM number and comes first.
        let sys = system(
            vec![companion("COM3", 2, S), companion("COM12", 0, S)],
            vec![],
        );
        let names = sys.serial_names();
        assert!(names[0].ends_with("-if02"), "{names:?}");
        let touch = touch_name(names, S).unwrap();
        assert!(touch.ends_with("-if00"));
        assert_eq!(sys.port(&touch).unwrap().com, "COM12");
    }

    #[test]
    fn two_boards_with_one_serial_are_refused() {
        let sys = system(
            vec![companion("COM7", 0, S), companion("COM8", 0, S)],
            vec![uf2(r"E:\", S), uf2(r"F:\", S)],
        );
        let name = &sys.serial_names()[0];
        let e = sys.port(name).unwrap_err().to_string();
        assert!(e.contains("two devices"), "{e}");
        let e = sys.volume(&sys.disk_names()[0]).unwrap_err().to_string();
        assert!(e.contains("two devices"), "{e}");
        // The picker offers neither, also when the serials differ only in case.
        let mut two = system(vec![companion("COM7", 0, S)], vec![]);
        two.devices.push(node(
            r"USB\VID_2FE3&PID_0007\0123456789abcdef",
            "EmberMesh Repeater",
        ));
        let scan = scan_with(&two.usb_devices(), &two.serial_names(), Some(&[]));
        assert!(scan.boards.is_empty());
        assert!(scan.other[0].0.contains("two devices"), "{:?}", scan.other);
    }

    #[test]
    fn a_com_port_that_two_devices_claim_is_refused() {
        // The other one is another board, or has no by-id name at all.
        for other in [
            companion("COM7", 0, "FEDCBA9876543210"),
            companion("COM7", 0, "5&2f1c&0&4"),
        ] {
            let sys = system(
                vec![companion("COM7", 0, S), other, companion("COM8", 0, "1")],
                vec![],
            );
            let names = sys.serial_names();
            let e = sys.port(&names[0]).unwrap_err().to_string();
            assert!(e.contains("two devices claim COM7"), "{e}");
            assert_eq!(sys.port(names.last().unwrap()).unwrap().com, "COM8");
        }
    }

    #[test]
    fn a_bootloader_has_left_only_when_its_usb_device_is_gone() {
        let v = uf2(r"E:\", S);
        let boot = v.device().unwrap();
        assert_eq!(boot, format!(r"USB\VID_239A&PID_0029\{S}"));
        let ids = |all: &[&str]| Ok(all.iter().map(|s| (*s).to_owned()).collect());
        let hub = r"USB\ROOT_HUB30\4&1&0&0";
        let app = format!(r"USB\VID_2FE3&PID_0006\{S}");
        // The drive letter was ejected: the device is still there.
        assert!(!has_left(&ids(&[hub, boot]), boot));
        assert!(!has_left(&ids(&[&boot.to_ascii_lowercase()]), boot));
        // The query failed.
        assert!(!has_left(&Err(io::Error::other("x")), boot));
        // It is gone, or the firmware runs, with the same serial number.
        assert!(has_left(&ids(&[hub]), boot));
        assert!(has_left(&ids(&[hub, &app]), boot));
    }

    #[test]
    fn the_bootloaders_own_port_is_told_from_the_firmwares() {
        let v = uf2(r"E:\", S);
        let boot = Port {
            com: "COM9".into(),
            nodes: vec![
                node(r"USB\VID_239A&PID_0029&MI_00\7&5&0&0000", ""),
                v.nodes[2].clone(),
            ],
        };
        assert!(boot.is_on(v.device().unwrap()));
        assert!(!companion("COM7", 0, S).is_on(v.device().unwrap()));
    }

    #[test]
    fn the_volume_of_a_file() {
        assert_eq!(
            volume_device(r"\\?\Volume{12-ab}\EMBER.UF2"),
            Some(r"\\?\Volume{12-ab}")
        );
        for other in [r"\\?\Volume{12", r"\\?\E:\{a}", r"E:\EMBER.UF2", ""] {
            assert_eq!(volume_device(other), None, "{other}");
        }
    }

    #[test]
    fn a_uf2_drive_is_found_by_the_serial_of_its_usb_device() {
        let sys = system(
            vec![],
            vec![uf2(r"E:\", S), uf2(r"F:\", "FEDCBA9876543210")],
        );
        let names = sys.disk_names();
        assert_eq!(names[0], "usb-Adafruit_nRF_UF2_0123456789ABCDEF-0:0");
        assert_eq!(drive_serial(&names[0]), Some(S));
        let v = sys.volume(&names[1]).unwrap();
        assert_eq!(v.root, r"F:\");
        assert_eq!(v.serial().as_deref(), Some("FEDCBA9876543210"));
        // Looked up by the volume's own path, never by the letter.
        let e = sys.volume_at(&volume_path(r"E:\")).unwrap();
        assert_eq!(e.serial().as_deref(), Some(S));
        assert!(sys.volume_at(&volume_path(r"G:\")).is_none());
        assert!(sys.volume_at(r"E:\").is_none());
        let scan = scan_with(&sys.usb_devices(), &[], Some(&names));
        assert_eq!(scan.boards.len(), 2);
        assert_eq!(scan.boards[0].mode, Mode::Bootloader);
        // Another USB stick, another unit of the same drive, and a disk that is not on USB.
        let mut stick = uf2(r"E:\", S);
        stick.vendor = "SanDisk".into();
        assert_eq!(drive_serial(&stick.name().unwrap()), None);
        let mut unit = uf2(r"E:\", S);
        unit.nodes[0].instance = r"USBSTOR\DISK&VEN_A&PROD_B&REV_1\7&5&0&0002&1".into();
        assert_eq!(drive_serial(&unit.name().unwrap()), None);
        // A bootloader that is no composite device: its serial is in the disk's id too.
        let mut plain = uf2(r"E:\", S);
        plain.nodes = vec![
            node(
                &format!(r"USBSTOR\DISK&VEN_ADAFRUIT&PROD_NRF_UF2&REV_1.0\{S}&0"),
                "",
            ),
            node(&format!(r"USB\VID_239A&PID_0029\{S}"), "nRF UF2"),
        ];
        assert_eq!(plain.name().as_deref(), Some(names[0].as_str()));
        let mut sata = uf2(r"E:\", S);
        sata.nodes = vec![node(r"SCSI\DISK&VEN_A&PROD_B\4&1&0&0", "")];
        assert_eq!(sata.name(), None);
    }

    #[test]
    fn an_esp32s3_is_found_by_its_mac() {
        let mac = [0x02, 0, 0, 0xAB, 0xCD, 0xEF];
        let sys = system(
            vec![
                jtag("COM10", "02:00:00:ab:cd:ef"),
                jtag("COM4", "02:00:00:AB:CD:E0"),
            ],
            vec![],
        );
        let name = choose_port(&sys.serial_names(), &mac, "the list").unwrap();
        assert_eq!(
            name,
            "usb-Espressif_USB_JTAG_serial_debug_unit_02:00:00:AB:CD:EF-if00"
        );
        assert_eq!(sys.port(&name).unwrap().com, "COM10");
        let twice = system(
            vec![
                jtag("COM10", "02:00:00:AB:CD:EF"),
                jtag("COM11", "02:00:00:AB:CD:EF"),
            ],
            vec![],
        );
        let e = choose_port(&twice.serial_names(), &mac, "the list")
            .unwrap_err()
            .to_string();
        assert!(e.contains("expected exactly the port"), "{e}");
    }

    #[test]
    fn only_a_cp210x_is_taken_as_a_bridge() {
        let sys = system(
            vec![
                cp2102("COM5", "0001"),
                cp2102("COM12", "6&1b&0&3"),
                jtag("COM6", "02:00:00:AB:CD:EF"),
                companion("COM7", 0, S),
                Port {
                    com: "COM1".into(),
                    nodes: vec![node(r"ACPI\PNP0501\1", "")],
                },
            ],
            vec![],
        );
        assert_eq!(
            sys.ports[0].name().as_deref(),
            Some("usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00-port0")
        );
        let (com, id) = sys.bridge("com5").unwrap();
        assert_eq!(com, "COM5");
        assert_eq!(sys.identity("COM5"), Some(id.clone()));
        // The user names the port, so a bridge without a serial is accepted, as on Linux.
        let (com, other) = sys.bridge("COM12").unwrap();
        assert_eq!(com, "COM12");
        assert_ne!(other, id);
        let refused = |p: &str, want: &str| {
            let e = sys.bridge(p).unwrap_err().to_string();
            assert!(e.contains(want), "{p}: {e}");
        };
        refused("COM6", "own USB-Serial-JTAG port");
        refused("COM7", "not the by-id name of a CP210x");
        refused("COM1", "not a CP210x");
        refused("COM9", "is the board plugged in?");
        for bad in [
            r"\\.\COM5",
            "COM05",
            "COM0",
            "COM",
            "COM5:",
            "COM1234",
            "/dev/ttyUSB0",
            "COM+5",
            "",
            "5",
        ] {
            refused(bad, "is not a port name");
        }
    }

    #[test]
    fn another_device_on_the_bridges_port_is_noticed() {
        let (_, id) = system(vec![cp2102("COM5", "0001")], vec![])
            .bridge("COM5")
            .unwrap();
        let now = |p: Vec<Port>| system(p, vec![]).identity("COM5");
        assert_eq!(now(vec![cp2102("COM5", "0001")]), Some(id.clone()));
        assert_ne!(now(vec![cp2102("COM5", "0002")]), Some(id.clone()));
        assert_ne!(now(vec![companion("COM5", 0, S)]), Some(id));
        assert_eq!(now(vec![cp2102("COM6", "0001")]), None);
        assert_eq!(
            now(vec![cp2102("COM5", "0001"), cp2102("COM5", "0001")]),
            None
        );
    }

    #[test]
    fn another_firmware_with_our_vendor_id_is_not_embermesh() {
        let mut p = companion("COM7", 0, S);
        p.nodes[1].product = "ZephCore Node".into();
        let name = p.name().unwrap();
        assert_eq!(name, format!("usb-2fe3_ZephCore_Node_{S}-if00"));
        assert_eq!(cdc_serial(&name), None);
        let sys = system(vec![p], vec![]);
        let scan = scan_with(&sys.usb_devices(), &sys.serial_names(), Some(&[]));
        assert!(scan.boards.is_empty());
        assert!(scan.other[0].0.starts_with("unknown:"), "{:?}", scan.other);
    }

    #[test]
    fn strings_become_name_fields_as_udev_writes_them() {
        assert_eq!(field("  USB  JTAG/serial unit "), "USB_JTAG_serial_unit");
        assert_eq!(field("a:b.c-d#e"), "a:b.c-d#e");
        assert_eq!(field("\u{e9}\u{1b}"), "__");
        // A device that reports no product string is named by its product id.
        let mut p = companion("COM7", 0, S);
        p.nodes[1].product.clear();
        assert_eq!(p.name().unwrap(), format!("usb-2fe3_0006_{S}-if00"));
    }

    #[test]
    fn full_paths_get_the_verbatim_prefix() {
        let v = |s: &str| {
            let wide: Vec<u16> = s.encode_utf16().collect();
            String::from_utf16(&to_verbatim(&wide)).unwrap()
        };
        assert_eq!(v(r"C:\a b\c"), r"\\?\C:\a b\c");
        assert_eq!(v(r"C:\"), r"\\?\C:\");
        assert_eq!(v(r"\\host\share\x"), r"\\?\UNC\host\share\x");
        for same in [
            r"\\?\C:\a",
            r"\\?\UNC\host\share\x",
            r"\\?\Volume{1}\a",
            r"\\.\COM3",
            r"rel\a",
            r"C:rel",
            "",
        ] {
            assert_eq!(v(same), same);
        }
        // A path longer than Windows takes without the prefix.
        let long = format!(r"C:\{}", r"dir\".repeat(100));
        assert_eq!(v(&long), format!(r"\\?\{long}"));
        assert_eq!(strip_verbatim(&v(r"\\host\share\x")), r"\\host\share\x");
    }

    #[test]
    fn verbatim_paths_lose_their_prefix_only_when_that_is_safe() {
        assert_eq!(strip_verbatim(r"\\?\C:\a b\c"), r"C:\a b\c");
        assert_eq!(strip_verbatim(r"\\?\UNC\host\share\x"), r"\\host\share\x");
        for same in [
            r"C:\a",
            r"\\host\share",
            r"\\?\Volume{1}\a",
            r"\\?\C:\a.",
            r"\\?\C:\a \b",
            r"\\?\C:\nul\b",
            r"\\?\C:\com1.txt",
        ] {
            assert_eq!(strip_verbatim(same), same);
        }
        assert_eq!(strip_verbatim(r"\\?\C:\common"), r"C:\common");
        let long = format!(r"\\?\C:\{}", "a\\".repeat(150));
        assert_eq!(strip_verbatim(&long), long);
    }
}
