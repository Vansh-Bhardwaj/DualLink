//! Where the service keeps its configuration and its log.

use duallink_core::Config;
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::mem::{ManuallyDrop, align_of, offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL,
    LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetSecurityInfo,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl, IsWellKnownSid,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_ATTRIBUTES, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE, FILE_APPEND_DATA,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_CREATION_DISPOSITION,
    FILE_DELETE_CHILD, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, FileDispositionInfo, FileRenameInfo,
    GetFileAttributesW, GetFileInformationByHandle, INVALID_FILE_ATTRIBUTES, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL,
    SetFileInformationByHandle, WRITE_DAC, WRITE_OWNER,
};
use windows::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows::core::{BOOL, PCWSTR, w};

const LOG_LIMIT: u64 = 1024 * 1024;

/// Protected DACL for `%ProgramData%\DualLink`:
/// Full Control to SYSTEM and Administrators, Read & Execute to Users, inherited by children.
const DIR_SDDL: PCWSTR = w!("D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GRGX;;;BU)");

/// Protected DACL for existing files inside `%ProgramData%\DualLink` during upgrade hardening.
const FILE_SDDL: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;BU)");

/// Access mask bits that must never be granted to a non-privileged principal on the store directory.
const UNSAFE_RIGHTS_MASK: u32 = GENERIC_ALL.0
    | GENERIC_WRITE.0
    | DELETE.0
    | WRITE_DAC.0
    | WRITE_OWNER.0
    | FILE_WRITE_DATA.0
    | FILE_APPEND_DATA.0
    | FILE_WRITE_EA.0
    | FILE_DELETE_CHILD.0
    | FILE_WRITE_ATTRIBUTES.0;

const SHARE_ALL: FILE_SHARE_MODE = FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn folder() -> PathBuf {
    let base = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    base.join("DualLink")
}

/// Ensures `%ProgramData%\DualLink` exists with a protected DACL blocking non-admin writes.
///
/// On upgrade from an earlier install where `%ProgramData%\DualLink` already exists with inherited
/// permissions, this tightens the DACL in place only after verifying the directory is not a
/// reparse point and is owned by `SYSTEM` or `Administrators`.
pub fn ensure_hardened_folder() -> io::Result<()> {
    harden_dir(&folder())
}

/// The saved configuration, or the defaults when there is none or it cannot be used.
pub fn load() -> Config {
    load_in(&folder())
}

/// Writes to a temporary file first, so a crash mid-write never leaves half a file.
pub fn save(config: &Config) -> io::Result<()> {
    save_in(&folder(), config)
}

static LOG: Mutex<()> = Mutex::new(());

/// Appends one line to the service log, starting a fresh file when it grows past a megabyte.
pub fn log(message: &str) {
    let _guard = LOG.lock().unwrap();
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (h, m, s) = ((seconds / 3600) % 24, (seconds / 60) % 60, seconds % 60);
    let days = seconds / 86_400;
    let line = format!("{} {h:02}:{m:02}:{s:02}Z {message}\n", date(days));
    if std::env::args().any(|a| a == "--console") {
        print!("{line}");
    }
    let _ = log_in(&folder(), &line);
}

fn load_in(dir: &Path) -> Config {
    let _dir_handle = match open_verified_dir(dir, false) {
        Ok(handle) => handle,
        Err(_) => return Config::default(),
    };
    let path = dir.join("config.json");
    let Ok((mut file, _)) = open_safe_file(&path, GENERIC_READ.0, OPEN_EXISTING) else {
        return Config::default();
    };
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return Config::default();
    }
    match serde_json::from_str::<Config>(&text) {
        Ok(config) if config.validate().is_ok() => config,
        _ => {
            log("The saved configuration could not be used; starting with combining off.");
            Config::default()
        }
    }
}

