//! Where the service keeps its configuration and its log.

use duallink_core::Config;
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
    ERROR_SUCCESS, GENERIC_EXECUTE, GENERIC_READ, HANDLE, HLOCAL, LocalFree, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetSecurityInfo,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
    WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_NONE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING,
    MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE, WRITE_DAC,
};
use windows::core::{PCWSTR, w};

const LOG_LIMIT: u64 = 1024 * 1024;
/// Lines that can wait to be written before new ones are dropped.
const LOG_QUEUE: usize = 256;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;

/// Protected DACL for `%ProgramData%\DualLink`: Full Control for `SYSTEM` and
/// `BUILTIN\Administrators`, Read/Execute only for `BUILTIN\Users`.
const FOLDER_SDDL: PCWSTR = w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)");

/// Rights that non-privileged principals are allowed to hold on the directory.
const SAFE_NON_ADMIN_MASK: u32 =
    FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0 | GENERIC_READ.0 | GENERIC_EXECUTE.0;

pub fn folder() -> PathBuf {
    duallink_core::data_dir()
}

/// Makes sure `%ProgramData%\DualLink` exists, is a real folder, and can only be changed by
/// Windows and administrators. Called by setup. Something there that can't be trusted is moved
/// aside and replaced, so it can't keep DualLink from starting or from saving its settings.
pub fn prepare_folder() -> io::Result<()> {
    prepare_folder_at(&folder())
}

fn prepare_folder_at(dir: &Path) -> io::Result<()> {
    let refused = match ensure_trusted_dir(dir, true) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => error,
        result => return result,
    };
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut aside = dir.as_os_str().to_owned();
    aside.push(format!(".untrusted-{seconds}"));
    // Renaming a junction or link renames it, not what it points to.
    std::fs::rename(dir, &aside)?;
    ensure_trusted_dir(dir, true)?;
    log_in(dir, &format!("The data folder was replaced ({refused}). The old one is {}.", Path::new(&aside).display()));
    Ok(())
}

/// The saved configuration, or the defaults when there is none or it cannot be used.
pub fn load() -> Config {
    load_in(&folder())
}

/// Writes to a temporary file first, so a crash mid-write never leaves half a file.
pub fn save(config: &Config) -> io::Result<()> {
    save_in(&folder(), config)
}

enum LogWork {
    Line(String),
    /// Answered once everything queued before it is written.
    Flush(SyncSender<()>),
}

static LOG: OnceLock<SyncSender<LogWork>> = OnceLock::new();

/// The queue to the one thread that writes the log, started on first use.
fn log_queue() -> &'static SyncSender<LogWork> {
    LOG.get_or_init(|| {
        let (send, receive) = mpsc::sync_channel(LOG_QUEUE);
        let _ = std::thread::Builder::new().name("service-log".into()).spawn(move || write_log(receive, &folder()));
        send
    })
}

