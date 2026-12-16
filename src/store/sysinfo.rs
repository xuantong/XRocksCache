use std::path::Path;

#[cfg(unix)]
pub fn detect_total_memory_bytes() -> u64 {
    let Ok(content) = std::fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(val_str) = rest.split_whitespace().next() {
                if let Ok(kib) = val_str.parse::<u64>() {
                    return kib.saturating_mul(1024);
                }
            }
            return 0;
        }
    }
    0
}

#[cfg(unix)]
pub fn detect_disk_free_bytes(dir: &Path) -> u64 {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let target = if dir.as_os_str().is_empty() {
        Path::new("data")
    } else {
        dir
    };
    let _ = std::fs::create_dir_all(target);

    let Ok(c_path) = CString::new(target.as_os_str().as_bytes()) else {
        return 0;
    };
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c_path.as_ptr(), &mut stat) != 0 {
            return 0;
        }
        (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64)
    }
}

#[cfg(windows)]
pub fn detect_total_memory_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) == 0 {
            return 0;
        }
        status.ullTotalPhys
    }
}

#[cfg(windows)]
pub fn detect_disk_free_bytes(dir: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let target = if dir.as_os_str().is_empty() {
        Path::new("data")
    } else {
        dir
    };
    let abs = match std::env::current_dir() {
        Ok(cwd) => cwd.join(target),
        Err(_) => target.to_path_buf(),
    };
    let _ = std::fs::create_dir_all(&abs);

    let wide: Vec<u16> = abs
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_bytes_available: u64 = 0;
    unsafe {
        let ok = GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_bytes_available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if ok == 0 {
            return 0;
        }
    }
    free_bytes_available
}