fn save_in(dir: &Path, config: &Config) -> io::Result<()> {
    let _dir_handle = open_verified_dir(dir, true)?;
    let bytes = serde_json::to_vec_pretty(config).expect("config always serialises");
    let path = dir.join("config.json");

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!("config.{}.{seq}.tmp", std::process::id());
    let temporary = dir.join(temp_name);

    let (mut file, _) = open_safe_file(&temporary, GENERIC_WRITE.0 | DELETE.0, CREATE_NEW)?;
    let result = (|| -> io::Result<()> {
        file.write_all(&bytes)?;
        file.flush()?;
        rename_open_file(&file, &path)
    })();
    if result.is_err() {
        mark_delete_on_close(&file);
    }
    result
}

fn log_in(dir: &Path, line: &str) -> io::Result<()> {
    log_in_with_limit(dir, line, LOG_LIMIT)
}

fn log_in_with_limit(dir: &Path, line: &str, limit: u64) -> io::Result<()> {
    let _dir_handle = open_verified_dir(dir, true)?;
    let path = dir.join("service.log");
    let (mut file, info) = open_safe_file(&path, FILE_APPEND_DATA.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0, OPEN_ALWAYS)?;
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if size > limit {
        rename_open_file(&file, &dir.join("service.old.log"))?;
        drop(file);
        let (fresh, _) = open_safe_file(&path, FILE_APPEND_DATA.0 | FILE_READ_ATTRIBUTES.0, OPEN_ALWAYS)?;
        file = fresh;
    }
    file.write_all(line.as_bytes())
}

fn harden_dir(dir: &Path) -> io::Result<()> {
    verify_ancestors_no_reparse(dir)?;
    let _created = create_protected_dir(dir)?;
    let handle = open_dir_handle(dir, READ_CONTROL.0 | WRITE_DAC.0 | FILE_READ_ATTRIBUTES.0)?;
    // Refuse to touch reparse points or directories owned by non-privileged users.
    verify_dir_handle(handle.0, false)?;

    let sd = parse_sddl(DIR_SDDL)?;
    apply_protected_dacl(handle.0, sd.dacl()?)?;
    verify_dir_handle(handle.0, true)?;

    // Also tighten any existing store files in place, rejecting reparse points.
    let file_sd = parse_sddl(FILE_SDDL)?;
    let file_dacl = file_sd.dacl()?;
    for name in ["config.json", "service.log", "service.old.log"] {
        let path = dir.join(name);
        match open_safe_file_handle(&path, READ_CONTROL.0 | WRITE_DAC.0 | FILE_READ_ATTRIBUTES.0, OPEN_EXISTING) {
            Ok((file_handle, _)) => apply_protected_dacl(file_handle.0, file_dacl)?,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn into_file(self) -> File {
        let this = ManuallyDrop::new(self);
        // SAFETY: `this.0` is a valid, uniquely owned Win32 file handle.
        unsafe { File::from_raw_handle(this.0.0) }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: `self.0` is owned by this wrapper and has not been closed.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct LocalSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl LocalSecurityDescriptor {
    fn dacl(&self) -> io::Result<*const ACL> {
        let mut present = BOOL(0);
        let mut defaulted = BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `self.0` is a valid security descriptor allocated by Win32.
        unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted) }
            .map_err(|_| io::Error::last_os_error())?;
        if !present.as_bool() || dacl.is_null() {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "Security descriptor is missing a DACL."));
        }
        Ok(dacl.cast_const())
    }
}

impl Drop for LocalSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: `self.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW` or `GetSecurityInfo`.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
        }
    }
}

fn wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn parse_sddl(sddl: PCWSTR) -> io::Result<LocalSecurityDescriptor> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is a static null-terminated UTF-16 SDDL string.
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &mut sd, None) }
        .map_err(|_| io::Error::last_os_error())?;
    Ok(LocalSecurityDescriptor(sd))
}

fn apply_protected_dacl(handle: HANDLE, dacl: *const ACL) -> io::Result<()> {
    // SAFETY: `handle` is an open file/directory handle with WRITE_DAC, and `dacl` points to a valid ACL.
    let err = unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    if err.is_ok() { Ok(()) } else { Err(io::Error::from_raw_os_error(err.0 as i32)) }
}