fn write_log(work: mpsc::Receiver<LogWork>, dir: &Path) {
    for item in work {
        match item {
            LogWork::Line(line) => log_line_in(dir, &line),
            LogWork::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Appends one line to the service log, starting a fresh file when it grows past a megabyte.
/// Another thread does the writing, so a slow disk never holds up connections.
pub fn log(message: &str) {
    let _ = log_queue().try_send(LogWork::Line(log_line(message)));
}

/// Waits, for two seconds at most, until every line logged so far is written. Call before the
/// program ends, or its last lines are lost.
pub fn flush_log() {
    let (done, finished) = mpsc::sync_channel(1);
    if log_queue().send(LogWork::Flush(done)).is_ok() {
        let _ = finished.recv_timeout(Duration::from_secs(2));
    }
}

fn load_in(dir: &Path) -> Config {
    if let Err(error) = ensure_trusted_dir(dir, false) {
        if error.kind() != ErrorKind::NotFound {
            eprintln!("Refusing to load configuration from untrusted folder {}: {error}", dir.display());
        }
        return Config::default();
    }
    let path = dir.join("config.json");
    let handle = match open_file_no_reparse(
        &path,
        FILE_GENERIC_READ.0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        None,
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT.0,
    ) {
        Ok(handle) => handle,
        Err(error) if error.kind() == ErrorKind::NotFound => return Config::default(),
        Err(error) => {
            eprintln!("Refusing to read {}: {error}", path.display());
            return Config::default();
        }
    };
    if let Err(error) = verify_file_handle(handle.raw()) {
        eprintln!("Refusing to read untrusted {}: {error}", path.display());
        return Config::default();
    }
    let mut file = handle.into_file();
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return Config::default();
    }
    match serde_json::from_str::<Config>(&text) {
        Ok(config) if config.validate().is_ok() => config,
        _ => {
            log_in(dir, "The saved configuration could not be used; starting with combining off.");
            Config::default()
        }
    }
}

fn save_in(dir: &Path, config: &Config) -> io::Result<()> {
    ensure_trusted_dir(dir, true)?;
    let path = dir.join("config.json");
    let temporary = dir.join("config.json.tmp");
    let bytes = serde_json::to_vec_pretty(config).expect("config always serialises");

    let descriptor = folder_security_descriptor()?;
    let attributes = security_attributes(descriptor.raw());

    // Open with OPEN_ALWAYS so an existing reparse point or untrusted file is verified
    // before any truncation or write occurs.
    let handle = open_file_no_reparse(
        &temporary,
        FILE_GENERIC_WRITE.0 | READ_CONTROL.0 | DELETE.0,
        FILE_SHARE_NONE,
        Some(&attributes),
        OPEN_ALWAYS,
        FILE_ATTRIBUTE_NORMAL.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
    )?;
    verify_file_handle(handle.raw())?;

    {
        let mut file = handle.into_file();
        file.set_len(0)?;
        file.write_all(&bytes)?;
        file.flush()?;
    }

    verify_existing_file_if_present(&path)?;
    move_file_replace(&temporary, &path)
}

fn log_in(dir: &Path, message: &str) {
    log_line_in(dir, &log_line(message));
}

fn log_line(message: &str) -> String {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (h, m, s) = ((seconds / 3600) % 24, (seconds / 60) % 60, seconds % 60);
    let days = seconds / 86_400;
    format!("{} {h:02}:{m:02}:{s:02}Z {message}\n", date(days))
}

fn log_line_in(dir: &Path, line: &str) {
    if std::env::args().any(|a| a == "--console") {
        print!("{line}");
    }
    if let Err(error) = ensure_trusted_dir(dir, true) {
        eprintln!("Refusing to write service log in untrusted folder {}: {error}", dir.display());
        return;
    }
    let path = dir.join("service.log");
    let old_path = dir.join("service.old.log");
    let Ok(descriptor) = folder_security_descriptor() else {
        eprintln!("Could not construct security descriptor for service log.");
        return;
    };
    let attributes = security_attributes(descriptor.raw());

    let open_log = || -> io::Result<(OwnedHandle, BY_HANDLE_FILE_INFORMATION)> {
        let handle = open_file_no_reparse(
            &path,
            FILE_APPEND_DATA.0 | FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0 | SYNCHRONIZE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            Some(&attributes),
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
        )?;
        let info = verify_file_handle(handle.raw())?;
        Ok((handle, info))
    };

    let (mut handle, info) = match open_log() {
        Ok(result) => result,
        Err(error) => {
            eprintln!("Refusing to append to {}: {error}", path.display());
            return;
        }
    };

    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if size > LOG_LIMIT {
        drop(handle);
        if let Err(error) = verify_existing_file_if_present(&old_path) {
            eprintln!("Refusing to rotate log over untrusted {}: {error}", old_path.display());
            return;
        }
        let _ = move_file_replace(&path, &old_path);
        match open_log() {
            Ok((new_handle, _)) => handle = new_handle,
            Err(error) => {
                eprintln!("Refusing to reopen {} after rotation: {error}", path.display());
                return;
            }
        }
    }

    let mut file = handle.into_file();
    let _ = file.write_all(line.as_bytes());
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }

    fn into_file(self) -> File {
        let raw = self.0.0;
        std::mem::forget(self);
        unsafe { File::from_raw_handle(raw) }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct LocalSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl LocalSecurityDescriptor {
    fn raw(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }
}

impl Drop for LocalSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
}

fn wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn win32_io_error(error: windows::core::Error) -> io::Error {
    WIN32_ERROR::from_error(&error).map_or_else(
        || io::Error::from_raw_os_error(error.code().0),
        |code| io::Error::from_raw_os_error(code.0 as i32),
    )
}

fn folder_security_descriptor() -> io::Result<LocalSecurityDescriptor> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(FOLDER_SDDL, SDDL_REVISION_1, &mut descriptor, None)
            .map_err(win32_io_error)?;
    }
    Ok(LocalSecurityDescriptor(descriptor))
}

