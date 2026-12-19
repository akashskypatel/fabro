#![cfg(windows)]
#![allow(unsafe_code, reason = "Reads a file's DACL through the Win32 security API.")]
//! Narrow DACL inspection backing the credential-store guarantee on Windows.
//!
//! The Unix form of that guarantee is a file mode: the staged store is `0o600`,
//! so no principal other than its owner can read it. Windows has no file mode;
//! the equivalent guarantee is a property of the file's discretionary ACL. This
//! module reads that ACL and reports the ways it can fall short, so the test
//! asserts the same *guarantee* on both platforms and only the *mechanism*
//! differs.
//!
//! Test-only: declared `#[cfg(all(test, windows))]` in `lib.rs`, so it never
//! links into a normal build. It is a measurement instrument, not a production
//! helper; if a production path needs to *set* a DACL, that is a separate
//! mechanism and gets its own module.
//!
//! # Safety
//!
//! The invariants every unsafe block here relies on:
//!
//! 1. **Buffers we pass in are ours and outlive the call.** The path is
//!    converted to a NUL-UTF16 array held in a local `Vec<u16>`; well-known SID
//!    buffers are local `Vec<u8>`s kept alive for the whole scan. Out-parameters
//!    are passed as `&raw mut` so no reference to a raw-pointer slot is ever
//!    formed.
//! 2. **Windows-owned memory is freed exactly once, with the right allocator.**
//!    The security descriptor from `GetNamedSecurityInfoW` is released with
//!    `LocalFree`; the DACL and owner SID borrowed out of it are never freed
//!    separately. The string from `ConvertSidToStringSidW` is also `LocalFree`d.
//! 3. **ACE layout is read at the offsets the ACE type tag implies.** An ACE's
//!    SID is not at a fixed distance from the header for every ACE type, so the
//!    offset is computed per type, the object variant's optional GUIDs are read
//!    unaligned (ACEs are dword-aligned, but the offset arithmetic is not
//!    guaranteed to land on a wider boundary), and SIDs are compared with
//!    `EqualSid`, never byte-wise.

use std::ffi::c_void;
use std::path::Path;

use windows_sys::Win32::Foundation::{LocalFree, WIN32_ERROR};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
    EqualSid, GetAce, GetAclInformation, OWNER_SECURITY_INFORMATION, PSID, PSECURITY_DESCRIPTOR,
    WinAnonymousSid, WinAuthenticatedUserSid, WinLocalSystemSid, WinWorldSid,
};

/// ACE type tags treated as "this entry grants access". Stable ABI constants:
/// 0 ACCESS_ALLOWED, 9 ACCESS_ALLOWED_OBJECT.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 9;
/// ACE flag bits: 0x02 INHERIT_ONLY (applies to children, not this file),
/// 0x10 INHERITED (came from a parent, still effective here).
const INHERIT_ONLY_ACE: u8 = 0x02;
const INHERITED_ACE: u8 = 0x10;

/// Ways in which `path`'s ACL lets someone other than its owner reach the file.
///
/// Empty means the guarantee holds: every allowing entry belongs to the file's
/// owner or to LocalSystem, and nothing allows World, Authenticated Users or
/// Anonymous. A missing DACL - which grants everything to everyone - is
/// reported, not excused.
pub(crate) fn grants_beyond_owner(path: &Path) -> Vec<String> {
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut owner: PSID = std::ptr::null_mut();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer we own and keep alive for
    // the call; the raw out-pointers are writable locals; the returned
    // descriptor is freed below with LocalFree, and `owner`/`dacl` borrow from
    // it and are not freed separately.
    let result: WIN32_ERROR = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &raw mut owner,
            std::ptr::null_mut(),
            &raw mut dacl,
            std::ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    if result != 0 {
        return vec![format!(
            "{}: GetNamedSecurityInfoW failed with {result}",
            path.display()
        )];
    }

    let violations = read_dacl(path, dacl, owner);

    // SAFETY: Windows allocated the descriptor for us to release with LocalFree.
    unsafe {
        LocalFree(descriptor.cast::<c_void>());
    }
    violations
}

