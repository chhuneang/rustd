/// Cross-platform process resident memory (RSS / Working Set) reporting.
///
/// Used during long-running imports to monitor bounded memory usage without
/// spawning external processes or adding platform-heavy crate dependencies.
#[cfg(target_os = "linux")]
pub fn current_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

#[cfg(windows)]
pub fn current_rss_bytes() -> Option<u64> {
    use std::ffi::c_void;
    use std::mem::{size_of, MaybeUninit};

    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    // SAFETY: `ProcessMemoryCounters` matches the Win32 `PROCESS_MEMORY_COUNTERS` ABI
    // and `cb` is initialized to the exact struct size before calling `K32GetProcessMemoryInfo`.
    unsafe {
        let mut pmc = MaybeUninit::<ProcessMemoryCounters>::zeroed();
        let cb = size_of::<ProcessMemoryCounters>() as u32;
        (*pmc.as_mut_ptr()).cb = cb;
        let handle = GetCurrentProcess();
        if K32GetProcessMemoryInfo(handle, pmc.as_mut_ptr(), cb) != 0 {
            let pmc = pmc.assume_init();
            Some(pmc.working_set_size as u64)
        } else {
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn current_rss_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_rss_on_supported_platforms() {
        let rss = current_rss_bytes();
        #[cfg(any(target_os = "linux", windows))]
        {
            let bytes = rss.expect("RSS should be reported on Linux and Windows");
            assert!(bytes > 0);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = rss;
        }
    }
}
