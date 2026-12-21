//! Who may open a file. Backups hold private keys: a private directory has an access list of its
//! own with the current user and the system in it and nobody else, protected from what its parent
//! would add, and what is made inside inherits it.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GENERIC_ALL, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation, INHERIT_ONLY_ACE,
    IsWellKnownSid, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA,
    GetVolumeInformationByHandleW, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::{
    ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, FILE_PERSISTENT_ACLS,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::super::names::to_verbatim;
use super::device::wide;

/// Any of these rights lets its holder change what a file says.
const CHANGE: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `path` as Windows takes it: absolute and with the `\\?\` prefix, without which a long path is
/// refused.
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let full: Vec<u16> = std::path::absolute(path)?
        .as_os_str()
        .encode_wide()
        .collect();
    if full.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a NUL in the path",
        ));
    }
    Ok(to_verbatim(&full).into_iter().chain([0]).collect())
}

/// Memory that Windows allocated with `LocalAlloc`; freed when dropped.
struct Local(*mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a call that says to free it with `LocalFree`, once.
        unsafe { LocalFree(self.0) };
    }
}

/// The user this process runs as. The buffer holds a `TOKEN_USER` and the SID it points to.
struct User(Vec<u64>);

impl User {
    fn current() -> io::Result<User> {
        let mut token = null_mut();
        // SAFETY: the process handle is a constant and `token` is a valid place.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        // SAFETY: `token` was just opened and nothing else owns it.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        // A SID has at most 68 bytes. `u64` gives the alignment `TOKEN_USER` needs.
        let mut buf = vec![0u64; 32];
        let mut len = 0u32;
        // SAFETY: `token` is open and `buf` is writable for the size given.
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf[..]) as u32,
                &mut len,
            )
        })?;
        Ok(User(buf))
    }

    fn sid(&self) -> PSID {
        // SAFETY: `current` filled the aligned buffer with a `TOKEN_USER`. Its SID is in the same
        // heap buffer, which is not changed or moved while `self` lives.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// The SID as text, `S-1-5-...`.
    fn text(&self) -> io::Result<String> {
        let mut s = null_mut();
        // SAFETY: the SID is valid and `s` is a valid place.
        check(unsafe { ConvertSidToStringSidW(self.sid(), &mut s) })?;
        let _free = Local(s.cast());
        // SAFETY: `s` is a NUL-terminated string until it is freed at the end of this function.
        Ok(unsafe {
            let len = (0..).take_while(|i| *s.add(*i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(s, len))
        })
    }

    /// Whether `sid` is this user, the system or the administrators, who can open every file
    /// anyway.
    ///
    /// # Safety
    ///
    /// `sid` must be a valid SID.
    unsafe fn trusts(&self, sid: PSID) -> bool {
        // SAFETY: both SIDs are valid.
        unsafe {
            EqualSid(sid, self.sid()) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        }
    }
}

/// A security descriptor, with everything it points to.
struct Descriptor(Local);

impl Descriptor {
    fn parse(sddl: &str) -> io::Result<Descriptor> {
        let text = wide(sddl);
        let mut d: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `text` is NUL-terminated and `d` is a valid place; the size is not asked for.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut d,
                null_mut(),
            )
        })?;
        Ok(Descriptor(Local(d)))
    }

    /// Full access for the current user and the system, nobody else, nothing from the parent; in
    /// a directory also for everything made in it.
    fn private(dir: bool) -> io::Result<Descriptor> {
        let user = User::current()?.text()?;
        let inherit = if dir { "OICI" } else { "" };
        Descriptor::parse(&format!(
            "D:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;{user})"
        ))
    }

    /// The owner and access list of an open file or directory.
    fn of(f: &File) -> io::Result<(Descriptor, PSID)> {
        let (mut owner, mut d): (PSID, PSECURITY_DESCRIPTOR) = (null_mut(), null_mut());
        // SAFETY: `f` is open with the right to read its descriptor, and the places are valid or
        // null. The owner points into `d`.
        let e = unsafe {
            GetSecurityInfo(
                f.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut d,
            )
        };
        if e != 0 {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
        Ok((Descriptor(Local(d)), owner))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }

    /// The access list; null if there is none, which means everyone has every right.
    fn dacl(&self) -> io::Result<*mut ACL> {
        let (mut present, mut defaulted, mut acl) = (0, 0, null_mut());
        // SAFETY: the descriptor is valid and the places are too.
        check(unsafe {
            GetSecurityDescriptorDacl(self.0.0, &mut present, &mut acl, &mut defaulted)
        })?;
        Ok(if present != 0 { acl } else { null_mut() })
    }

    /// Whether the parent directory's rights are kept out.
    fn protected(&self) -> io::Result<bool> {
        let (mut control, mut revision) = (0, 0);
        // SAFETY: the descriptor is valid and the places are too.
        check(unsafe { GetSecurityDescriptorControl(self.0.0, &mut control, &mut revision) })?;
        Ok(control & SE_DACL_PROTECTED != 0)
    }

    /// The entries of the access list, as pointers into `self`; `None` without a list.
    fn entries(&self) -> io::Result<Option<Vec<*const ACE_HEADER>>> {
        let acl = self.dacl()?;
        if acl.is_null() {
            return Ok(None);
        }
        // SAFETY: a non-null list of a valid descriptor is a valid `ACL`.
        let count = unsafe { (*acl).AceCount };
        (0..u32::from(count))
            .map(|i| {
                let mut ace = null_mut();
                // SAFETY: the list is valid, `i` is below its count, `ace` is a valid place.
                check(unsafe { GetAce(acl, i, &mut ace) })?;
                Ok(ace.cast_const().cast::<ACE_HEADER>())
            })
            .collect::<io::Result<_>>()
            .map(Some)
    }

    /// The bytes of each entry of the access list.
    fn entry_bytes(&self) -> io::Result<Option<Vec<&[u8]>>> {
        Ok(self.entries()?.map(|all| {
            all.into_iter()
                .map(|ace| {
                    // SAFETY: an entry is `AceSize` bytes from its header on, inside the list,
                    // which lives as long as `self`.
                    unsafe { std::slice::from_raw_parts(ace.cast(), (*ace).AceSize.into()) }
                })
                .collect()
        }))
    }
}

/// Whether the volume of `f` keeps access lists (NTFS does, FAT does not).
fn keeps_rights(f: &File) -> io::Result<bool> {
    let mut flags = 0u32;
    // SAFETY: `f` is open, `flags` is a valid place, and the places not wanted are null.
    check(unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    })?;
    Ok(flags & FILE_PERSISTENT_ACLS != 0)
}

/// Who can reach an open file or directory.
struct Rights {
    /// The owner is the user, the system or the administrators.
    trusted_owner: bool,
    /// The access list is exactly the private one.
    private_list: bool,
}

impl Rights {
    fn of(f: &File, dir: bool) -> io::Result<Rights> {
        let want = Descriptor::private(dir)?;
        let user = User::current()?;
        let (got, owner) = Descriptor::of(f)?;
        Ok(Rights {
            // SAFETY: the owner is a valid SID inside `got`, or null, which is refused first.
            trusted_owner: !owner.is_null() && unsafe { user.trusts(owner) },
            private_list: keeps_rights(f)?
                && got.protected()?
                && got.entry_bytes()? == want.entry_bytes()?,
        })
    }

    /// Whether a directory with these rights is private already. The owner counts first: it can
    /// change the access list at any time, so a private list of another user's directory is worth
    /// nothing.
    ///
    /// # Errors
    ///
    /// The owner is not trusted, whatever the list says.
    fn dir_is_private(&self) -> io::Result<bool> {
        if !self.trusted_owner {
            return Err(io::Error::other("the directory belongs to another user"));
        }
        Ok(self.private_list)
    }
}

/// Checks that `f` is private now; a directory must have a trusted owner too.
fn verify(f: &File, dir: bool) -> io::Result<()> {
    let rights = Rights::of(f, dir)?;
    let private = if dir {
        rights.dir_is_private()?
    } else {
        rights.private_list
    };
    if private {
        return Ok(());
    }
    Err(io::Error::other(
        "cannot keep other users out here (backups hold private keys): use a directory on an NTFS \
         drive",
    ))
}

/// Opens the directory `path` itself, not what a junction or symlink there leads to, only to ask
/// about it.
pub fn open_dir(path: &Path) -> io::Result<File> {
    open_dir_with(
        path,
        READ_CONTROL,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

/// Opens the directory `path` itself, with the right `more` too, so that it cannot be renamed or
/// removed while the handle is open. Windows also refuses to rename a directory above one that is
/// open. The right to list it is asked for because the sharing mode of a handle that can only read
/// attributes or the access list does not count.
fn hold_dir(path: &Path, more: u32) -> io::Result<File> {
    open_dir_with(
        path,
        READ_CONTROL | FILE_LIST_DIRECTORY | more,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    )
}

fn open_dir_with(path: &Path, access: u32, share: u32) -> io::Result<File> {
    let f = OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    // Neither a symlink nor a junction counts as a directory here; one that OneDrive keeps, which
    // is a reparse point of another kind, does.
    if !f.metadata()?.is_dir() {
        return Err(io::Error::other("is not a plain directory"));
    }
    Ok(f)
}

/// Creates the private directory `path`, and removes it again if it did not become private. The
/// handle returned is the one its rights were checked on; it holds the directory ([`hold_dir`]).
pub fn create_dir(path: &Path) -> io::Result<File> {
    let name = wide_path(path)?;
    let d = Descriptor::private(true)?;
    let attributes = d.attributes();
    // SAFETY: `name` is NUL-terminated; the attributes and the descriptor live through the call.
    check(unsafe { CreateDirectoryW(name.as_ptr(), &attributes) })?;
    // The handle is closed by the time the directory is removed.
    let r = hold_dir(path, 0).and_then(|f| verify(&f, true).map(|()| f));
    if r.is_err() {
        let _ = fs::remove_dir(path);
    }
    r
}

/// Makes the existing directory `path` private. Its owner can always change its rights, so it
/// must be the user (or the system or the administrators). The handle returned is the one its rights
/// were checked on; it holds the directory ([`hold_dir`]).
pub fn protect_dir(path: &Path) -> io::Result<File> {
    let f = hold_dir(path, WRITE_DAC)?;
    if Rights::of(&f, true)?.dir_is_private()? {
        return Ok(f);
    }
    let want = Descriptor::private(true)?;
    // SAFETY: `f` is open with the right to change the list, which lives in `want`.
    let e = unsafe {
        SetSecurityInfo(
            f.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            want.dacl()?,
            null(),
        )
    };
    if e != 0 {
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    verify(&f, true)?;
    Ok(f)
}

fn create_with(path: &Path, d: &Descriptor) -> io::Result<File> {
    let name = wide_path(path)?;
    let attributes = d.attributes();
    // SAFETY: `name` is NUL-terminated; the attributes and the descriptor live through the call;
    // a null template is allowed.
    let h = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE | READ_CONTROL,
            // Shared, or the cleanup after Ctrl-C could not delete a half-written file.
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just opened and nothing else owns it.
    Ok(unsafe { File::from_raw_handle(h) })
}

/// Creates the new private file `path` for writing. With `strict` it is removed again, empty, if
/// it did not become private.
pub fn create_file(path: &Path, strict: bool) -> io::Result<File> {
    let f = create_with(path, &Descriptor::private(false)?)?;
    if strict && let Err(e) = verify(&f, false) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(f)
}

/// Whether nobody but the user, the system and the administrators can change the file `f` (open
/// for reading): none of them is missing from its access list's grants, and they own it. An entry
/// of a kind that is not understood counts as someone else's.
pub fn only_user_can_write(f: &File) -> io::Result<bool> {
    let user = User::current()?;
    let (d, owner) = Descriptor::of(f)?;
    // SAFETY: the owner is a valid SID inside `d`, or null, which is refused first.
    if owner.is_null() || !unsafe { user.trusts(owner) } {
        return Ok(false);
    }
    let Some(entries) = d.entries()? else {
        return Ok(false);
    };
    Ok(entries.into_iter().all(|ace| {
        // SAFETY: `ace` points to an entry inside `d`.
        let header = unsafe { *ace };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
        {
            return true;
        }
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
            return false;
        }
        let allowed: *const ACCESS_ALLOWED_ACE = ace.cast();
        // SAFETY: the type says that the entry is an `ACCESS_ALLOWED_ACE`, whose SID begins at
        // `SidStart`.
        unsafe {
            (*allowed).Mask & CHANGE == 0
                || user.trusts((&raw const (*allowed).SidStart).cast_mut().cast())
        }
    }))
}

/// For the tests: whether the access list of `path` is the private one.
#[cfg(test)]
pub fn is_private(path: &Path) -> io::Result<bool> {
    let dir = path.is_dir();
    let f = if dir {
        open_dir(path)?
    } else {
        File::open(path)?
    };
    Ok(Rights::of(&f, dir)?.private_list)
}

/// For the tests: a new file that everyone may change.
#[cfg(test)]
pub fn create_open_to_everyone(path: &Path) -> io::Result<()> {
    create_with(path, &Descriptor::parse("D:P(A;;FA;;;WD)")?).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_of_another_user_is_refused_whatever_its_list_says() {
        let judge = |trusted_owner, private_list| {
            Rights {
                trusted_owner,
                private_list,
            }
            .dir_is_private()
        };
        for private_list in [true, false] {
            let e = judge(false, private_list).unwrap_err().to_string();
            assert!(e.contains("another user"), "{private_list}: {e}");
        }
        assert!(judge(true, true).unwrap());
        assert!(!judge(true, false).unwrap(), "its list must be set");
    }

    #[test]
    fn raw_calls_get_full_verbatim_paths() {
        let w = |p: &str| {
            let w = wide_path(Path::new(p)).unwrap();
            assert_eq!(w.last(), Some(&0));
            String::from_utf16(&w[..w.len() - 1]).unwrap()
        };
        assert_eq!(w(r"C:/a/../b"), r"\\?\C:\b");
        assert_eq!(w(r"\\host\share\b"), r"\\?\UNC\host\share\b");
        assert_eq!(w(r"\\?\C:\b"), r"\\?\C:\b");
        assert!(w("rel").starts_with(r"\\?\") && w("rel").ends_with(r"\rel"));
        assert!(wide_path(Path::new("a\0b")).is_err());
    }

    #[test]
    fn a_directory_made_here_has_a_trusted_owner() {
        let d = std::env::temp_dir().join(format!("xtask-owner-{}", std::process::id()));
        let _ = fs::remove_dir(&d);
        fs::create_dir(&d).unwrap();
        let f = open_dir(&d).unwrap();
        assert!(Rights::of(&f, true).unwrap().trusted_owner);
        drop(f);
        fs::remove_dir(&d).unwrap();
    }
}
