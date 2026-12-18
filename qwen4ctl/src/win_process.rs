//! Win10+ process metrics and name lookup. No dependencies beyond std and Kernel32.
#![cfg(windows)]

use std::{ffi::{c_void, OsStr}, io, mem::size_of, os::windows::ffi::OsStrExt};

#[derive(Debug, PartialEq, Eq)]
pub struct MemoryBytes {
    pub working_set_bytes: usize,
    pub peak_working_set_bytes: usize,
    /// Current private commit charge; not bytes written to disk.
    pub pagefile_bytes: usize,
    /// Peak private commit charge over the process lifetime.
    pub peak_pagefile_bytes: usize,
}

pub fn query_memory(pid: u32) -> Option<MemoryBytes> {
    query(&Win32, pid)
}

/// Matches the snapshot executable basename, not a path, using Windows ordinal
/// case-insensitive comparison. Ok(empty) is distinct from a failed snapshot/walk.
pub fn matching_pids(executable: &OsStr) -> io::Result<Vec<u32>> {
    let name = executable.encode_wide().collect::<Vec<_>>();
    scan(&Win32, &name)
}

const MAX_PATH: usize = 260;
const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x0000_1000;
const ERROR_NO_MORE_FILES: i32 = 18;
const CSTR_EQUAL: i32 = 2;
type Handle = *mut c_void;
const INVALID_HANDLE_VALUE: Handle = (-1_isize) as Handle;

#[repr(C)]
#[derive(Default)]
struct NativeMemory {
    bytes: u32,
    page_faults: u32,
    peak_working_set: usize,
    working_set: usize,
    peak_paged_pool: usize,
    paged_pool: usize,
    peak_nonpaged_pool: usize,
    nonpaged_pool: usize,
    pagefile: usize,
    peak_pagefile: usize,
    private_commit: usize,
}

#[repr(C)]
struct ProcessEntry {
    bytes: u32,
    unused_usage: u32,
    pid: u32,
    unused_heap_id: usize,
    unused_module_id: u32,
    threads: u32,
    parent_pid: u32,
    base_priority: i32,
    unused_flags: u32,
    name: [u16; MAX_PATH],
}

#[cfg(target_pointer_width = "64")]
const _: [(); 80] = [(); size_of::<NativeMemory>()];
#[cfg(target_pointer_width = "64")]
const _: [(); 568] = [(); size_of::<ProcessEntry>()];
#[cfg(target_pointer_width = "32")]
const _: [(); 44] = [(); size_of::<NativeMemory>()];
#[cfg(target_pointer_width = "32")]
const _: [(); 556] = [(); size_of::<ProcessEntry>()];

impl ProcessEntry {
    fn empty() -> Self {
        Self {
            bytes: size_of::<Self>() as u32,
            unused_usage: 0, pid: 0, unused_heap_id: 0, unused_module_id: 0,
            threads: 0, parent_pid: 0, base_priority: 0, unused_flags: 0,
            name: [0; MAX_PATH],
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn K32GetProcessMemoryInfo(handle: Handle, counters: *mut NativeMemory, bytes: u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn CompareStringOrdinal(
        lhs: *const u16, lhs_len: i32, rhs: *const u16, rhs_len: i32, ignore_case: i32,
    ) -> i32;
}

trait Backend {
    type Handle: Copy;
    fn open(&self, pid: u32) -> Option<Self::Handle>;
    fn snapshot(&self) -> io::Result<Self::Handle>;
    fn close(&self, handle: Self::Handle);
    fn memory(&self, handle: Self::Handle) -> Option<MemoryBytes>;
    fn entry(&self, handle: Self::Handle, first: bool) -> io::Result<Option<ProcessEntry>>;
    fn eq_name(&self, lhs: &[u16], rhs: &[u16]) -> io::Result<bool>;
}

struct Owned<'a, B: Backend>(&'a B, B::Handle);
impl<B: Backend> Drop for Owned<'_, B> {
    fn drop(&mut self) {
        self.0.close(self.1);
    }
}

fn query<B: Backend>(backend: &B, pid: u32) -> Option<MemoryBytes> {
    if pid == 0 {
        return None;
    }
    let handle = Owned(backend, backend.open(pid)?);
    backend.memory(handle.1)
}

fn scan<B: Backend>(backend: &B, name: &[u16]) -> io::Result<Vec<u32>> {
    // No path or alternate data stream, embedded NUL, or wildcard syntax.
    if name.is_empty() || name.len() >= MAX_PATH
        || name.iter().any(|&c| [0, 47, 92, 58, 42, 63].contains(&c))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected executable basename"));
    }
    let handle = Owned(backend, backend.snapshot()?);
    let mut first = true;
    let mut matches = Vec::new();
    while let Some(row) = backend.entry(handle.1, first)? {
        first = false;
        if row.pid == 0 {
            continue;
        }
        let end = row.name.iter().position(|&unit| unit == 0).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "unterminated executable filename")
        })?;
        if end != 0 && backend.eq_name(name, &row.name[..end])? {
            matches.push(row.pid);
        }
    }
    matches.sort_unstable();
    matches.dedup();
    Ok(matches)
}

