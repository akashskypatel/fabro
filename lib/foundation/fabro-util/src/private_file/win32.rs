#![allow(
    unsafe_code,
    reason = "Win32 file creation and security descriptors require FFI."
)]
#![expect(clippy::disallowed_methods, reason = "Synchronous private file I/O.")]

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io;
#[expect(
    clippy::disallowed_types,
    reason = "Synchronous private file reads and writes."
)]
use std::io::{Read as _, Write as _};
use std::mem::{offset_of, size_of, size_of_val};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::path::Path;
use std::ptr;

use rand::Rng as _;
use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx, CreateWellKnownSid,
    CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE, INHERITED_ACE,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl, GetTokenInformation,
    InitializeAcl, InitializeSecurityDescriptor, IsValidSid, IsWellKnownSid,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER, TokenUser,
    WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_RENAME_INFO, FILE_SHARE_READ, FileDispositionInfo, FileRenameInfo,
    READ_CONTROL, SetFileInformationByHandle, WRITE_DAC,
};
use windows_sys::Win32::System::SystemServices::{
    ACCESS_ALLOWED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::BOOL;

const SID_WORDS: usize = SECURITY_MAX_SID_SIZE as usize / size_of::<u32>();
// The variable SID starts at SidStart. Both this prefix and the maximum SID size are DWORD aligned.
const ACE_PREFIX: usize = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
type AclBuffer =
    [u32; size_of::<ACL>() / size_of::<u32>() + 2 * (ACE_PREFIX / size_of::<u32>() + SID_WORDS)];

#[repr(C)]
struct TokenUserBuffer {
    user: TOKEN_USER,
    sid_storage: [u32; SID_WORDS],
}

fn with_user_sid<T>(f: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
    let mut handle = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a live pseudo-handle and the out-slot is writable.
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut handle) })?;
    // SAFETY: the successful call gave us ownership of this token handle.
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut user = TokenUserBuffer {
        user: TOKEN_USER::default(),
        sid_storage: [0; SID_WORDS],
    };
    let mut written = 0;
    // SAFETY: the aligned buffer holds a TOKEN_USER and the largest allowed SID.
    // The returned SID borrows from this buffer, which stays in place through f.
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            (&raw mut user).cast(),
            structure_size::<TokenUserBuffer>(),
            &raw mut written,
        )
    })?;
    f(user.user.User.Sid)
}

const CHILD_FLAGS: u32 = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;

fn private_acl(user: PSID, flags: u32) -> io::Result<AclBuffer> {
    let mut system = [0u32; SID_WORDS];
    let mut system_len = SECURITY_MAX_SID_SIZE;
    let system_sid = system.as_mut_ptr().cast();
    let mut buffer = [0; size_of::<AclBuffer>() / size_of::<u32>()];
    let acl = buffer.as_mut_ptr().cast();
    // SAFETY: both output buffers are aligned and sized for the structures being written.
    // AddAccessAllowedAceEx copies the valid SIDs into the initialized ACL.
    unsafe {
        check(CreateWellKnownSid(
            WinLocalSystemSid,
            ptr::null_mut(),
            system_sid,
            &raw mut system_len,
        ))?;
        check(InitializeAcl(
            acl,
            structure_size::<AclBuffer>(),
            ACL_REVISION,
        ))?;
        check(AddAccessAllowedAceEx(
            acl,
            ACL_REVISION,
            flags,
            FILE_ALL_ACCESS,
            user,
        ))?;
        if EqualSid(user, system_sid) == 0 {
            check(AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                flags,
                FILE_ALL_ACCESS,
                system_sid,
            ))?;
        }
    }
    Ok(buffer)
}

struct SecurityDescriptor {
    raw: *mut c_void,
    owner: PSID,
    acl: *mut ACL,
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: GetSecurityInfo allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(self.raw) };
    }
}

fn security_descriptor(file: &File) -> io::Result<SecurityDescriptor> {
    let mut owner = ptr::null_mut();
    let mut acl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: the handle is live and all provided out-slots are writable. The returned
    // owner and ACL are borrowed from the descriptor and remain valid until it is freed.
    check_error(unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            ptr::null_mut(),
            &raw mut acl,
            ptr::null_mut(),
            &raw mut descriptor,
        )
    })?;
    Ok(SecurityDescriptor {
        raw: descriptor,
        owner,
        acl,
    })
}

impl SecurityDescriptor {
    fn owned_by(&self, user: PSID) -> bool {
        // SAFETY: owner is either null or points into the live security descriptor.
        !self.owner.is_null() && unsafe { EqualSid(self.owner, user) } != 0
    }
}

fn private_handle(file: &File, user: PSID) -> io::Result<bool> {
    check_handle_acl(file, user, 0, true)
}

