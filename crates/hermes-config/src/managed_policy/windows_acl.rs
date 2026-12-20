//! Windows owner, DACL, ACE and variable-length SID bounds verification.

use std::ptr::null_mut;

use windows_sys::core::PWSTR;
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_SUCCESS, GENERIC_ALL, GENERIC_WRITE, HANDLE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, GetLengthSid, IsValidSid, ACCESS_ALLOWED_ACE,
    ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION,
    INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
    FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};

use super::schema::ManagedPolicyError;
use super::windows::require_trusted;

/// Trusted Windows machine-policy owner/writer SIDs: SYSTEM, Built-in Administrators,
/// and TrustedInstaller (built-in OS owner of `C:\`, `C:\Windows`, `System32`).
const TRUSTED_SIDS: [&str; 3] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// File/ACL mutation bits (deliberately excludes `FILE_GENERIC_WRITE`, which
/// includes `READ_CONTROL` and `SYNCHRONIZE` and would false-positive on read-only ACEs).
pub(super) const FILE_WRITE_MASK: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

/// Full directory mutation bits for standard directories and the leaf's parent.
pub(super) const DIR_WRITE_MASK: u32 = FILE_WRITE_MASK | FILE_DELETE_CHILD;

/// Volume root (`C:\`) mutation mask: permits only Windows' stock `Authenticated Users: AppendData`
/// while still forbidding `FILE_WRITE_ATTRIBUTES`, `FILE_WRITE_DATA`, `DELETE`, `FILE_DELETE_CHILD`,
/// `WRITE_DAC`, `WRITE_OWNER`, `GENERIC_WRITE`, and `GENERIC_ALL`.
pub(super) const ROOT_SHARED_MASK: u32 = DIR_WRITE_MASK & !FILE_APPEND_DATA;

/// Authoritative `FOLDERID_ProgramData` mutation mask: permits only Windows' stock
/// `BUILTIN\Users` non-destructive folder creation rights while forbidding deletion,
/// replacement, or ACL tampering.
pub(super) const PROGRAM_DATA_MASK: u32 =
    DELETE | FILE_DELETE_CHILD | WRITE_DAC | WRITE_OWNER | GENERIC_WRITE | GENERIC_ALL;

pub(super) fn check_owner_sid(owner_sid: Option<&str>) -> Result<(), ManagedPolicyError> {
    let sid = owner_sid.ok_or_else(|| {
        ManagedPolicyError::UntrustedLocation("unable to resolve owner SID".into())
    })?;
    if !TRUSTED_SIDS.contains(&sid) {
        return Err(ManagedPolicyError::UntrustedLocation(format!(
            "owner SID {sid} is not SYSTEM, Administrators or TrustedInstaller"
        )));
    }
    Ok(())
}

pub(super) fn check_write_ace_trust(
    mask: u32,
    sid: &str,
    write_mask: u32,
) -> Result<(), ManagedPolicyError> {
    if (mask & write_mask) != 0 && !TRUSTED_SIDS.contains(&sid) {
        return Err(ManagedPolicyError::UntrustedLocation(format!(
            "DACL grants write access to untrusted SID {sid}"
        )));
    }
    Ok(())
}

pub(super) fn sid_to_string(sid: PSID) -> Option<String> {
    if sid.is_null() {
        return None;
    }
    let mut wide: PWSTR = null_mut();
    // SAFETY: `sid` is a validated SID pointer; `wide` is freed below via `LocalFree`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut wide) };
    if ok == 0 || wide.is_null() {
        return None;
    }
    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe {
        while *wide.add(len) != 0 {
            len += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(wide, len));
        LocalFree(wide as _);
        Some(out)
    }
}

pub(super) fn verify_owner_and_dacl(
    handle: HANDLE,
    write_mask: u32,
) -> Result<(), ManagedPolicyError> {
    let mut owner: PSID = null_mut();
    let mut dacl: *mut ACL = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `handle` is an open handle; `sd` is freed with `LocalFree` before return.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(ManagedPolicyError::Unreadable(format!(
            "GetSecurityInfo failed with code {status}"
        )));
    }
    let result = check_owner_and_aces(owner, dacl, write_mask);
    // SAFETY: `sd` was allocated by `GetSecurityInfo`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    unsafe { LocalFree(sd) };
    result
}

fn check_owner_and_aces(
    owner: PSID,
    dacl: *mut ACL,
    write_mask: u32,
) -> Result<(), ManagedPolicyError> {
    let owner_sid = sid_to_string(owner);
    check_owner_sid(owner_sid.as_deref())?;
    require_trusted(!dacl.is_null(), "object has a null DACL")?;
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is a valid non-null ACL pointer from `GetSecurityInfo`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let ok = unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    require_trusted(ok != 0, "unable to inspect DACL")?;
    for idx in 0..info.AceCount {
        check_ace_entry(dacl, idx, write_mask)?;
    }
    Ok(())
}

fn check_ace_entry(dacl: *mut ACL, idx: u32, write_mask: u32) -> Result<(), ManagedPolicyError> {
    let mut ace_slot = std::mem::MaybeUninit::<*mut core::ffi::c_void>::uninit();
    // SAFETY: `idx < info.AceCount` within `dacl`; `GetAce` initializes `ace_slot` on non-zero return.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let got_ace = unsafe { GetAce(dacl, idx, ace_slot.as_mut_ptr()) } != 0;
    require_trusted(got_ace, "failed to inspect DACL ACE")?;
    // SAFETY: `GetAce` succeeded and initialized `ace_slot`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let ace_ptr = unsafe { ace_slot.assume_init() };
    require_trusted(!ace_ptr.is_null(), "failed to inspect DACL ACE")?;
    check_ace_ptr(ace_ptr, write_mask)
}

