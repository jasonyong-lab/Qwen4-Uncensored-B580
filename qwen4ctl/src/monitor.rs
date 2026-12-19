//! 轻量资源监控：只用 Win32 FFI（GetPerformanceInfo + GlobalMemoryStatusEx + GetProcessMemoryInfo + PDH + 注册表），
//! 不启动子进程、不常驻额外线程，API 调用量级为微秒。
//!
//! 进程内存读取思路取自 Koimsurai/Arke（AGPL-3.0，`crates/platform/src/windows/process.rs::memory_use`），
//! 改为手写 FFI 以保持 qwen4ctl 零额外依赖。

#[derive(Clone, Copy, Default, PartialEq)]
pub struct ResSample {
    pub vram_total_mb: u32,
    pub vram_used_mb: u32,
    pub ram_total_mb: u32,
    pub ram_avail_mb: u32,
    pub mem_load: u32,
    pub commit_total_mb: u32,
    pub commit_avail_mb: u32,
}

impl ResSample {
    pub fn vram_free_mb(&self) -> u32 {
        self.vram_total_mb.saturating_sub(self.vram_used_mb)
    }

    /// 物理内存与系统提交量都可用才算已知；总量为 0 代表采样失败，不是健康。
    pub fn unavailable_inputs(&self, check_vram: bool) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.ram_total_mb == 0 { missing.push("RAM"); }
        if self.commit_total_mb == 0 { missing.push("Commit"); }
        if check_vram && !self.vram_known() { missing.push("VRAM"); }
        missing
    }

    pub fn ram_known(&self) -> bool {
        self.ram_total_mb > 0 && self.commit_total_mb > 0
    }

    /// 显卡总量读不到或 PDH 采样失败时 sample() 会把 vram_total_mb 置 0。
    pub fn vram_known(&self) -> bool {
        self.vram_total_mb > 0
    }
}

/// 系统提交余量：来自 PERFORMANCE_INFORMATION 的页数，先防下溢再换算 MiB。
pub fn commit_mib(commit_limit_pages: usize, commit_total_pages: usize, page_size: usize) -> (u32, u32) {
    let bytes_per_mib = 1024u128 * 1024u128;
    let limit_mib = (commit_limit_pages as u128 * page_size as u128) / bytes_per_mib;
    let avail_pages = commit_limit_pages.saturating_sub(commit_total_pages) as u128;
    let avail_mib = (avail_pages * page_size as u128) / bytes_per_mib;
    (
        limit_mib.min(u32::MAX as u128) as u32,
        avail_mib.min(u32::MAX as u128) as u32,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Ok,
    Warn,
    Critical,
}

/// 驻留内存（物理可用 + 提交可用）压力：Warn 连续 2 次触发自动降档，Critical 立即触发。
pub fn ram_pressure(r: &ResSample) -> Pressure {
    if r.ram_total_mb == 0 {
        return Pressure::Ok;
    }
    let has_commit = r.commit_total_mb > 0;
    let crit = r.ram_avail_mb < 512 || (has_commit && r.commit_avail_mb < 512);
    let warn = r.ram_avail_mb < 1024
        || (r.mem_load >= 92 && r.ram_avail_mb < 1536)
        || (has_commit && r.commit_avail_mb < 1024);
    if crit {
        Pressure::Critical
    } else if warn {
        Pressure::Warn
    } else {
        Pressure::Ok
    }
}

/// 显存压力：Warn 连续 2 次触发降专家缓存，Critical 立即触发。
pub fn vram_pressure(r: &ResSample) -> Pressure {
    if r.vram_total_mb == 0 {
        return Pressure::Ok;
    }
    let free = r.vram_free_mb();
    if free < 256 {
        Pressure::Critical
    } else if free < 512 {
        Pressure::Warn
    } else {
        Pressure::Ok
    }
}

/// 指定进程的内存（MB）：工作集 / 私有提交，另含峰值。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcMem {
    pub peak_ws_mb: u32,
    pub ws_mb: u32,
    pub peak_private_mb: u32,
    pub private_mb: u32,
}

#[cfg(windows)]
mod win {
    use super::{ProcMem, ResSample};
    use std::ffi::c_void;