fn security_attributes(descriptor: PSECURITY_DESCRIPTOR) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    }
}

fn well_known_sid(kind: WELL_KNOWN_SID_TYPE) -> io::Result<[u8; SECURITY_MAX_SID_SIZE as usize]> {
    let mut buffer = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = buffer.len() as u32;
    unsafe {
        CreateWellKnownSid(kind, None, Some(PSID(buffer.as_mut_ptr().cast::<c_void>())), &mut size)
            .map_err(win32_io_error)?;
    }
    Ok(buffer)
}

fn is_privileged_sid(sid: PSID) -> io::Result<bool> {
    if sid.0.is_null() {
        return Ok(false);
    }
    let mut system = well_known_sid(WinLocalSystemSid)?;
    let mut admins = well_known_sid(WinBuiltinAdministratorsSid)?;
    let system_sid = PSID(system.as_mut_ptr().cast::<c_void>());
    let admins_sid = PSID(admins.as_mut_ptr().cast::<c_void>());
    unsafe { Ok(EqualSid(sid, system_sid).is_ok() || EqualSid(sid, admins_sid).is_ok()) }
}

fn dacl_is_hardened(sd: PSECURITY_DESCRIPTOR, dacl: *const ACL) -> io::Result<bool> {
    if dacl.is_null() {
        return Ok(false);
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    unsafe {
        GetSecurityDescriptorControl(sd, &mut control, &mut revision).map_err(win32_io_error)?;
    }
    if (control & SE_DACL_PROTECTED.0) == 0 {
        return Ok(false);
    }

    let mut info = ACL_SIZE_INFORMATION::default();
    unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast::<c_void>(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
        .map_err(win32_io_error)?;
    }

    for index in 0..info.AceCount {
        let mut ace_ptr = std::ptr::null_mut();
        unsafe {
            GetAce(dacl, index, &mut ace_ptr).map_err(win32_io_error)?;
        }
        let header = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
        match header.AceType {
            ACCESS_DENIED_ACE_TYPE => {}
            ACCESS_ALLOWED_ACE_TYPE => {
                let ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
                let sid = PSID((&raw const ace.SidStart).cast_mut().cast::<c_void>());
                if !is_privileged_sid(sid)? && (ace.Mask & !SAFE_NON_ADMIN_MASK) != 0 {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn apply_hardened_dacl(handle: HANDLE) -> io::Result<()> {
    let descriptor = folder_security_descriptor()?;
    let mut dacl_present = false.into();
    let mut dacl_defaulted = false.into();
    let mut p_dacl: *mut ACL = std::ptr::null_mut();
    unsafe {
        GetSecurityDescriptorDacl(descriptor.raw(), &mut dacl_present, &mut p_dacl, &mut dacl_defaulted)
            .map_err(win32_io_error)?;
    }
    if !dacl_present.as_bool() || p_dacl.is_null() {
        return Err(io::Error::other("Hardened security descriptor has no DACL"));
    }
    let status = unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(p_dacl),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    Ok(())
}

/// Ensures `dir` is a real directory (not a reparse point), owned by `SYSTEM` or
/// `BUILTIN\Administrators`, with a protected DACL granting write access only to those
/// privileged principals.
fn ensure_trusted_dir(dir: &Path, create_if_missing: bool) -> io::Result<()> {
    let wide = wide_null(dir);
    if create_if_missing {
        let descriptor = folder_security_descriptor()?;
        let attributes = security_attributes(descriptor.raw());
        let created = unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&attributes)) };
        if let Err(error) = created {
            let code = error.code();
            if code != ERROR_ALREADY_EXISTS.to_hresult() {
                return Err(win32_io_error(error));
            }
        }
    }

    let open = |access: u32| -> windows::core::Result<OwnedHandle> {
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )?
        };
        Ok(OwnedHandle(handle))
    };

    let (handle, can_write_dac) = match open(READ_CONTROL.0 | WRITE_DAC.0) {
        Ok(handle) => (handle, true),
        Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            (open(READ_CONTROL.0).map_err(win32_io_error)?, false)
        }
        Err(error)
            if error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || error.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            return Err(io::Error::new(ErrorKind::NotFound, "DualLink data directory does not exist"));
        }
        Err(error) => return Err(win32_io_error(error)),
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(handle.raw(), &mut info).map_err(win32_io_error)?;
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("Refusing to use reparse point directory {}", dir.display()),
        ));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("Expected directory at {}", dir.display()),
        ));
    }

    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let status = unsafe {
        GetSecurityInfo(
            handle.raw(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut sd),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let _sd_guard = LocalSecurityDescriptor(sd);

    if !is_privileged_sid(owner)? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("Directory {} is not owned by SYSTEM or Administrators", dir.display()),
        ));
    }

    if !dacl_is_hardened(sd, dacl)? {
        if !can_write_dac {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("Directory {} does not have a protected privileged DACL", dir.display()),
            ));
        }
        // Upgrade path: the directory is already owned by SYSTEM or Administrators and is
        // not a reparse point, so harden its DACL in place on the verified handle.
        apply_hardened_dacl(handle.raw())?;
    }

    Ok(())
}