fn check_handle_acl(file: &File, user: PSID, flags: u32, protected: bool) -> io::Result<bool> {
    let descriptor = security_descriptor(file)?;
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: the descriptor is live and out-slots have the requested types.
    check(unsafe {
        GetSecurityDescriptorControl(descriptor.raw, &raw mut control, &raw mut revision)
    })?;
    let acl = descriptor.acl;
    if (protected && control & SE_DACL_PROTECTED == 0) || acl.is_null() || !descriptor.owned_by(user) {
        return Ok(false);
    }

    let mut owner_access = 0;
    // SAFETY: Windows supplied a non-null ACL in the live descriptor. The loop
    // checks the ACE type and SID size before reading the mask and comparing SIDs.
    unsafe {
        for index in 0..u32::from((*acl).AceCount) {
            let mut entry = ptr::null_mut();
            check(GetAce(acl, index, &raw mut entry))?;
            let header = &*entry.cast::<ACE_HEADER>();
            // Fail closed on inherited, conditional, or otherwise unexpected ACE forms.
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
                || u32::from(header.AceFlags) != flags
                || usize::from(header.AceSize) < ACE_PREFIX + 8
            {
                return Ok(false);
            }
            let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
            let sid = (&raw mut (*ace).SidStart).cast::<u8>();
            // The SID header stores the number of trailing DWORD subauthorities in byte 1.
            let sid_len = 8 + 4 * usize::from(*sid.add(1));
            if ACE_PREFIX + sid_len > usize::from(header.AceSize) || IsValidSid(sid.cast()) == 0 {
                return Ok(false);
            }
            if EqualSid(sid.cast(), user) != 0 {
                owner_access |= (*ace).Mask;
            } else if IsWellKnownSid(sid.cast(), WinLocalSystemSid) == 0 {
                return Ok(false);
            }
        }
    }
    let required_access = FILE_GENERIC_READ | FILE_GENERIC_WRITE;
    Ok(owner_access & required_access == required_access)
}

/// Checks that a regular file is owned by the current user and has a protected
/// DACL with explicit user access. Only the user and LocalSystem may have grants.
pub fn is_private(path: &Path) -> io::Result<bool> {
    let file = open_security_handle(path, READ_CONTROL)?;
    with_user_sid(|user| private_handle(&file, user))
}

/// Reads a regular owner-private file. Checks privacy and reads through the
/// same handle so a concurrent atomic replacement cannot substitute another file.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_security_handle(path, FILE_GENERIC_READ)?;
    with_user_sid(|user| require_private(&file, user))?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    Ok(contents)
}

/// Replaces the DACL on an existing file owned by the current user.
/// Use `write_atomic` for new secrets.
pub fn make_private(path: &Path) -> io::Result<()> {
    let file = open_security_handle(path, READ_CONTROL | WRITE_DAC)?;
    restrict_owned_handle(&file, 0)
}

/// Apply inheritable protection only to a dedicated application-owned directory.
/// Never use this for an arbitrary parent of a caller-supplied file.
pub fn protect_private_tree(path: &Path) -> io::Result<()> {
    let dir = OpenOptions::new()
        .access_mode(READ_CONTROL | WRITE_DAC)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a plain directory"));
    }
    restrict_owned_handle(&dir, CHILD_FLAGS)
}

fn restrict_owned_handle(file: &File, flags: u32) -> io::Result<()> {
    with_user_sid(|user| {
        if !security_descriptor(file)?.owned_by(user) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file is not owned by the current user",
            ));
        }
        let acl = private_acl(user, flags)?;
        // SAFETY: file is live and the new ACL buffer stays alive throughout the call.
        check_error(unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                acl.as_ptr().cast(),
                ptr::null(),
            )
        })?;
        if !check_handle_acl(file, user, flags, true)? {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "private ACL verification failed"));
        }
        Ok(())
    })
}

fn open_security_handle(path: &Path, access: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

/// Writes and syncs a new private file, then atomically replaces the destination.
/// The destination's parent directory must already exist.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a file path"))?;
    if name
        .encode_wide()
        .any(|unit| unit == 0 || unit == u16::from(b':'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid file name",
        ));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent)?;
    let destination = parent.join(name);
    let temp_path = parent.join(format!(
        ".fabro-private-{:016x}",
        rand::rng().random::<u64>()
    ));
    with_user_sid(|user| {
        // The new name becomes visible before this handle closes. Permit
        // readers of the published record in that interval, but keep
        // write and delete sharing disabled.
        let mut file = create_private(&temp_path, user, FILE_SHARE_READ)?;
        let result = (|| {
            // Some filesystems can ignore creation ACLs. Check before writing any secrets.
            require_private(&file, user)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            rename(&file, &destination)
        })();
        if result.is_err() {
            let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: file is live and opened with DELETE access; disposition lives through the call.
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const disposition).cast(),
                    structure_size::<FILE_DISPOSITION_INFO>(),
                );
            }
        }
        result
    })
}

fn require_private(file: &File, user: PSID) -> io::Result<()> {
    if private_handle(file, user)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "file lacks a protected owner-private DACL",
        ))
    }
}