    type Hkey = *mut c_void;
    type PdhHandle = *mut c_void;
    const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002usize as Hkey;
    const KEY_READ: u32 = 0x20019;
    const ERROR_NO_MORE_ITEMS: i32 = 259;
    const PDH_MORE_DATA: i32 = 0x8000_07D2u32 as i32;
    const PDH_FMT_DOUBLE: u32 = 0x0000_0200;

    #[repr(C)]
    struct MemoryStatusEx {
        len: u32,
        mem_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page: u64,
        avail_page: u64,
        total_virt: u64,
        avail_virt: u64,
        avail_ext: u64,
    }

    #[repr(C)]
    struct PerformanceInformation {
        cb: u32,
        commit_total: usize,
        commit_limit: usize,
        commit_peak: usize,
        physical_total: usize,
        physical_available: usize,
        system_cache: usize,
        kernel_total: usize,
        kernel_paged: usize,
        kernel_nonpaged: usize,
        page_size: usize,
        handle_count: u32,
        process_count: u32,
        thread_count: u32,
    }

    // PERFORMANCE_INFORMATION in the Windows SDK includes four cache/pool fields before PageSize.
    const _: () = assert!(std::mem::size_of::<PerformanceInformation>() == if usize::BITS == 64 { 104 } else { 56 });

    #[repr(C)]
    struct PdhFmtItem {
        name: *mut u16,
        status: u32,
        _pad: u32,
        value: f64,
    }

    #[repr(C)]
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

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    const TH32CS_SNAPPROCESS: u32 = 0x2;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const PROCESS_VM_READ: u32 = 0x0010;

    extern "system" {
        fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
        fn K32GetPerformanceInfo(info: *mut PerformanceInformation, cb: u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn RegOpenKeyExW(hkey: Hkey, sub: *const u16, opt: u32, sam: u32, out: *mut Hkey) -> i32;
        fn RegEnumKeyExW(
            hkey: Hkey,
            idx: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            ft: *mut c_void,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            name: *const u16,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
        fn PdhOpenQueryW(data: *const u16, user: usize, query: *mut PdhHandle) -> i32;
        fn PdhAddEnglishCounterW(
            query: PdhHandle,
            path: *const u16,
            user: usize,
            counter: *mut PdhHandle,
        ) -> i32;
        fn PdhCollectQueryData(query: PdhHandle) -> i32;
        fn PdhGetFormattedCounterArrayW(
            counter: PdhHandle,
            fmt: u32,
            buf_size: *mut u32,
            item_count: *mut u32,
            buf: *mut u8,
        ) -> i32;
        fn PdhCloseQuery(query: PdhHandle) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 读取指定进程内存（工作集 + 私有提交，基于 GetProcessMemoryInfo，不启子进程）。
    pub fn process_memory(pid: u32) -> Option<ProcMem> {
        let own = pid == std::process::id();
        let handle = if own {
            unsafe { GetCurrentProcess() }
        } else {
            let h = unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid)
            };
            if h.is_null() {
                unsafe {
                    OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid)
                }
            } else {
                h
            }
        };
        if handle.is_null() {
            return None;
        }
        let cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let mut c = ProcessMemoryCounters {
            cb,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
        };
        let ok = unsafe { K32GetProcessMemoryInfo(handle, &mut c, cb) } != 0;
        if !own {
            unsafe {
                CloseHandle(handle);
            }
        }
        if !ok {
            return None;
        }
        let to_mb = |bytes: usize| (bytes / (1024 * 1024)) as u32;
        Some(ProcMem {
            peak_ws_mb: to_mb(c.peak_working_set_size),
            ws_mb: to_mb(c.working_set_size),
            peak_private_mb: to_mb(c.peak_pagefile_usage),
            private_mb: to_mb(c.pagefile_usage),
        })
    }