/// Rejects any ancestor path component of `dir` that is a reparse point (junction or symlink).
fn verify_ancestors_no_reparse(dir: &Path) -> io::Result<()> {
    let Some(parent) = dir.parent() else {
        return Ok(());
    };
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let wide = wide_null(&current);
        // SAFETY: `wide` is null-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(io::Error::last_os_error());
        }
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("Refusing to traverse reparse point: {}", current.display()),
            ));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("Expected directory along store path: {}", current.display()),
            ));
        }
    }
    Ok(())
}

fn create_protected_dir(dir: &Path) -> io::Result<bool> {
    let sd = parse_sddl(DIR_SDDL)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0.0,
        bInheritHandle: false.into(),
    };
    let wide = wide_null(dir);
    // SAFETY: `wide` is null-terminated UTF-16 and `attrs` references `sd` for the duration of the call.
    match unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&attrs)) } {
        Ok(()) => Ok(true),
        Err(_) => {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_ALREADY_EXISTS.0 as i32) {
                Ok(false)
            } else {
                Err(err)
            }
        }
    }
}

fn open_dir_handle(dir: &Path, access: u32) -> io::Result<OwnedHandle> {
    let wide = wide_null(dir);
    // SAFETY: `wide` is null-terminated UTF-16.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            access,
            SHARE_ALL,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .map_err(|_| io::Error::last_os_error())?;
    Ok(OwnedHandle(handle))
}

fn open_verified_dir(dir: &Path, create_if_missing: bool) -> io::Result<OwnedHandle> {
    verify_ancestors_no_reparse(dir)?;
    if create_if_missing {
        let _ = create_protected_dir(dir)?;
    }
    let handle = open_dir_handle(dir, READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0)?;
    verify_dir_handle(handle.0, true)?;
    Ok(handle)
}

fn is_privileged_sid(sid: PSID) -> bool {
    if sid.0.is_null() {
        return false;
    }
    // SAFETY: `sid` is a valid non-null SID pointer returned by Win32 security APIs.
    unsafe {
        IsWellKnownSid(sid, WinLocalSystemSid).as_bool() || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
    }
}

fn verify_dir_handle(handle: HANDLE, verify_dacl: bool) -> io::Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open file/directory handle.
    unsafe { GetFileInformationByHandle(handle, &mut info) }.map_err(|_| io::Error::last_os_error())?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Store directory must not be a reparse point."));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Store path is not a directory."));
    }

    let mut owner_sid = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut raw_sd = PSECURITY_DESCRIPTOR::default();
    let flags = if verify_dacl {
        OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION
    } else {
        OWNER_SECURITY_INFORMATION
    };
    // SAFETY: `handle` was opened with `READ_CONTROL`; `raw_sd` is freed by `LocalSecurityDescriptor`.
    let err = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            flags,
            Some(&mut owner_sid),
            None,
            if verify_dacl { Some(&mut dacl) } else { None },
            None,
            Some(&mut raw_sd),
        )
    };
    if err.is_err() {
        return Err(io::Error::from_raw_os_error(err.0 as i32));
    }
    let _sd = LocalSecurityDescriptor(raw_sd);

    if !is_privileged_sid(owner_sid) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Store directory is not owned by SYSTEM or Administrators.",
        ));
    }
    if !verify_dacl {
        return Ok(());
    }

    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: `raw_sd` is valid for the lifetime of `_sd`.
    unsafe { GetSecurityDescriptorControl(raw_sd, &mut control, &mut revision) }
        .map_err(|_| io::Error::last_os_error())?;
    if (control & SE_DACL_PROTECTED.0) == 0 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Store directory DACL is not protected."));
    }
    if dacl.is_null() {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Store directory has a null DACL."));
    }

    let mut size_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is a valid non-null ACL inside `_sd`.
    unsafe {
        GetAclInformation(
            dacl.cast_const(),
            (&raw mut size_info).cast::<c_void>(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .map_err(|_| io::Error::last_os_error())?;

    for index in 0..size_info.AceCount {
        let mut ace_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `index < size_info.AceCount` and `dacl` is valid.
        unsafe { GetAce(dacl.cast_const(), index, &mut ace_ptr) }.map_err(|_| io::Error::last_os_error())?;
        // SAFETY: Every ACE returned by `GetAce` begins with `ACE_HEADER`.
        let header = unsafe { *(ace_ptr.cast::<ACE_HEADER>()) };
        match u32::from(header.AceType) {
            ACCESS_DENIED_ACE_TYPE => {}
            ACCESS_ALLOWED_ACE_TYPE => {
                // SAFETY: `AceType == ACCESS_ALLOWED_ACE_TYPE` guarantees an `ACCESS_ALLOWED_ACE` layout.
                let ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
                let sid = PSID((&raw const ace.SidStart).cast_mut().cast::<c_void>());
                if !is_privileged_sid(sid) && (ace.Mask & UNSAFE_RIGHTS_MASK) != 0 {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "Store directory DACL grants write or delete permissions to a non-privileged principal.",
                    ));
                }
            }
            _ => {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "Store directory DACL contains an unsupported ACE type.",
                ));
            }
        }
    }
    Ok(())
}