fn with_private_attributes<T>(
    user: PSID,
    flags: u32,
    create: impl FnOnce(&SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let mut acl = private_acl(user, flags)?;
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let sd = (&raw mut descriptor).cast();
    let attributes = SECURITY_ATTRIBUTES {
        nLength: structure_size::<SECURITY_ATTRIBUTES>(),
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    // SAFETY: the descriptor, SID and ACL stay live for the synchronous callback.
    unsafe {
        check(InitializeSecurityDescriptor(
            sd,
            SECURITY_DESCRIPTOR_REVISION,
        ))?;
        check(SetSecurityDescriptorOwner(sd, user, 0))?;
        check(SetSecurityDescriptorDacl(sd, 1, acl.as_mut_ptr().cast(), 0))?;
        check(SetSecurityDescriptorControl(
            sd,
            SE_DACL_PROTECTED,
            SE_DACL_PROTECTED,
        ))?;
    }
    create(&attributes)
}

/// Create a new credential directory with a protected DACL from its first instant.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    create_dir_with_acl(path, 0)
}

/// Create a directory whose children inherit access only for this user and SYSTEM.
/// SQLite creates journal and shared-memory files without a caller-supplied DACL.
pub fn create_private_tree(path: &Path) -> io::Result<()> {
    create_dir_with_acl(path, CHILD_FLAGS)
}

fn create_dir_with_acl(path: &Path, flags: u32) -> io::Result<()> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in directory path"));
    }
    wide.push(0);
    with_user_sid(|user| {
        with_private_attributes(user, flags, |attributes| {
            // SAFETY: the path is NUL-terminated and the descriptor is live.
            check(unsafe { CreateDirectoryW(wide.as_ptr(), attributes) })
        })
    })?;
    if !directory_has_acl(path, flags)? {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "directory is not private"));
    }
    Ok(())
}

/// Verify the owner and protected DACL without following a directory reparse point.
pub fn is_private_dir(path: &Path) -> io::Result<bool> {
    directory_has_acl(path, 0)
}

/// Check a protected directory with inheritable owner and SYSTEM entries.
pub fn is_private_tree(path: &Path) -> io::Result<bool> {
    directory_has_acl(path, CHILD_FLAGS)
}

/// Check a regular file created by SQLite inside a private tree. This is
/// deliberately separate from the protected-file check for credentials.
pub fn is_private_child(path: &Path) -> io::Result<bool> {
    let file = open_security_handle(path, READ_CONTROL)?;
    with_user_sid(|user| check_handle_acl(&file, user, INHERITED_ACE, false))
}

fn directory_has_acl(path: &Path, flags: u32) -> io::Result<bool> {
    let dir = OpenOptions::new()
        .access_mode(READ_CONTROL)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(false);
    }
    with_user_sid(|user| check_handle_acl(&dir, user, flags, true))
}

/// Create an empty protected file without replacing an existing database.
pub fn create_private_file(path: &Path) -> io::Result<()> {
    if path.as_os_str().encode_wide().any(|c| c == 0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in file path"));
    }
    with_user_sid(|user| {
        let file = create_private(path, user, 0)?;
        require_private(&file, user)
    })
}

fn create_private(path: &Path, user: PSID, share: u32) -> io::Result<File> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: the path is NUL-terminated and the descriptor stays live. On
    // success the newly created handle is transferred to File exactly once.
    with_private_attributes(user, 0, |attributes| unsafe {
        let handle = CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE | READ_CONTROL | DELETE,
            share,
            attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(handle))
    })
}

fn rename(file: &File, destination: &Path) -> io::Result<()> {
    let name: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let bytes = size_of_val(name.as_slice());
    let size_bytes = size_of::<FILE_RENAME_INFO>() + bytes;
    let invalid_length = |error| io::Error::new(io::ErrorKind::InvalidInput, error);
    let filename_len = u32::try_from(bytes - size_of::<u16>()).map_err(invalid_length)?;
    let size = u32::try_from(size_bytes).map_err(invalid_length)?;
    let mut storage = vec![0usize; size_bytes.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: storage is pointer-aligned and large enough for the fixed fields
    // and the trailing, NUL-terminated filename. The handle grants DELETE access.
    // Renaming by handle keeps the identity of the verified temp file fixed.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = true;
        (*info).FileNameLength = filename_len;
        ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast(),
            name.len(),
        );
        check(SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            size,
        ))
    }
}

fn check(result: BOOL) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn check_error(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code.cast_signed()))
    }
}

fn structure_size<T>() -> u32 {
    u32::try_from(size_of::<T>()).expect("Win32 ABI structures fit in a DWORD")
}

#[cfg(test)]
#[test]
fn published_record_is_readable_before_the_writer_closes() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let destination = root.join("server.json");
    with_user_sid(|user| {
        let mut writer = create_private(&root.join("staging"), user, FILE_SHARE_READ)?;
        require_private(&writer, user)?;
        writer.write_all(b"complete record")?;
        writer.sync_all()?;
        rename(&writer, &destination)?;
        assert_eq!(fs::read(&destination)?, b"complete record");
        assert_eq!(read(&destination)?, b"complete record");
        assert!(OpenOptions::new().write(true).open(&destination).is_err());
        assert!(fs::remove_file(&destination).is_err());
        drop(writer);
        fs::remove_file(&destination)
    })
}