    /// 按镜像名查找进程 PID（Toolhelp32 快照，不启 tasklist 子进程）。
    pub fn find_process_pid(exe: &str) -> Option<u32> {
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap.is_null() || snap == (-1isize as *mut c_void) {
                return None;
            }
            let mut entry: ProcessEntry32W = std::mem::zeroed();
            entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
            let mut found = None;
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let len = entry
                        .sz_exe_file
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.sz_exe_file.len());
                    let name = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
                    if name.eq_ignore_ascii_case(exe) {
                        found = Some(entry.th32_process_id);
                        break;
                    }
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            found
        }
    }

    /// 从注册表读显卡总显存（字节）：显示类键下各子键的 qwMemorySize 取最大。
    fn total_vram_bytes() -> u64 {
        let class = wide(
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}",
        );
        let mut root: Hkey = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, class.as_ptr(), 0, KEY_READ, &mut root) } != 0
        {
            return 0;
        }
        let v1 = wide("HardwareInformation.qwMemorySize");
        let v2 = wide("HardwareInformation.MemorySize");
        let mut best = 0u64;
        let mut idx = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let rc = unsafe {
                RegEnumKeyExW(
                    root,
                    idx,
                    name.as_mut_ptr(),
                    &mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc == ERROR_NO_MORE_ITEMS || rc != 0 {
                break;
            }
            idx += 1;
            name[len as usize] = 0;
            let mut sub: Hkey = std::ptr::null_mut();
            if unsafe { RegOpenKeyExW(root, name.as_ptr(), 0, KEY_READ, &mut sub) } != 0 {
                continue;
            }
            for vn in [&v1, &v2] {
                let mut buf = [0u8; 8];
                let mut blen = buf.len() as u32;
                let r = unsafe {
                    RegQueryValueExW(
                        sub,
                        vn.as_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        buf.as_mut_ptr(),
                        &mut blen,
                    )
                };
                if r == 0 && blen >= 4 {
                    let val = if blen >= 8 {
                        u64::from_ne_bytes([buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7]])
                    } else {
                        u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64
                    };
                    // 32 位 MemorySize 在 4GB 处截断，忽略明显偏小的值以免误判总显存
                    if val > best && val >= 1 << 30 {
                        best = val;
                    }
                }
            }
            unsafe {
                RegCloseKey(sub);
            }
        }
        unsafe {
            RegCloseKey(root);
        }
        best
    }

    /// A missing or partially invalid PDH array is unknown, never zero usage.
    /// This preserves the existing aggregate scope; it does not bind an engine GPU.
    fn dedicated_usage_mib(rows: impl Iterator<Item = (u32, f64)>) -> Option<u32> {
        let mut sum = 0.0f64;
        let mut seen = false;
        for (status, bytes) in rows {
            // PDH_CSTATUS_VALID_DATA = 0, PDH_CSTATUS_NEW_DATA = 1.
            if !matches!(status, 0 | 1) || !bytes.is_finite() || bytes < 0.0 {
                return None;
            }
            sum += bytes;
            seen = true;
        }
        let mib = (sum / (1024.0 * 1024.0)).round();
        if !seen || !mib.is_finite() || mib > f64::from(u32::MAX) {
            return None;
        }
        Some(mib as u32)
    }

    #[cfg(test)]
    mod dedicated_usage_tests {
        use super::dedicated_usage_mib;

        fn measure(rows: &[(u32, f64)]) -> Option<u32> {
            dedicated_usage_mib(rows.iter().copied())
        }

        #[test]
        fn no_rows_is_unknown() {
            assert_eq!(measure(&[]), None);
        }

        #[test]
        fn invalid_rows_cannot_become_free_memory() {
            for row in [(0xc0000bb8, 0.0), (0, f64::NAN), (0, -1.0), (0, f64::INFINITY)] {
                assert_eq!(measure(&[row]), None, "bad counter {row:?}");
            }
        }

        #[test]
        fn partial_invalid_array_is_unknown_not_partial_sum() {
            assert_eq!(measure(&[(0, 0.0), (0xc0000bb8, 1.0)]), None);
        }

        #[test]
        fn valid_idle_zero_and_new_nonzero_remain_observable() {
            assert_eq!(measure(&[(0, 0.0)]), Some(0));
            assert_eq!(measure(&[(1, 2.0 * 1024.0 * 1024.0)]), Some(2));
        }

        #[test]
        fn numeric_overflow_is_unknown_not_saturated_to_fake_usage() {
            assert_eq!(measure(&[(0, f64::MAX), (0, f64::MAX)]), None);
        }

        #[test]
        fn valid_whole_samples_keep_original_rounding() {
            let mib = 1024.0 * 1024.0;
            assert_eq!(measure(&[(0, 2.4 * mib), (0, 1.4 * mib)]), Some(4));
        }
    }

    pub struct Monitor {
        query: PdhHandle,
        counter: PdhHandle,
        vram_total_mb: u32,
    }

    impl Monitor {
        pub fn new() -> Self {
            let mut query: PdhHandle = std::ptr::null_mut();
            let mut counter: PdhHandle = std::ptr::null_mut();
            let ok = unsafe {
                PdhOpenQueryW(std::ptr::null(), 0, &mut query) == 0
                    && PdhAddEnglishCounterW(
                        query,
                        wide(r"\GPU Adapter Memory(*)\Dedicated Usage").as_ptr(),
                        0,
                        &mut counter,
                    ) == 0
            };
            if !ok {
                query = std::ptr::null_mut();
                counter = std::ptr::null_mut();
            }
            let total = (total_vram_bytes() / (1024 * 1024)) as u32;
            Self {
                query,
                counter,
                vram_total_mb: total,
            }
        }

        fn vram_used_mb(&self) -> Option<u32> {
            if self.query.is_null() || self.counter.is_null() {
                return None;
            }
            unsafe {
                if PdhCollectQueryData(self.query) != 0 {
                    return None;
                }
                let mut buf_size = 0u32;
                let mut count = 0u32;
                let status = PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut buf_size,
                    &mut count,
                    std::ptr::null_mut(),
                );
                if status != PDH_MORE_DATA || buf_size == 0 {
                    return None;
                }
                let words = (buf_size as usize + 7) / 8 + 2;
                let mut buf = vec![0u64; words];
                let mut count2 = 0u32;
                let r = PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut buf_size,
                    &mut count2,
                    buf.as_mut_ptr() as *mut u8,
                );
                if r != 0 {
                    return None;
                }
                let item_size = std::mem::size_of::<PdhFmtItem>();
                let used_bytes = buf_size as usize;
                if used_bytes > buf.len() * std::mem::size_of::<u64>()
                    || count2 as usize > used_bytes / item_size
                {
                    return None;
                }
                let base = buf.as_ptr() as *const u8;
                dedicated_usage_mib((0..count2 as usize).map(|i| {
                    let p = base.add(i * item_size) as *const PdhFmtItem;
                    let item = std::ptr::read_unaligned(p);
                    (item.status, item.value)
                }))
            }
        }

        pub fn sample(&self) -> ResSample {
            let mut ms = MemoryStatusEx {
                len: std::mem::size_of::<MemoryStatusEx>() as u32,
                mem_load: 0,
                total_phys: 0,
                avail_phys: 0,
                total_page: 0,
                avail_page: 0,
                total_virt: 0,
                avail_virt: 0,
                avail_ext: 0,
            };
            let (ram_total, ram_avail, load) = unsafe {
                if GlobalMemoryStatusEx(&mut ms) != 0 {
                    (
                        (ms.total_phys / (1024 * 1024)) as u32,
                        (ms.avail_phys / (1024 * 1024)) as u32,
                        ms.mem_load,
                    )
                } else {
                    (0, 0, 0)
                }
            };
            let mut pi = PerformanceInformation {
                cb: std::mem::size_of::<PerformanceInformation>() as u32,
                commit_total: 0,
                commit_limit: 0,
                commit_peak: 0,
                physical_total: 0,
                physical_available: 0,
                system_cache: 0,
                kernel_total: 0,
                kernel_paged: 0,
                kernel_nonpaged: 0,
                page_size: 0,
                handle_count: 0,
                process_count: 0,
                thread_count: 0,
            };
            let (commit_limit_mb, commit_avail_mb) = unsafe {
                if K32GetPerformanceInfo(&mut pi, pi.cb) != 0 && pi.page_size > 0 {
                    super::commit_mib(pi.commit_limit, pi.commit_total, pi.page_size)
                } else {
                    (0, 0)
                }
            };
            let used = self.vram_used_mb();
            ResSample {
                vram_total_mb: if used.is_some() { self.vram_total_mb } else { 0 },
                vram_used_mb: used.unwrap_or(0),
                ram_total_mb: ram_total,
                ram_avail_mb: ram_avail,
                mem_load: load,
                commit_total_mb: commit_limit_mb,
                commit_avail_mb,
            }
        }
    }

    impl Drop for Monitor {
        fn drop(&mut self) {
            if !self.query.is_null() {
                unsafe {
                    PdhCloseQuery(self.query);
                }
            }
        }
    }
}

