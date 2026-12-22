//! What is plugged in, from the configuration manager (`cfgmgr32`) and the storage driver. Needs
//! no administrator rights, and opens no serial port.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_GETIDLIST_FILTER_CLASS,
    CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_DevNode_PropertyW,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW, CM_Get_Device_IDW,
    CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW, CM_Get_Parent,
    CM_Locate_DevNodeW, CM_Open_DevNode_Key, CM_REGISTRY_HARDWARE, CR_BUFFER_SMALL, CR_SUCCESS,
    RegDisposition_OpenExisting,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetDriveTypeW, GetFileInformationByHandle,
    GetFinalPathNameByHandleW, GetLogicalDrives, GetVolumeInformationW,
    GetVolumeNameForVolumeMountPointW, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetThreadErrorMode};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    GUID_DEVINTERFACE_DISK, IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY,
    PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR, STORAGE_DEVICE_NUMBER,
    STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
};
use windows_sys::Win32::System::Registry::{
    HKEY, KEY_QUERY_VALUE, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOVABLE;

use super::super::names::{Node, Port, System, Volume, com_name, volume_device};

/// The device class "Ports (COM & LPT)" (`GUID_DEVCLASS_PORTS`).
const PORTS_CLASS: &str = "{4d36e978-e325-11ce-bfc1-08002be10318}";
/// The longest instance id, with its end (`MAX_DEVICE_ID_LEN`).
const MAX_ID: usize = 200;
/// How many parents of a port or disk are looked at. A USB device is at most two above it (an
/// interface of a composite device, a driver's own bus).
const MAX_DEPTH: usize = 4;

/// `s` as Windows takes it.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The text before the first NUL.
fn text(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// The strings of a list that is separated by NULs.
fn list(buf: &[u16]) -> Vec<String> {
    buf.split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Reads a list whose length is asked for first. It can grow in between (a board is plugged in):
/// then it is read again.
///
/// # Errors
///
/// The configuration manager does not answer. That is not an empty list.
fn read_list(
    size: impl Fn(&mut u32) -> u32,
    read: impl Fn(&mut [u16]) -> u32,
) -> io::Result<Vec<String>> {
    let failed = |code: u32| {
        io::Error::other(format!(
            "Windows cannot list the devices (CONFIGRET {code})"
        ))
    };
    for _ in 0..5 {
        let mut len = 0u32;
        match size(&mut len) {
            CR_SUCCESS => {}
            code => return Err(failed(code)),
        }
        let mut buf = vec![0u16; len as usize + 1];
        match read(&mut buf) {
            CR_SUCCESS => return Ok(list(&buf)),
            CR_BUFFER_SMALL => {}
            code => return Err(failed(code)),
        }
    }
    Err(failed(CR_BUFFER_SMALL))
}

/// The instance ids of the present devices of one class or enumerator (`kind` says which).
fn device_ids(filter: &str, kind: u32) -> io::Result<Vec<String>> {
    let filter = wide(filter);
    let flags = kind | CM_GETIDLIST_FILTER_PRESENT;
    read_list(
        // SAFETY: `filter` is NUL-terminated and `len` is a valid place for the length.
        |len| unsafe { CM_Get_Device_ID_List_SizeW(len, filter.as_ptr(), flags) },
        // SAFETY: `filter` is NUL-terminated, and `buf` is writable for the length given.
        |buf| unsafe {
            CM_Get_Device_ID_ListW(filter.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, flags)
        },
    )
}

/// The instance ids of the USB devices that are present.
///
/// # Errors
///
/// The query fails, which says nothing about any device.
pub fn usb_ids() -> io::Result<Vec<String>> {
    device_ids("USB", CM_GETIDLIST_FILTER_ENUMERATOR)
}

/// The device node of an instance id, if the device is present.
fn locate(id: &str) -> Option<u32> {
    let id = wide(id);
    let mut dev = 0u32;
    // SAFETY: `id` is NUL-terminated and `dev` is a valid place for the node; flag 0 finds only
    // present devices.
    let r = unsafe { CM_Locate_DevNodeW(&mut dev, id.as_ptr(), 0) };
    (r == CR_SUCCESS).then_some(dev)
}

fn node(dev: u32) -> Option<Node> {
    let mut id = [0u16; MAX_ID + 1];
    // SAFETY: `id` is writable for the length given.
    let r = unsafe { CM_Get_Device_IDW(dev, id.as_mut_ptr(), id.len() as u32, 0) };
    (r == CR_SUCCESS).then(|| Node {
        instance: text(&id),
        product: product(dev),
    })
}

/// The USB product string the device reports; empty if there is none.
fn product(dev: u32) -> String {
    let mut buf = [0u16; 512];
    let mut kind = 0;
    let mut bytes = size_of_val(&buf) as u32;
    // SAFETY: the key is a constant, `kind` and `bytes` are valid places, and `buf` is writable
    // for `bytes` bytes.
    let r = unsafe {
        CM_Get_DevNode_PropertyW(
            dev,
            &DEVPKEY_Device_BusReportedDeviceDesc,
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut bytes,
            0,
        )
    };
    if r == CR_SUCCESS && kind == DEVPROP_TYPE_STRING {
        text(&buf)
    } else {
        String::new()
    }
}

/// The node of `dev`, then its parents, nearest first.
fn chain(dev: u32) -> Vec<Node> {
    let mut dev = Some(dev);
    let mut nodes = Vec::new();
    while let Some(d) = dev.filter(|_| nodes.len() < MAX_DEPTH) {
        let Some(n) = node(d) else { break };
        nodes.push(n);
        let mut parent = 0u32;
        // SAFETY: `parent` is a valid place for the node.
        let r = unsafe { CM_Get_Parent(&mut parent, d, 0) };
        dev = (r == CR_SUCCESS).then_some(parent);
    }
    nodes
}

/// The `COMn` of a port device: the value `PortName` of its hardware key.
fn port_name(dev: u32) -> Option<String> {
    let mut key: HKEY = null_mut();
    // SAFETY: `key` is a valid place for the handle, which is closed below.
    let r = unsafe {
        CM_Open_DevNode_Key(
            dev,
            KEY_QUERY_VALUE,
            0,
            RegDisposition_OpenExisting,
            &mut key,
            CM_REGISTRY_HARDWARE,
        )
    };
    if r != CR_SUCCESS {
        return None;
    }
    let value = wide("PortName");
    let mut buf = [0u16; 64];
    let mut bytes = size_of_val(&buf) as u32;
    // SAFETY: `key` is open, `value` is NUL-terminated, and `buf` is writable for `bytes` bytes.
    let r = unsafe {
        RegGetValueW(
            key,
            null(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    // SAFETY: `key` was opened above and is not used again.
    unsafe { RegCloseKey(key) };
    if r != 0 {
        return None;
    }
    // Not an LPT port.
    com_name(&text(&buf))
}

/// The serial ports that are present.
pub fn ports() -> System {
    let ports = device_ids(PORTS_CLASS, CM_GETIDLIST_FILTER_CLASS)
        .unwrap_or_default()
        .iter()
        .filter_map(|id| locate(id))
        .filter_map(|dev| {
            Some(Port {
                com: port_name(dev)?,
                nodes: chain(dev),
            })
        })
        .collect();
    System {
        ports,
        ..System::default()
    }
}

/// The USB devices that are present.
pub fn usb() -> System {
    let devices = usb_ids()
        .unwrap_or_default()
        .iter()
        .filter_map(|id| locate(id).and_then(node))
        .collect();
    System {
        devices,
        ..System::default()
    }
}

/// Opens a disk or volume by its device path, only to ask its driver about it: with no access
/// asked for, no administrator rights are needed and no medium is read.
fn open_device(path: &str) -> io::Result<File> {
    OpenOptions::new().access_mode(0).open(path)
}

/// Sends the control code `code` with the input `input` to `f`; returns how many bytes of `out`
/// were filled.
fn control<I, O>(f: &File, code: u32, input: Option<&I>, out: &mut [O]) -> Option<usize> {
    let mut got = 0u32;
    let (in_ptr, in_len) = input.map_or((null(), 0), |i| {
        ((&raw const *i).cast::<c_void>(), size_of::<I>() as u32)
    });
    // SAFETY: `f` is open; the input pointer is null or valid for `in_len` bytes; `out` is
    // writable for its size; the handle is not overlapped, so the call ends before it returns.
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            code,
            in_ptr,
            in_len,
            out.as_mut_ptr().cast(),
            size_of_val(out) as u32,
            &mut got,
            null_mut(),
        )
    };
    (ok != 0).then_some(got as usize)
}

/// The number that ties a volume to its disk: the device type and number.
fn device_number(f: &File) -> Option<(u32, u32)> {
    let mut n = [STORAGE_DEVICE_NUMBER::default()];
    let got = control::<(), _>(f, IOCTL_STORAGE_GET_DEVICE_NUMBER, None, &mut n)?;
    (got >= size_of::<STORAGE_DEVICE_NUMBER>()).then_some((n[0].DeviceType, n[0].DeviceNumber))
}

/// The vendor and product strings of a disk's inquiry data.
fn inquiry(f: &File) -> Option<(String, String)> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut buf = [0u8; 1024];
    let got = control(f, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query), &mut buf)?;
    let data = buf.get(..got)?;
    // The descriptor gives the offsets of the strings from its start; 0 means there is none.
    let string = |field: usize| -> Option<String> {
        let at = u32::from_le_bytes(data.get(field..field + 4)?.try_into().ok()?) as usize;
        let s = data.get(at..).filter(|_| at != 0)?;
        let end = s.iter().position(|b| *b == 0).unwrap_or(s.len());
        Some(String::from_utf8_lossy(&s[..end]).trim().to_owned())
    };
    Some((
        string(std::mem::offset_of!(
            STORAGE_DEVICE_DESCRIPTOR,
            VendorIdOffset
        ))?,
        string(std::mem::offset_of!(
            STORAGE_DEVICE_DESCRIPTOR,
            ProductIdOffset
        ))?,
    ))
}

/// The device path of a disk, from its instance id.
fn disk_path(id: &str) -> Option<String> {
    let id = wide(id);
    let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    read_list(
        // SAFETY: the GUID is a constant, `id` is NUL-terminated, `len` is a valid place.
        |len| unsafe {
            CM_Get_Device_Interface_List_SizeW(len, &GUID_DEVINTERFACE_DISK, id.as_ptr(), flags)
        },
        // SAFETY: as above, and `buf` is writable for the length given.
        |buf| unsafe {
            CM_Get_Device_Interface_ListW(
                &GUID_DEVINTERFACE_DISK,
                id.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                flags,
            )
        },
    )
    .ok()?
    .into_iter()
    .next()
}

/// The path of the volume at the drive root `root` (`E:\`) now: `\\?\Volume{<guid>}\`.
pub fn volume_path(root: &str) -> Option<String> {
    let root = wide(root);
    // The path has 49 characters.
    let mut buf = [0u16; 64];
    // SAFETY: `root` is NUL-terminated and `buf` is writable for the length given.
    let ok = unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
    };
    (ok != 0).then(|| text(&buf))
}

/// The mounted volumes on removable USB disks. One that cannot be asked about is left out, so a
/// volume that is missing here does not prove that its device has gone: see [`usb_ids`].
pub fn volumes() -> System {
    // Every disk on USB, with its number.
    let disks: Vec<(String, File, (u32, u32))> =
        device_ids("USBSTOR", CM_GETIDLIST_FILTER_ENUMERATOR)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| {
                let f = open_device(&disk_path(&id)?).ok()?;
                let n = device_number(&f)?;
                Some((id, f, n))
            })
            .collect();
    if disks.is_empty() {
        return System::default();
    }
    // SAFETY: no arguments.
    let letters = unsafe { GetLogicalDrives() };
    let volumes = ('A'..='Z')
        .enumerate()
        .filter(|(i, _)| letters & (1 << i) != 0)
        .filter_map(|(_, letter)| {
            let root = format!(r"{letter}:\");
            let wide_root = wide(&root);
            // SAFETY: `wide_root` is NUL-terminated.
            if unsafe { GetDriveTypeW(wide_root.as_ptr()) } != DRIVE_REMOVABLE {
                return None;
            }
            // The letter is read once. The volume it led to is what is matched with its disk here,
            // and what is used from then on, wherever the letter goes.
            let path = volume_path(&root)?;
            let number = device_number(&open_device(volume_device(&path)?).ok()?)?;
            let (id, disk, _) = disks.iter().find(|(_, _, n)| *n == number)?;
            let (vendor, product) = inquiry(disk)?;
            Some(Volume {
                root,
                path,
                nodes: chain(locate(id)?),
                vendor,
                product,
            })
        })
        .collect();
    System {
        volumes,
        ..System::default()
    }
}

/// Whether the open file `f` is on the same disk as the volume `volume` (`\\?\Volume{<guid>}\`).
///
/// # Errors
///
/// Windows does not say which disk one of them is on.
pub fn on_same_disk(f: &File, volume: &str) -> io::Result<bool> {
    let mut buf = [0u16; 1024];
    // SAFETY: `f` is open and `buf` is writable for the length given.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            f.as_raw_handle(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            VOLUME_NAME_GUID,
        )
    };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let path = text(&buf);
    let number = |device: &str| {
        device_number(&open_device(device)?)
            .ok_or_else(|| io::Error::other(format!("no disk number for {device}")))
    };
    let of_file = volume_device(&path)
        .ok_or_else(|| io::Error::other("the file is on no volume that Windows names"))?;
    let wanted = volume_device(volume).ok_or_else(|| io::Error::other("not a volume path"))?;
    Ok(number(of_file)? == number(wanted)?)
}

/// The name of the file system of the drive or volume with the root `root`.
pub fn file_system(root: &str) -> io::Result<String> {
    let root = wide(root);
    let mut name = [0u16; 64];
    let mut old = 0;
    // SAFETY: `old` is a valid place. The mode stops a window that asks for a disk; it is put back
    // below.
    let changed = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut old) };
    // SAFETY: `root` is NUL-terminated, the places not wanted are null, and `name` is writable for
    // the length given.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    let r = if ok != 0 {
        Ok(text(&name))
    } else {
        Err(io::Error::last_os_error())
    };
    if changed != 0 {
        // SAFETY: `old` is the mode the thread had; the place for the previous one may be null.
        unsafe { SetThreadErrorMode(old, null_mut()) };
    }
    r
}

/// What tells a file from every other on this machine: its volume's serial number and its index.
pub fn file_id(f: &File) -> io::Result<(u32, u64)> {
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `f` is open and `i` is a valid place for the answer.
    if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        i.dwVolumeSerialNumber,
        u64::from(i.nFileIndexHigh) << 32 | u64::from(i.nFileIndexLow),
    ))
}