struct Win32;

impl Backend for Win32 {
    type Handle = Handle;

    fn open(&self, pid: u32) -> Option<Handle> {
        // SAFETY: scalar inputs only. The successful result is owned and not inheritable.
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() { None } else { Some(h) }
    }

    fn snapshot(&self) -> io::Result<Handle> {
        // SAFETY: process-only snapshot; zero PID ignored for this flag.
        let h = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(h) }
    }

    fn close(&self, handle: Handle) {
        // SAFETY: Owned drops only handles acquired by this backend, exactly once.
        unsafe { CloseHandle(handle); }
    }

    fn memory(&self, handle: Handle) -> Option<MemoryBytes> {
        let bytes = size_of::<NativeMemory>() as u32;
        let mut data = NativeMemory { bytes, ..NativeMemory::default() };
        // SAFETY: handle is kept open by Owned; data is writable, correctly sized/aligned.
        if unsafe { K32GetProcessMemoryInfo(handle, &mut data, bytes) } == 0 {
            return None;
        }
        Some(MemoryBytes {
            working_set_bytes: data.working_set,
            peak_working_set_bytes: data.peak_working_set,
            pagefile_bytes: data.pagefile,
            peak_pagefile_bytes: data.peak_pagefile,
        })
    }

    fn entry(&self, handle: Handle, first: bool) -> io::Result<Option<ProcessEntry>> {
        let mut entry = ProcessEntry::empty();
        // SAFETY: Owned keeps a valid snapshot; size field and writable storage initialized.
        let ok = unsafe {
            if first { Process32FirstW(handle, &mut entry) } else { Process32NextW(handle, &mut entry) }
        };
        if ok != 0 {
            return Ok(Some(entry));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NO_MORE_FILES) { Ok(None) } else { Err(error) }
    }

    fn eq_name(&self, lhs: &[u16], rhs: &[u16]) -> io::Result<bool> {
        // SAFETY: scan passes nonempty slices of <= MAX_PATH units; explicit lengths
        // keep reads within their bounds. Win32 TRUE is 1.
        let cmp = unsafe { CompareStringOrdinal(lhs.as_ptr(), lhs.len() as i32, rhs.as_ptr(), rhs.len() as i32, 1) };
        if cmp == 0 { Err(io::Error::last_os_error()) } else { Ok(cmp == CSTR_EQUAL) }
    }
}


/// Return the first matching nonzero PID in the order returned by Toolhelp.
///
/// ASCII A-Z alone folds to a-z. Non-ASCII UTF-16 units must agree exactly.
/// Ok(None) means the snapshot ended without a match. An error encountered before
/// finding a match is returned; entries after the first match are never read.
pub fn first_matching_pid_ascii(executable: &OsStr) -> io::Result<Option<u32>> {
    let name = executable.encode_wide().collect::<Vec<_>>();
    scan_first_ascii(&Win32, &name)
}

fn scan_first_ascii<B: Backend>(backend: &B, name: &[u16]) -> io::Result<Option<u32>> {
    if name.is_empty() || name.len() >= MAX_PATH
        || name.iter().any(|&c| [0, 47, 92, 58, 42, 63].contains(&c))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected executable basename"));
    }
    let handle = Owned(backend, backend.snapshot()?);
    let mut first = true;
    while let Some(row) = backend.entry(handle.1, first)? {
        first = false;
        if row.pid == 0 {
            continue;
        }
        let end = row.name.iter().position(|&unit| unit == 0).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "unterminated executable filename")
        })?;
        if ascii_eq_wide(name, &row.name[..end]) {
            return Ok(Some(row.pid));
        }
    }
    Ok(None)
}

fn ascii_eq_wide(lhs: &[u16], rhs: &[u16]) -> bool {
    fn fold(unit: u16) -> u16 {
        match unit {
            0x41..=0x5A => unit + 0x20,
            _ => unit,
        }
    }
    lhs.iter().copied().map(fold).eq(rhs.iter().copied().map(fold))
}

#[cfg(test)]
#[path = "win_process_tests.rs"]
mod tests;