fn read_dacl(path: &Path, dacl: *mut ACL, owner: PSID) -> Vec<String> {
    let mut violations = Vec::new();
    if dacl.is_null() {
        violations.push(format!(
            "{}: the file has no DACL, so every principal has access",
            path.display()
        ));
        return violations;
    }

    let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    let size_len = u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>())
        .expect("an ACL_SIZE_INFORMATION fits in a u32");
    // SAFETY: `size` is a writable ACL_SIZE_INFORMATION and we pass its true
    // byte length; `dacl` is a valid non-null ACL borrowed from a descriptor
    // that outlives this call.
    if unsafe {
        GetAclInformation(dacl, (&raw mut size).cast::<c_void>(), size_len, AclSizeInformation)
    } == 0
    {
        violations.push(format!("{}: GetAclInformation failed", path.display()));
        return violations;
    }

    // Principals that must never hold an allowing entry here, plus LocalSystem
    // which may. The SID buffers are ours and stay alive for the whole scan.
    let forbidden = [
        ("Everyone (World)", well_known(WinWorldSid)),
        ("Authenticated Users", well_known(WinAuthenticatedUserSid)),
        ("Anonymous", well_known(WinAnonymousSid)),
    ];
    let system = well_known(WinLocalSystemSid);

    for index in 0..size.AceCount {
        let mut entry: *mut c_void = std::ptr::null_mut();
        // SAFETY: `dacl` is a valid ACL and `index` is bounded by the count
        // GetAclInformation just reported.
        if unsafe { GetAce(dacl, index, &raw mut entry) } == 0 {
            violations.push(format!("{}: GetAce failed for entry {index}", path.display()));
            continue;
        }
        // SAFETY: every ACE begins with the same 4-byte header (type, flags,
        // size), which is what GetAce guarantees for an entry it reports read.
        let header = unsafe { &*entry.cast::<AceHeader>() };
        if header.flags & INHERIT_ONLY_ACE != 0 {
            // It constrains children, not this file.
            continue;
        }
        if header.kind != ACCESS_ALLOWED_ACE_TYPE && header.kind != ACCESS_ALLOWED_OBJECT_ACE_TYPE
        {
            // Deny and audit entries grant nothing; a deny entry is not a
            // violation of "private to the owner".
            continue;
        }

        // SAFETY: the type tag has just been checked, so the SID sits at the
        // offset that type implies: header(4) + mask(4), and for the object
        // variant the optional GUIDs flagged at offset 12 come first. Those
        // flags are read unaligned because the offset, not the ACE, is what the
        // type guarantees.
        let sid = unsafe {
            let base = entry.cast::<u8>();
            let offset = if header.kind == ACCESS_ALLOWED_ACE_TYPE {
                8
            } else {
                let flags = base.add(12).cast::<u32>().read_unaligned();
                8 + usize::from(flags & 1 != 0) * 16 + usize::from(flags & 2 != 0) * 16
            };
            base.add(offset).cast::<c_void>()
        };

        let mut granted_to: Option<&str> = None;
        let is_owner;
        let mut is_system = false;
        // SAFETY: `sid` points inside the ACE being scanned; the well-known SIDs
        // are our own valid buffers; `owner` is borrowed from the descriptor.
        unsafe {
            for (label, buffer) in &forbidden {
                let Some(buffer) = buffer else { continue };
                if EqualSid(sid, buffer.as_ptr().cast::<c_void>().cast_mut()) != 0 {
                    granted_to = Some(label);
                    break;
                }
            }
            if let Some(buffer) = &system {
                is_system = EqualSid(sid, buffer.as_ptr().cast::<c_void>().cast_mut()) != 0;
            }
            is_owner = EqualSid(sid, owner) != 0;
        }

        let inherited = if header.flags & INHERITED_ACE != 0 {
            " (inherited)"
        } else {
            ""
        };
        if let Some(who) = granted_to {
            violations.push(format!(
                "{}: entry {index} grants access to {who}{inherited}",
                path.display()
            ));
        } else if !is_owner && !is_system {
            violations.push(format!(
                "{}: entry {index} grants access to {}, which is neither the owner nor LocalSystem{inherited}",
                path.display(),
                sid_to_string(sid)
            ));
        }
    }
    violations
}

