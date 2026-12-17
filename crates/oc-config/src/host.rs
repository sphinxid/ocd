//! What managed config reads from the machine rather than the launch environment (`ConfigHost`, 2.5.1 #69132).

/// Windows' own directory (`C:\Windows`), read from the kernel with `GetSystemWindowsDirectoryW`. `%SystemRoot%` and
/// `%windir%` are whatever the launching process set. Elsewhere (and if the call fails) Windows' default directory,
/// as upstream's Node build assumes, rather than trust the environment.
pub fn windows_directory() -> String {
    static DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DIR.get_or_init(|| read_windows_directory().unwrap_or_else(|| "C:\\Windows".into())).clone()
}

#[cfg(windows)]
fn read_windows_directory() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer is valid for `buffer.len()` UTF-16 units.
    let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buffer[..length]))
}

#[cfg(not(windows))]
fn read_windows_directory() -> Option<String> {
    None
}

/// The effective user's account name from the user database (`getpwuid(geteuid())`), never `$USER`; empty when the
/// database has no entry. Only macOS reads it, for the per-user managed preferences.
pub fn user_name() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(read_user_name).clone()
}

#[cfg(unix)]
fn read_user_name() -> String {
    // SAFETY: `getpwuid_r` writes into the buffers given; `pw_name` points into `buffer` while it lives.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let mut buffer = vec![0 as libc::c_char; 16 * 1024];
        let status = libc::getpwuid_r(libc::geteuid(), &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut result);
        if status != 0 || result.is_null() || entry.pw_name.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr(entry.pw_name).to_string_lossy().into_owned()
    }
}

#[cfg(not(unix))]
fn read_user_name() -> String {
    String::new()
}
