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

/// Windows Group Policy key whose `Config` string value holds managed config; only administrators can write HKLM
/// (`ConfigDiscovery.registryKey`, 2.6.4 #69529).
pub const REGISTRY_KEY: &str = "HKLM\\SOFTWARE\\Policies\\opencode";

/// The `Config` string of `HKLM\SOFTWARE\Policies\opencode` in the 64-bit registry view, or `None` when it isn't
/// set (`ConfigHost.registryConfig` of the Bun build, which reads it through advapi32 as this does). Nothing outside
/// Windows has the key.
pub fn registry_config() -> Result<Option<String>, String> {
    read_registry_config()
}

#[cfg(windows)]
fn read_registry_config() -> Result<Option<String>, String> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let key = wide("SOFTWARE\\Policies\\opencode");
    let value = wide("Config");
    let flags = RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY;
    let mut size: u32 = 0;
    // SAFETY: the key and value names are NUL-terminated UTF-16; a null data pointer asks for the size only.
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), flags, std::ptr::null_mut(), std::ptr::null_mut(), &mut size)
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(format!("RegGetValueW failed with status {status}"));
    }
    let mut data = vec![0u16; (size as usize).div_ceil(2)];
    let mut read_size = (data.len() * 2) as u32;
    // SAFETY: `data` holds `read_size` bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            flags,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut read_size,
        )
    };
    if read != ERROR_SUCCESS {
        return Err(format!("RegGetValueW failed with status {read}"));
    }
    data.truncate((read_size as usize) / 2);
    let text = String::from_utf16_lossy(&data);
    Ok(Some(text.strip_suffix('\0').unwrap_or(&text).to_string()))
}

#[cfg(not(windows))]
fn read_registry_config() -> Result<Option<String>, String> {
    Ok(None)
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