/// Validates that the variable-length SID starting at `sid_offset` fits completely
/// within `ace_size`, passes `IsValidSid` and `GetLengthSid`, and resolves to a string SID.
fn validate_ace_sid_bounds(
    ace_ptr: *mut core::ffi::c_void,
    ace_size: usize,
    sid_offset: usize,
) -> Result<String, ManagedPolicyError> {
    const MIN_SID_HEADER: usize = 8;
    const MAX_SUB_AUTHORITIES: u8 = 15;
    if ace_size < sid_offset + MIN_SID_HEADER {
        return Err(ManagedPolicyError::UntrustedLocation(
            "DACL ACE is too small for a SID header".into(),
        ));
    }
    // SAFETY: `ace_size >= sid_offset + 8` guarantees the 8-byte SID header is readable.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let sid_bytes = unsafe { ace_ptr.cast::<u8>().add(sid_offset) };
    // SAFETY: reading revision (offset 0) and sub-authority count (offset 1) within the 8-byte header.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let (revision, sub_auth_count) = unsafe { (*sid_bytes, *sid_bytes.add(1)) };
    if revision != 1 || sub_auth_count > MAX_SUB_AUTHORITIES {
        return Err(ManagedPolicyError::UntrustedLocation(
            "DACL ACE contains malformed SID header".into(),
        ));
    }
    let expected_len = MIN_SID_HEADER + 4 * usize::from(sub_auth_count);
    if ace_size < sid_offset + expected_len {
        return Err(ManagedPolicyError::UntrustedLocation(
            "DACL ACE truncates variable-length SID".into(),
        ));
    }
    let sid_ptr = sid_bytes.cast::<core::ffi::c_void>();
    // SAFETY: `ace_size >= sid_offset + expected_len` ensures the full SID lies inside the ACE.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let valid = unsafe { IsValidSid(sid_ptr) } != 0;
    require_trusted(valid, "DACL ACE contains invalid SID")?;
    // SAFETY: `IsValidSid(sid_ptr)` returned true.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let actual_len = unsafe { GetLengthSid(sid_ptr) } as usize;
    // The expected length was bounded against the ACE before calling Windows.
    // Convert only after checking that Windows agrees with the encoded length.
    checked_trustee(actual_len, expected_len, || sid_to_string(sid_ptr))
}

fn checked_trustee(
    actual: usize,
    expected: usize,
    resolve: impl FnOnce() -> Option<String>,
) -> Result<String, ManagedPolicyError> {
    require_trusted(actual == expected, "DACL ACE SID length mismatch")?;
    resolve().ok_or_else(|| {
        ManagedPolicyError::UntrustedLocation("unresolvable trustee SID in DACL ACE".into())
    })
}

#[test]
fn refuse_inconsistent_or_unresolvable_trustees() {
    assert!(matches!(
        checked_trustee(12, 8, || panic!("must not read beyond the checked SID")),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
    assert!(matches!(
        checked_trustee(12, 12, || None),
        Err(ManagedPolicyError::UntrustedLocation(_))
    ));
}

pub(super) fn check_ace_ptr(
    ace_ptr: *mut core::ffi::c_void,
    write_mask: u32,
) -> Result<(), ManagedPolicyError> {
    // SAFETY: `ace_ptr` points to a valid `ACE_HEADER`.
    // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
    let header = unsafe { std::ptr::read_unaligned(ace_ptr.cast::<ACE_HEADER>()) };
    let ace_size = usize::from(header.AceSize);
    if ace_size < size_of::<ACE_HEADER>() {
        return Err(ManagedPolicyError::UntrustedLocation(
            "malformed DACL ACE header".into(),
        ));
    }
    match u32::from(header.AceType) {
        ACCESS_ALLOWED_ACE_TYPE => {
            if ace_size < size_of::<ACCESS_ALLOWED_ACE>() {
                return Err(ManagedPolicyError::UntrustedLocation(
                    "undersized ACCESS_ALLOWED_ACE in DACL".into(),
                ));
            }
            let sid = validate_ace_sid_bounds(
                ace_ptr,
                ace_size,
                std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart),
            )?;
            if (header.AceFlags & INHERIT_ONLY_ACE as u8) != 0 {
                return Ok(());
            }
            // SAFETY: `ACCESS_ALLOWED_ACE_TYPE` and `ace_size` guarantee `ACCESS_ALLOWED_ACE` layout.
            // nosemgrep: rust.lang.security.unsafe-usage.unsafe-usage
            let allow = unsafe { std::ptr::read_unaligned(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
            check_write_ace_trust(allow.Mask, &sid, write_mask)
        }
        ACCESS_DENIED_ACE_TYPE => {
            if ace_size < size_of::<ACCESS_DENIED_ACE>() {
                return Err(ManagedPolicyError::UntrustedLocation(
                    "undersized ACCESS_DENIED_ACE in DACL".into(),
                ));
            }
            validate_ace_sid_bounds(
                ace_ptr,
                ace_size,
                std::mem::offset_of!(ACCESS_DENIED_ACE, SidStart),
            )?;
            Ok(())
        }
        other => Err(ManagedPolicyError::UntrustedLocation(format!(
            "unsupported DACL ACE type {other}"
        ))),
    }
}