#[repr(C)]
struct AceHeader {
    kind: u8,
    flags: u8,
    size: u16,
}

/// Build a well-known SID into a buffer we own.
fn well_known(kind: i32) -> Option<Vec<u8>> {
    let mut needed: u32 = 0;
    // SAFETY: a null SID buffer is the documented probe form; the expected
    // failure fills in `needed` with the required size.
    unsafe {
        CreateWellKnownSid(kind, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut needed);
    }
    if needed == 0 {
        return None;
    }
    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: `buffer` is `needed` bytes long, and we keep it alive by returning
    // it; callers use the pointer only while they hold the Vec.
    let ok = unsafe {
        CreateWellKnownSid(
            kind,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast::<c_void>(),
            &raw mut needed,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(buffer)
    }
}

/// A SID as its textual form, so a failure names the trustee rather than a type.
fn sid_to_string(sid: PSID) -> String {
    let mut buffer: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID borrowed from the ACE being scanned; on
    // success Windows allocates `buffer`, freed below with LocalFree.
    let ok = unsafe { ConvertSidToStringSidW(sid, &raw mut buffer) };
    if ok == 0 || buffer.is_null() {
        return "an unreadable SID".to_string();
    }
    // SAFETY: `buffer` is a NUL-terminated UTF-16 string we own until freed, and
    // scanning for the NUL stays within the allocation Windows made.
    let text = unsafe {
        let mut len = 0usize;
        while *buffer.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(buffer, len))
    };
    // SAFETY: ConvertSidToStringSidW allocated this string for us to release.
    unsafe {
        LocalFree(buffer.cast::<c_void>());
    }
    text
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::disallowed_methods,
        reason = "The fixture writes a small store file synchronously and drives the real icacls/whoami tools, which are the point of the test."
    )]

    use super::*;

    fn temp_file(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("petri-acl-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("credential-store");
        std::fs::write(&file, b"token").expect("file");
        file
    }

    /// Run `icacls`, failing loudly if the tool itself did not work, so a
    /// mis-set-up test can never masquerade as a passing guarantee.
    fn icacls(args: &[&str]) {
        let out = std::process::Command::new("icacls")
            .args(args)
            .output()
            .expect("icacls ships with every Windows install");
        assert!(
            out.status.success(),
            "icacls {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_detector_fires_when_the_acl_is_broadened() {
        // Without this test, "no violations" could mean "the check works" or
        // "the check reads nothing". Grant World explicitly and require the
        // violation, so the credential-store assertion is known to be load-bearing.
        let file = temp_file("broad");
        icacls(&[&file.to_string_lossy(), "/grant", "*S-1-1-0:(R)"]);
        let violations = grants_beyond_owner(&file);
        assert!(
            violations
                .iter()
                .any(|v| v.contains("Everyone (World)")),
            "granting World read must be reported, got {violations:?}"
        );
    }

    #[test]
    fn the_detector_is_satisfied_by_an_owner_only_acl() {
        // Strip inheritance and leave exactly the current user: the Windows
        // equivalent of 0o600. The guarantee must then read clean, or the
        // detector would fire on every file and be useless.
        let file = temp_file("strict");
        let whoami = std::process::Command::new("whoami")
            .output()
            .expect("whoami")
            .stdout;
        let user = String::from_utf8_lossy(&whoami).trim().to_string();
        icacls(&[
            &file.to_string_lossy(),
            "/inheritance:r",
            "/grant:r",
            &format!("{user}:F"),
        ]);
        let violations = grants_beyond_owner(&file);
        assert!(
            violations.is_empty(),
            "an owner-only DACL should pass, got {violations:?}"
        );
    }

    #[test]
    fn an_unreadable_path_is_reported_not_silently_clean() {
        let missing = std::env::temp_dir()
            .join(format!("petri-acl-missing-{}", std::process::id()))
            .join("nope");
        let violations = grants_beyond_owner(&missing);
        assert!(
            !violations.is_empty(),
            "a path with no DACL must not read as safe"
        );
    }
}