fn open_safe_file_handle(
    path: &Path,
    access: u32,
    disposition: FILE_CREATION_DISPOSITION,
) -> io::Result<(OwnedHandle, BY_HANDLE_FILE_INFORMATION)> {
    let wide = wide_null(path);
    // SAFETY: `wide` is null-terminated UTF-16.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            access,
            SHARE_ALL,
            None,
            disposition,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|_| io::Error::last_os_error())?;
    let owned = OwnedHandle(handle);

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `owned.0` is an open file handle.
    unsafe { GetFileInformationByHandle(owned.0, &mut info) }.map_err(|_| io::Error::last_os_error())?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Refusing to open reparse point."));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Expected a regular file, found a directory."));
    }
    Ok((owned, info))
}

fn open_safe_file(
    path: &Path,
    access: u32,
    disposition: FILE_CREATION_DISPOSITION,
) -> io::Result<(File, BY_HANDLE_FILE_INFORMATION)> {
    let (handle, info) = open_safe_file_handle(path, access, disposition)?;
    Ok((handle.into_file(), info))
}

fn ensure_not_reparse_if_exists(path: &Path) -> io::Result<()> {
    match open_safe_file_handle(path, FILE_READ_ATTRIBUTES.0, OPEN_EXISTING) {
        Ok(_) => Ok(()),
        Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) => Ok(()),
        Err(err) => Err(err),
    }
}

fn rename_open_file(file: &File, destination: &Path) -> io::Result<()> {
    ensure_not_reparse_if_exists(destination)?;
    let wide_dst: Vec<u16> = destination.as_os_str().encode_wide().collect();
    let name_bytes = wide_dst.len().checked_mul(size_of::<u16>()).ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidInput, "Destination path is too long.")
    })?;
    let header_offset = offset_of!(FILE_RENAME_INFO, FileName);
    let total_bytes = header_offset + name_bytes + size_of::<u16>();
    let word_count = total_bytes.div_ceil(size_of::<usize>());
    let mut buffer = vec![0usize; word_count];

    debug_assert!(align_of::<usize>() >= align_of::<FILE_RENAME_INFO>());
    // SAFETY: `buffer` is zero-initialized, properly aligned for `FILE_RENAME_INFO`, and large enough
    // to hold `FILE_RENAME_INFO` plus `wide_dst` and a trailing NUL.
    unsafe {
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info).Anonymous = FILE_RENAME_INFO_0 { ReplaceIfExists: true };
        (*info).RootDirectory = HANDLE::default();
        (*info).FileNameLength = name_bytes as u32;
        let name_dst = buffer.as_mut_ptr().cast::<u8>().add(header_offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(wide_dst.as_ptr(), name_dst, wide_dst.len());

        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileRenameInfo,
            buffer.as_ptr().cast::<c_void>(),
            total_bytes as u32,
        )
    }
    .map_err(|_| io::Error::last_os_error())
}