fn open_file_no_reparse(
    path: &Path,
    access: u32,
    share: windows::Win32::Storage::FileSystem::FILE_SHARE_MODE,
    attributes: Option<&SECURITY_ATTRIBUTES>,
    disposition: windows::Win32::Storage::FileSystem::FILE_CREATION_DISPOSITION,
    flags: u32,
) -> io::Result<OwnedHandle> {
    let wide = wide_null(path);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            access,
            share,
            attributes.map(|a| a as *const SECURITY_ATTRIBUTES),
            disposition,
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(flags),
            None,
        )
    };
    match handle {
        Ok(h) => Ok(OwnedHandle(h)),
        Err(error)
            if error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || error.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            Err(io::Error::new(ErrorKind::NotFound, format!("File not found: {}", path.display())))
        }
        Err(error) => Err(win32_io_error(error)),
    }
}

fn verify_file_handle(handle: HANDLE) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(handle, &mut info).map_err(win32_io_error)?;
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Target file is a reparse point"));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Target path is a directory"));
    }

    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0 as i32));
    }
    let _sd_guard = LocalSecurityDescriptor(sd);

    if !is_privileged_sid(owner)? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Target file is not owned by SYSTEM or Administrators",
        ));
    }
    Ok(info)
}

fn verify_existing_file_if_present(path: &Path) -> io::Result<()> {
    match open_file_no_reparse(
        path,
        READ_CONTROL.0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        None,
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT.0,
    ) {
        Ok(handle) => {
            verify_file_handle(handle.raw())?;
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn move_file_replace(from: &Path, to: &Path) -> io::Result<()> {
    let from_wide = wide_null(from);
    let to_wide = wide_null(to);
    unsafe {
        MoveFileExW(PCWSTR(from_wide.as_ptr()), PCWSTR(to_wide.as_ptr()), MOVEFILE_REPLACE_EXISTING)
            .map_err(win32_io_error)
    }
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
    use super::*;
    use std::fs;
    use std::os::windows::fs::symlink_file;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinUsersSid,
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_OWNER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "duallink-store-test-{}-{}-{id}",
            std::process::id(),
            label
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp test root");
        root
    }

    fn current_token_user_sid() -> Vec<u8> {
        let mut token = HANDLE::default();
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).expect("OpenProcessToken");
        }
        let _token_guard = OwnedHandle(token);
        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        let mut buffer = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast::<c_void>()),
                needed,
                &mut needed,
            )
            .expect("GetTokenInformation");
        }
        let user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
        let mut sid_len = 0usize;
        // Copy SID bytes via RtlLengthSid equivalent (header 8 bytes + 4 * SubAuthorityCount).
        let sid_bytes = user.User.Sid.0.cast::<u8>();
        if !sid_bytes.is_null() {
            let sub_auth_count = unsafe { *sid_bytes.add(1) } as usize;
            sid_len = 8 + 4 * sub_auth_count;
        }
        unsafe { std::slice::from_raw_parts(sid_bytes, sid_len) }.to_vec()
    }

    fn running_with_privileged_default_owner() -> bool {
        let root = temp_root("priv-probe");
        let probe = root.join("DualLink");
        let ok = ensure_trusted_dir(&probe, true).is_ok();
        let _ = fs::remove_dir_all(&root);
        ok
    }

    #[test]
    fn dates_are_right() {
        assert_eq!(super::date(0), "1970-01-01");
        assert_eq!(super::date(20_774), "2026-11-17");
        assert_eq!(super::date(19_782), "2024-02-29");
    }

    #[test]
    fn hardened_sddl_passes_dacl_check() {
        let sd = folder_security_descriptor().expect("valid folder SDDL");
        let mut present = false.into();
        let mut defaulted = false.into();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        unsafe {
            GetSecurityDescriptorDacl(sd.raw(), &mut present, &mut dacl, &mut defaulted)
                .expect("GetSecurityDescriptorDacl");
        }
        assert!(present.as_bool());
        assert!(dacl_is_hardened(sd.raw(), dacl).expect("dacl check"));
    }

    #[test]
    fn save_and_log_reject_directory_junction() {
        let root = temp_root("junction");
        let target = root.join("target");
        let link = root.join("DualLink");
        fs::create_dir_all(&target).expect("create junction target");

        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J must succeed");

        let err = save_in(&link, &Config::default()).expect_err("save must reject directory junction");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(!target.join("config.json").exists());
        assert!(!target.join("config.json.tmp").exists());

        log_in(&link, "should not cross junction");
        assert!(!target.join("service.log").exists());

        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_flush_is_answered_after_the_lines_before_it_are_written() {
        if !running_with_privileged_default_owner() {
            return;
        }
        let root = temp_root("flush");
        let dir = root.join("DualLink");
        let (send, receive) = mpsc::sync_channel(LOG_QUEUE);
        let written = dir.clone();
        let writer = std::thread::spawn(move || write_log(receive, &written));
        for n in 0..50 {
            send.send(LogWork::Line(log_line(&format!("line {n}")))).unwrap();
        }
        let (done, finished) = mpsc::sync_channel(1);
        send.send(LogWork::Flush(done)).unwrap();
        finished.recv_timeout(Duration::from_secs(10)).expect("flush is answered");
        let text = fs::read_to_string(dir.join("service.log")).unwrap();
        assert_eq!(text.lines().count(), 50);
        assert!(text.ends_with("line 49\n"));
        drop(send);
        writer.join().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_moves_an_untrusted_folder_aside() {
        if !running_with_privileged_default_owner() {
            return;
        }
        let root = temp_root("aside");
        let target = root.join("target");
        let dir = root.join("DualLink");
        fs::create_dir_all(&target).expect("create junction target");
        fs::write(target.join("keep.txt"), "untouched").expect("seed target");
        let status = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&dir).arg(&target).status().expect("invoke mklink /J");
        assert!(status.success(), "mklink /J must succeed");

        prepare_folder_at(&dir).expect("setup must recover");
        assert!(save_in(&dir, &Config::default()).is_ok(), "settings can be saved again");
        assert!(dir.join("service.log").exists());
        assert_eq!(fs::read_to_string(target.join("keep.txt")).unwrap(), "untouched");
        assert!(!target.join("config.json").exists());

        for entry in fs::read_dir(&root).unwrap().flatten() {
            if entry.file_name().to_string_lossy().contains("untrusted") {
                let _ = fs::remove_dir(entry.path());
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_and_log_reject_directory_owned_by_non_privileged_user() {
        let mut user_sid = current_token_user_sid();
        if is_privileged_sid(PSID(user_sid.as_mut_ptr().cast::<c_void>())).unwrap_or(false) {
            // Running literally as SYSTEM: cannot drop owner to a non-privileged TokenUser.
            return;
        }

        let root = temp_root("untrusted-owner");
        let dir = root.join("DualLink");
        fs::create_dir_all(&dir).expect("create dir");

        let wide = wide_null(&dir);
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                READ_CONTROL.0 | WRITE_OWNER.0 | WRITE_DAC.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .expect("open test dir")
        };
        let handle = OwnedHandle(handle);
        let status = unsafe {
            SetSecurityInfo(
                handle.raw(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(PSID(user_sid.as_mut_ptr().cast::<c_void>())),
                None,
                None,
                None,
            )
        };
        assert_eq!(status, ERROR_SUCCESS, "setting owner to current TokenUser should succeed");
        drop(handle);

        let err = save_in(&dir, &Config::default()).expect_err("save must refuse untrusted owner");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(!dir.join("config.json").exists());

        log_in(&dir, "should not write to untrusted owner dir");
        assert!(!dir.join("service.log").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_and_log_reject_file_symlinks() {
        if !running_with_privileged_default_owner() {
            return;
        }
        let root = temp_root("file-symlink");
        let dir = root.join("DualLink");
        ensure_trusted_dir(&dir, true).expect("create trusted dir");

        let outside_config = root.join("outside-config.txt");
        let outside_tmp = root.join("outside-tmp.txt");
        let outside_log = root.join("outside-log.txt");
        fs::write(&outside_config, "untouched-config").expect("seed outside config");
        fs::write(&outside_tmp, "untouched-tmp").expect("seed outside tmp");
        fs::write(&outside_log, "untouched-log").expect("seed outside log");

        let config_link = dir.join("config.json");
        let tmp_link = dir.join("config.json.tmp");
        let log_link = dir.join("service.log");
        if symlink_file(&outside_tmp, &tmp_link).is_err() || symlink_file(&outside_log, &log_link).is_err() {
            let _ = fs::remove_dir_all(&root);
            return;
        }

        let err = save_in(&dir, &Config::default()).expect_err("save must reject config.json.tmp symlink");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&outside_tmp).unwrap(), "untouched-tmp");

        fs::remove_file(&tmp_link).expect("remove tmp symlink");
        symlink_file(&outside_config, &config_link).expect("create config.json symlink");

        let err = save_in(&dir, &Config::default()).expect_err("save must reject config.json symlink");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&outside_config).unwrap(), "untouched-config");

        log_in(&dir, "should not write through service.log symlink");
        assert_eq!(fs::read_to_string(&outside_log).unwrap(), "untouched-log");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn service_log_allows_readonly_access_for_standard_users() {
        if !running_with_privileged_default_owner() {
            return;
        }
        let root = temp_root("users-readonly");
        let dir = root.join("DualLink");
        log_in(&dir, "hello from service");

        let log_path = dir.join("service.log");
        assert!(log_path.exists());

        let handle = open_file_no_reparse(
            &log_path,
            READ_CONTROL.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT.0,
        )
        .expect("open service.log");

        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let status = unsafe {
            GetSecurityInfo(
                handle.raw(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                Some(&mut sd),
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        let _sd_guard = LocalSecurityDescriptor(sd);
        assert!(dacl_is_hardened(sd, dacl).expect("service.log DACL must be hardened"));

        let mut users = well_known_sid(WinBuiltinUsersSid).expect("BU sid");
        let users_sid = PSID(users.as_mut_ptr().cast::<c_void>());
        let mut info = ACL_SIZE_INFORMATION::default();
        unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast::<c_void>(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
            .expect("GetAclInformation");
        }

        let mut users_mask = 0u32;
        for index in 0..info.AceCount {
            let mut ace_ptr = std::ptr::null_mut();
            unsafe {
                GetAce(dacl, index, &mut ace_ptr).expect("GetAce");
            }
            let header = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
            if header.AceType == ACCESS_ALLOWED_ACE_TYPE {
                let ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
                let sid = PSID((&raw const ace.SidStart).cast_mut().cast::<c_void>());
                if unsafe { EqualSid(sid, users_sid).is_ok() } {
                    users_mask |= ace.Mask;
                }
            }
        }

        assert_ne!(users_mask & FILE_GENERIC_READ.0, 0, "BUILTIN\\Users must be able to read service.log");
        let forbidden = FILE_WRITE_DATA.0
            | FILE_APPEND_DATA.0
            | FILE_WRITE_EA.0
            | FILE_WRITE_ATTRIBUTES.0
            | DELETE.0
            | WRITE_DAC.0
            | WRITE_OWNER.0;
        assert_eq!(users_mask & forbidden, 0, "BUILTIN\\Users must not have write rights on service.log");

        let _ = fs::remove_dir_all(&root);
    }
}

