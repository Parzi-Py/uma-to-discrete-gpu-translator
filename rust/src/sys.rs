//! Minimal hand-written Win32 FFI (zero external crates).
//!
//! Placeholder APIs (`VirtualAlloc2`, `MapViewOfFile3`, `UnmapViewOfFile2`) are
//! resolved at runtime from `kernelbase.dll` so the binary still loads on
//! systems that lack them (we then report `PlaceholderApiUnavailable`).
#![allow(non_snake_case, non_camel_case_types, dead_code, clippy::upper_case_acronyms)]

use core::ffi::c_void;
use std::sync::OnceLock;

pub type BOOL = i32;
pub type HANDLE = *mut c_void;
pub type HRESULT = i32;

pub const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;

pub const MEM_COMMIT: u32 = 0x0000_1000;
pub const MEM_RESERVE: u32 = 0x0000_2000;
pub const MEM_RELEASE: u32 = 0x0000_8000;
pub const MEM_PRESERVE_PLACEHOLDER: u32 = 0x0000_0002;
pub const MEM_REPLACE_PLACEHOLDER: u32 = 0x0000_4000;
pub const MEM_RESERVE_PLACEHOLDER: u32 = 0x0004_0000;

pub const PAGE_NOACCESS: u32 = 0x01;
pub const PAGE_READONLY: u32 = 0x02;
pub const PAGE_READWRITE: u32 = 0x04;

pub const FILE_MAP_WRITE: u32 = 0x0002;
pub const INFINITE: u32 = 0xFFFF_FFFF;