fn mark_delete_on_close(file: &File) {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: `file` was opened with `DELETE` access and `info` is valid.
    let _ = unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const info).cast::<c_void>(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
}

/// Days since 1970 as a calendar date (Howard Hinnant's civil-from-days).
fn date(days: u64) -> String {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates_are_right() {
        assert_eq!(super::date(0), "1970-01-01");
        assert_eq!(super::date(20_774), "2026-11-17");
        assert_eq!(super::date(19_782), "2024-02-29");
    }

    #[cfg(windows)]
    mod windows_security {
        use super::super::*;
        use std::fs;
        use std::os::windows::fs::symlink_file;
        use std::process::Command;

        struct TempRoot(PathBuf);

        impl TempRoot {
            fn new(label: &str) -> Self {
                let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!("duallink-store-test-{label}-{}-{seq}", std::process::id()));
                let _ = fs::remove_dir_all(&path);
                fs::create_dir_all(&path).expect("create test root");
                Self(path)
            }
        }

        impl Drop for TempRoot {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        /// Returns whether the current process can create an Administrators- or SYSTEM-owned hardened directory.
        fn can_create_hardened_dir(root: &Path) -> bool {
            let probe = root.join("probe");
            let ok = open_verified_dir(&probe, true).is_ok();
            let _ = fs::remove_dir(&probe);
            ok
        }

        #[test]
        fn rejects_directory_junction() {
            let root = TempRoot::new("junction");
            let target = root.0.join("target");
            let junction = root.0.join("DualLink");
            fs::create_dir(&target).expect("create target dir");

            let status = Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&target)
                .status()
                .expect("run mklink /J");
            assert!(status.success(), "mklink /J should succeed");

            let config = Config::default();
            assert!(save_in(&junction, &config).is_err(), "save must reject directory junction");
            assert!(log_in(&junction, "test\n").is_err(), "log must reject directory junction");
            assert!(harden_dir(&junction).is_err(), "harden_dir must reject directory junction");
            assert!(!target.join("config.json").exists(), "junction target must not be written");
            assert!(!target.join("service.log").exists(), "junction target must not be written");
        }

        #[test]
        fn rejects_user_writable_directory() {
            let root = TempRoot::new("weak-acl");
            let dir = root.0.join("DualLink");
            fs::create_dir(&dir).expect("create weak dir");

            // Even if running elevated, explicitly grant Users write access in a protected DACL.
            if let Ok(handle) = open_dir_handle(&dir, READ_CONTROL.0 | WRITE_DAC.0 | FILE_READ_ATTRIBUTES.0)
                && let Ok(sd) = parse_sddl(w!("D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GRGW;;;BU)"))
                && let Ok(dacl) = sd.dacl()
            {
                let _ = apply_protected_dacl(handle.0, dacl);
            }

            let config = Config::default();
            assert!(save_in(&dir, &config).is_err(), "save must reject non-admin-writable directory");
            assert!(log_in(&dir, "test\n").is_err(), "log must reject non-admin-writable directory");
            assert!(!dir.join("config.json").exists(), "config.json must not be written in weak dir");
            assert!(!dir.join("service.log").exists(), "service.log must not be written in weak dir");
        }

        #[test]
        fn succeeds_on_hardened_directory_and_rejects_file_symlinks() {
            let root = TempRoot::new("hardened");
            if !can_create_hardened_dir(&root.0) {
                // Creating SYSTEM/Administrators-owned directories requires an elevated test runner.
                return;
            }

            let dir = root.0.join("DualLink");
            let config = Config { enabled: true, ..Config::default() };

            // First save creates the protected directory and writes config.json atomically.
            save_in(&dir, &config).expect("save succeeds on hardened directory");
            let loaded = load_in(&dir);
            assert!(loaded.enabled, "load reads back saved config");

            // Log append succeeds on hardened directory.
            log_in(&dir, "2026-01-01 00:00:00Z hello\n").expect("log succeeds on hardened directory");
            let log_text = fs::read_to_string(dir.join("service.log")).expect("read service.log");
            assert!(log_text.contains("hello"));

            // Replace config.json and service.log with file symlinks and verify both are rejected.
            let outside_config = root.0.join("outside-config.json");
            let outside_log = root.0.join("outside-service.log");
            fs::write(&outside_config, "untouched").expect("write outside config");
            fs::write(&outside_log, "untouched").expect("write outside log");

            fs::remove_file(dir.join("config.json")).expect("remove config.json");
            fs::remove_file(dir.join("service.log")).expect("remove service.log");

            if symlink_file(&outside_config, dir.join("config.json")).is_ok() {
                assert!(save_in(&dir, &config).is_err(), "save must reject config.json symlink");
                assert_eq!(
                    fs::read_to_string(&outside_config).expect("read outside config"),
                    "untouched",
                    "symlink target must not be modified by save"
                );
            }

            if symlink_file(&outside_log, dir.join("service.log")).is_ok() {
                assert!(log_in(&dir, "2026-01-01 00:00:01Z injected\n").is_err(), "log must reject service.log symlink");
                assert_eq!(
                    fs::read_to_string(&outside_log).expect("read outside log"),
                    "untouched",
                    "symlink target must not be modified by log"
                );
                fs::remove_file(dir.join("service.log")).expect("remove service.log symlink");
            }

            // Verify log rotation works normally and rejects a symlink at service.old.log.
            log_in_with_limit(&dir, "first-line\n", 1024).expect("write initial log line");
            let outside_old = root.0.join("outside-old.log");
            fs::write(&outside_old, "untouched").expect("write outside old log");
            if symlink_file(&outside_old, dir.join("service.old.log")).is_ok() {
                assert!(
                    log_in_with_limit(&dir, "rotated-line\n", 1).is_err(),
                    "log rotation must reject service.old.log symlink"
                );
                assert_eq!(
                    fs::read_to_string(&outside_old).expect("read outside old log"),
                    "untouched",
                    "service.old.log symlink target must not be modified"
                );
                fs::remove_file(dir.join("service.old.log")).expect("remove service.old.log symlink");
            }
            log_in_with_limit(&dir, "rotated-line\n", 1).expect("log rotation succeeds when target is safe");
            assert!(fs::read_to_string(dir.join("service.old.log")).expect("read old log").contains("first-line"));
            assert!(fs::read_to_string(dir.join("service.log")).expect("read new log").contains("rotated-line"));
        }

        #[test]
        fn harden_dir_tightens_existing_privileged_directory() {
            let root = TempRoot::new("upgrade");
            if !can_create_hardened_dir(&root.0) {
                return;
            }

            let dir = root.0.join("DualLink");
            fs::create_dir(&dir).expect("create existing dir");
            // Give Users write access initially (simulating an unhardened pre-upgrade folder).
            let handle = open_dir_handle(&dir, READ_CONTROL.0 | WRITE_DAC.0 | FILE_READ_ATTRIBUTES.0)
                .expect("open existing dir");
            let weak_sd = parse_sddl(w!("D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GRGW;;;BU)")).expect("parse weak sddl");
            apply_protected_dacl(handle.0, weak_sd.dacl().expect("weak dacl")).expect("apply weak dacl");
            drop(handle);

            // Runtime operations refuse the weak directory before hardening.
            assert!(save_in(&dir, &Config::default()).is_err());

            // Upgrade hardening tightens the DACL in place.
            harden_dir(&dir).expect("harden_dir tightens admin-owned directory");

            // Runtime operations now succeed.
            save_in(&dir, &Config::default()).expect("save succeeds after hardening");
            log_in(&dir, "2026-01-01 00:00:00Z ok\n").expect("log succeeds after hardening");
        }
    }
}