#[cfg(windows)]
pub use win::{find_process_pid, process_memory, Monitor};

#[cfg(not(windows))]
pub fn process_memory(_pid: u32) -> Option<ProcMem> {
    None
}
#[cfg(not(windows))]
pub fn find_process_pid(_exe: &str) -> Option<u32> {
    None
}
#[cfg(not(windows))]
pub struct Monitor;
#[cfg(not(windows))]
impl Monitor {
    pub fn new() -> Self {
        Self
    }
    pub fn sample(&self) -> ResSample {
        ResSample::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ram_avail: u32, load: u32, commit_avail: u32) -> ResSample {
        ResSample {
            ram_total_mb: 32768,
            ram_avail_mb: ram_avail,
            mem_load: load,
            commit_total_mb: 52000,
            commit_avail_mb: commit_avail,
            vram_total_mb: 12288,
            vram_used_mb: 11776,
        }
    }

    #[test]
    fn ram_pressure_thresholds() {
        assert_eq!(ram_pressure(&sample(4096, 60, 8192)), Pressure::Ok);
        assert_eq!(ram_pressure(&sample(1000, 80, 8192)), Pressure::Warn);
        assert_eq!(ram_pressure(&sample(1400, 94, 8192)), Pressure::Warn);
        assert_eq!(ram_pressure(&sample(4096, 60, 800)), Pressure::Warn);
        assert_eq!(ram_pressure(&sample(500, 60, 8192)), Pressure::Critical);
        assert_eq!(ram_pressure(&sample(4096, 60, 400)), Pressure::Critical);
        assert_eq!(ram_pressure(&ResSample::default()), Pressure::Ok);
    }

