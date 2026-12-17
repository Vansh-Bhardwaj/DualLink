//! Process helpers shared by the app and the service.

/// The full Win32 executable path for `pid`, if the process can be opened and queried.
#[cfg(windows)]
pub fn image_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut length) != 0;
        CloseHandle(process);
        if !ok {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..length as usize]))
    }
}

#[cfg(not(windows))]
pub fn image_path(_pid: u32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn non_windows_stub_returns_none() {
        assert_eq!(image_path(std::process::id()), None);
    }

    #[cfg(windows)]
    #[test]
    fn current_process_path_matches_current_exe() {
        let path = image_path(std::process::id()).expect("current process has an image path");
        let exe = std::env::current_exe().unwrap();
        assert!(path.eq_ignore_ascii_case(&exe.to_string_lossy()));
    }
}