pub const STATUS_ACCESS_VIOLATION: i32 = 0xC000_0005u32 as i32;
pub const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
pub const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GUID {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

#[repr(C)]
pub struct EXCEPTION_RECORD {
    pub ExceptionCode: i32,
    pub ExceptionFlags: u32,
    pub ExceptionRecord: *mut EXCEPTION_RECORD,
    pub ExceptionAddress: *mut c_void,
    pub NumberParameters: u32,
    pub ExceptionInformation: [usize; 15],
}

#[repr(C)]
pub struct EXCEPTION_POINTERS {
    pub ExceptionRecord: *mut EXCEPTION_RECORD,
    pub ContextRecord: *mut c_void,
}

#[repr(C)]
pub struct SYSTEM_INFO {
    pub wProcessorArchitecture: u16,
    pub wReserved: u16,
    pub dwPageSize: u32,
    pub lpMinimumApplicationAddress: *mut c_void,
    pub lpMaximumApplicationAddress: *mut c_void,
    pub dwActiveProcessorMask: usize,
    pub dwNumberOfProcessors: u32,
    pub dwProcessorType: u32,
    pub dwAllocationGranularity: u32,
    pub wProcessorLevel: u16,
    pub wProcessorRevision: u16,
}

#[repr(C)]
#[derive(Default)]
pub struct PROCESS_MEMORY_COUNTERS {
    pub cb: u32,
    pub PageFaultCount: u32,
    pub PeakWorkingSetSize: usize,
    pub WorkingSetSize: usize,
    pub QuotaPeakPagedPoolUsage: usize,
    pub QuotaPagedPoolUsage: usize,
    pub QuotaPeakNonPagedPoolUsage: usize,
    pub QuotaNonPagedPoolUsage: usize,
    pub PagefileUsage: usize,
    pub PeakPagefileUsage: usize,
}

pub type VectoredHandler = Option<unsafe extern "system" fn(*mut EXCEPTION_POINTERS) -> i32>;

#[link(name = "kernel32")]
extern "system" {
    pub fn VirtualAlloc(addr: *mut c_void, size: usize, alloc_type: u32, protect: u32) -> *mut c_void;
    pub fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> BOOL;
    pub fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> BOOL;
    pub fn CreateFileMappingW(
        file: HANDLE,
        attrs: *mut c_void,
        protect: u32,
        size_high: u32,
        size_low: u32,
        name: *const u16,
    ) -> HANDLE;
    pub fn MapViewOfFile(mapping: HANDLE, access: u32, off_high: u32, off_low: u32, bytes: usize) -> *mut c_void;
    pub fn UnmapViewOfFile(addr: *const c_void) -> BOOL;
    pub fn CloseHandle(h: HANDLE) -> BOOL;
    pub fn CreateEventW(attrs: *mut c_void, manual_reset: BOOL, initial_state: BOOL, name: *const u16) -> HANDLE;
    pub fn WaitForSingleObject(handle: HANDLE, milliseconds: u32) -> u32;
    pub fn AddVectoredExceptionHandler(first: u32, handler: VectoredHandler) -> *mut c_void;
    pub fn RemoveVectoredExceptionHandler(handle: *mut c_void) -> u32;
    pub fn GetSystemInfo(info: *mut SYSTEM_INFO);
    pub fn GetCurrentProcess() -> HANDLE;
    pub fn GetLastError() -> u32;
    pub fn LoadLibraryA(name: *const u8) -> *mut c_void;
    pub fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    pub fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut PROCESS_MEMORY_COUNTERS, cb: u32) -> BOOL;
    pub fn GetProcessTimes(process: HANDLE, creation: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> BOOL;
}

pub type VirtualAlloc2Fn = unsafe extern "system" fn(
    process: HANDLE,
    base: *mut c_void,
    size: usize,
    alloc_type: u32,
    protect: u32,
    ext: *mut c_void,
    ext_count: u32,
) -> *mut c_void;

pub type MapViewOfFile3Fn = unsafe extern "system" fn(
    mapping: HANDLE,
    process: HANDLE,
    base: *mut c_void,
    offset: u64,
    view_size: usize,
    alloc_type: u32,
    protect: u32,
    ext: *mut c_void,
    ext_count: u32,
) -> *mut c_void;

pub type UnmapViewOfFile2Fn = unsafe extern "system" fn(process: HANDLE, base: *mut c_void, flags: u32) -> BOOL;

pub struct PlaceholderApi {
    pub virtual_alloc2: VirtualAlloc2Fn,
    pub map_view_of_file3: MapViewOfFile3Fn,
    pub unmap_view_of_file2: UnmapViewOfFile2Fn,
}

static PLACEHOLDER_API: OnceLock<Option<PlaceholderApi>> = OnceLock::new();

/// Windows 10 1803+ placeholder API, or `None` on older systems.
pub fn placeholder_api() -> Option<&'static PlaceholderApi> {
    PLACEHOLDER_API
        .get_or_init(|| unsafe {
            let m = LoadLibraryA(b"kernelbase.dll\0".as_ptr());
            if m.is_null() {
                return None;
            }
            let a = GetProcAddress(m, b"VirtualAlloc2\0".as_ptr());
            let b = GetProcAddress(m, b"MapViewOfFile3\0".as_ptr());
            let c = GetProcAddress(m, b"UnmapViewOfFile2\0".as_ptr());
            if a.is_null() || b.is_null() || c.is_null() {
                return None;
            }
            Some(PlaceholderApi {
                virtual_alloc2: core::mem::transmute::<*mut c_void, VirtualAlloc2Fn>(a),
                map_view_of_file3: core::mem::transmute::<*mut c_void, MapViewOfFile3Fn>(b),
                unmap_view_of_file2: core::mem::transmute::<*mut c_void, UnmapViewOfFile2Fn>(c),
            })
        })
        .as_ref()
}

pub fn system_info() -> SYSTEM_INFO {
    unsafe {
        let mut si: SYSTEM_INFO = core::mem::zeroed();
        GetSystemInfo(&mut si);
        si
    }
}

/// Process-level metrics used by the benchmark (RAM + CPU time).
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessMetrics {
    pub working_set_bytes: u64,
    pub peak_working_set_bytes: u64,
    pub private_bytes: u64,
    pub os_page_faults: u64,
    pub cpu_user_ms: f64,
    pub cpu_kernel_ms: f64,
}

pub fn process_metrics() -> ProcessMetrics {
    unsafe {
        let proc_ = GetCurrentProcess();
        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: core::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let mut m = ProcessMetrics::default();
        if K32GetProcessMemoryInfo(proc_, &mut pmc, pmc.cb) != 0 {
            m.working_set_bytes = pmc.WorkingSetSize as u64;
            m.peak_working_set_bytes = pmc.PeakWorkingSetSize as u64;
            m.private_bytes = pmc.PagefileUsage as u64;
            m.os_page_faults = pmc.PageFaultCount as u64;
        }
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        if GetProcessTimes(proc_, &mut c, &mut e, &mut k, &mut u) != 0 {
            // FILETIME units are 100 ns.
            m.cpu_kernel_ms = k as f64 / 10_000.0;
            m.cpu_user_ms = u as f64 / 10_000.0;
        }
        m
    }
}