    #[cfg(windows)]
    #[test]
    fn reads_own_process_memory() {
        let m = process_memory(std::process::id()).expect("GetProcessMemoryInfo");
        assert!(m.ws_mb > 0, "working set should be non-zero: {m:?}");
    }

    #[test]
    fn commit_availability_uses_pages_without_underflow() {
        let mib = 1024 * 1024usize;
        assert_eq!(commit_mib(52000 * mib / 4096, 44000 * mib / 4096, 4096), (52000, 8000));
        assert_eq!(commit_mib(100, 200, 4096), (0, 0));
        // 大页数乘页大小用 u128，不溢出 u64/usize
        let (limit, avail) = commit_mib(usize::MAX, usize::MAX / 2, 4096);
        assert!(limit > 0 && avail > 0);
    }

    #[test]
    fn unknown_totals_are_not_known() {
        assert!(!ResSample::default().ram_known());
        assert!(!ResSample::default().vram_known());
        let ok = ResSample {
            ram_total_mb: 32768,
            ram_avail_mb: 4096,
            mem_load: 50,
            commit_total_mb: 52000,
            commit_avail_mb: 8000,
            vram_total_mb: 12288,
            vram_used_mb: 11000,
        };
        assert!(ok.ram_known() && ok.vram_known());
    }

    #[test]
    fn vram_pressure_thresholds() {
        // vram_total 12288, used 11776 => free 512 => Ok
        assert_eq!(vram_pressure(&sample(4096, 60, 8192)), Pressure::Ok);
        let mut r = sample(4096, 60, 8192);
        r.vram_used_mb = 11900; // free 388 => Warn
        assert_eq!(vram_pressure(&r), Pressure::Warn);
        r.vram_used_mb = 12100; // free 188 => Critical
        assert_eq!(vram_pressure(&r), Pressure::Critical);
        assert_eq!(vram_pressure(&ResSample::default()), Pressure::Ok);
    }
}
