//! Real DirectX 12 VRAM backend (`DeviceMemory` implementation).
//!
//! Allocates a `D3D12_HEAP_TYPE_DEFAULT` buffer in real GPU VRAM and drives
//! PCIe transfers through pre-allocated `UPLOAD` / `READBACK` staging buffers
//! on a dedicated `COPY` command queue. Zero heap allocations occur inside
//! `download` / `upload`, so it is safe to invoke from the VEH.

use crate::device::DeviceMemory;
use crate::pool::UmaError;
use crate::spin::SpinLock;
use crate::sys::*;
use core::ffi::c_void;
use std::ptr::null_mut;

const STAGING_BYTES: usize = 4 * 1024 * 1024; // 4 MiB staging ring/chunk

const IID_IDXGI_FACTORY1: GUID = GUID {
    data1: 0x770aae78,
    data2: 0xf26f,
    data3: 0x4dba,
    data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
};
const IID_ID3D12_DEVICE: GUID = GUID {
    data1: 0x189819f1,
    data2: 0x1db6,
    data3: 0x4b57,
    data4: [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
};
const IID_ID3D12_COMMAND_QUEUE: GUID = GUID {
    data1: 0x0ec870a6,
    data2: 0x5d7e,
    data3: 0x4c22,
    data4: [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
};
const IID_ID3D12_COMMAND_ALLOCATOR: GUID = GUID {
    data1: 0x6102dee4,
    data2: 0xaf59,
    data3: 0x4b09,
    data4: [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
};
const IID_ID3D12_GRAPHICS_COMMAND_LIST: GUID = GUID {
    data1: 0x5b160d0f,
    data2: 0xac1b,
    data3: 0x4185,
    data4: [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
};
const IID_ID3D12_RESOURCE: GUID = GUID {
    data1: 0x696442be,
    data2: 0xa72e,
    data3: 0x4059,
    data4: [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
};
const IID_ID3D12_FENCE: GUID = GUID {
    data1: 0x0a753dcf,
    data2: 0xc4d8,
    data3: 0x4b91,
    data4: [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76],
};

const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
const D3D_FEATURE_LEVEL_11_0: u32 = 0xb000;

const D3D12_COMMAND_LIST_TYPE_COPY: i32 = 3;
const D3D12_HEAP_TYPE_DEFAULT: i32 = 1;
const D3D12_HEAP_TYPE_UPLOAD: i32 = 2;
const D3D12_HEAP_TYPE_READBACK: i32 = 3;

const D3D12_RESOURCE_DIMENSION_BUFFER: i32 = 1;
const D3D12_TEXTURE_LAYOUT_ROW_MAJOR: i32 = 1;

const D3D12_RESOURCE_STATE_COMMON: u32 = 0;
const D3D12_RESOURCE_STATE_GENERIC_READ: u32 = 0x1 | 0x2 | 0x40 | 0x80 | 0x200 | 0x800; // 0xAC3
const D3D12_RESOURCE_STATE_COPY_DEST: u32 = 0x400;

#[repr(C)]
struct DxgiAdapterDesc1 {
    description: [u16; 128],
    vendor_id: u32,
    device_id: u32,
    sub_sys_id: u32,
    revision: u32,
    dedicated_video_memory: usize,
    dedicated_system_memory: usize,
    shared_system_memory: usize,
    luid_low: u32,
    luid_high: i32,
    flags: u32,
}

#[repr(C)]
struct D3d12CommandQueueDesc {
    cmd_type: i32,
    priority: i32,
    flags: i32,
    node_mask: u32,
}

#[repr(C)]
struct D3d12HeapProperties {
    heap_type: i32,
    cpu_page_property: i32,
    memory_pool_preference: i32,
    creation_node_mask: u32,
    visible_node_mask: u32,
}

#[repr(C)]
struct DxgiSampleDesc {
    count: u32,
    quality: u32,
}

#[repr(C)]
struct D3d12ResourceDesc {
    dimension: i32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_desc: DxgiSampleDesc,
    layout: i32,
    flags: i32,
}

#[repr(C)]
struct D3d12Range {
    begin: usize,
    end: usize,
}

#[inline]
unsafe fn vfn(obj: *mut c_void, index: usize) -> *const c_void {
    let vtbl = *(obj as *const *const *const c_void);
    *vtbl.add(index)
}

#[inline]
unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = core::mem::transmute(vfn(obj, 2));
        f(obj);
    }
}

#[inline]
unsafe fn add_ref(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = core::mem::transmute(vfn(obj, 1));
        f(obj);
    }
}

fn buffer_desc(bytes: u64) -> D3d12ResourceDesc {
    D3d12ResourceDesc {
        dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        alignment: 0,
        width: bytes,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 0, // DXGI_FORMAT_UNKNOWN
        sample_desc: DxgiSampleDesc { count: 1, quality: 0 },
        layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        flags: 0,
    }
}

fn heap_props(heap_type: i32) -> D3d12HeapProperties {
    D3d12HeapProperties {
        heap_type,
        cpu_page_property: 0,
        memory_pool_preference: 0,
        creation_node_mask: 1,
        visible_node_mask: 1,
    }
}

pub struct D3D12DeviceMemory {
    device: *mut c_void,
    queue: *mut c_void,
    alloc: *mut c_void,
    cmd_list: *mut c_void,
    upload_alloc: *mut c_void,
    upload_cmd_list: *mut c_void,
    fence: *mut c_void,
    fence_event: HANDLE,
    vram_res: *mut c_void,
    upload_res: *mut c_void,
    readback_res: *mut c_void,
    upload_ptr: *mut u8,
    readback_ptr: *mut u8,
    size: usize,
    adapter_name: String,
    copy_lock: SpinLock,
    fence_value: core::cell::UnsafeCell<u64>,
    batch_used: core::cell::UnsafeCell<usize>,
    batch_open: core::cell::UnsafeCell<bool>,
}

unsafe impl Send for D3D12DeviceMemory {}
unsafe impl Sync for D3D12DeviceMemory {}

impl D3D12DeviceMemory {
    /// Creates a real DirectX 12 device on the primary hardware adapter and
    /// allocates `size` bytes in `D3D12_HEAP_TYPE_DEFAULT` (VRAM).
    pub fn new(size: usize) -> Result<Self, UmaError> {
        unsafe {
            let (device, adapter_name) = create_primary_d3d12_device()?;
            let res = Self::from_raw_device(device, size, adapter_name);
            release(device);
            res
        }
    }

    /// Wraps an existing `ID3D12Device*` (AddRefs it) and allocates `size` bytes
    /// of VRAM + pre-allocated copy staging resources on that device.
    ///
    /// # Safety
    /// `device` must be a valid non-null `ID3D12Device*`.
    pub unsafe fn from_raw_device(device: *mut c_void, size: usize, adapter_name: String) -> Result<Self, UmaError> {
        if device.is_null() || size == 0 {
            return Err(UmaError::BadConfig("invalid D3D12 device or zero size"));
        }
        add_ref(device);

        // ID3D12Device::CreateCommandQueue = 8
        let create_queue: unsafe extern "system" fn(*mut c_void, *const D3d12CommandQueueDesc, *const GUID, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(device, 8));
        let qdesc = D3d12CommandQueueDesc {
            cmd_type: D3D12_COMMAND_LIST_TYPE_COPY,
            priority: 0,
            flags: 0,
            node_mask: 0,
        };
        let mut queue = null_mut();
        let hr = create_queue(device, &qdesc, &IID_ID3D12_COMMAND_QUEUE, &mut queue);
        if hr < 0 || queue.is_null() {
            release(device);
            return Err(UmaError::Os("CreateCommandQueue(COPY)", hr as u32));
        }

        // ID3D12Device::CreateCommandAllocator = 9
        let create_alloc: unsafe extern "system" fn(*mut c_void, i32, *const GUID, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(device, 9));
        let mut alloc = null_mut();
        let hr = create_alloc(device, D3D12_COMMAND_LIST_TYPE_COPY, &IID_ID3D12_COMMAND_ALLOCATOR, &mut alloc);
        if hr < 0 || alloc.is_null() {
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateCommandAllocator(COPY)", hr as u32));
        }

        // ID3D12Device::CreateCommandList = 12
        let create_cl: unsafe extern "system" fn(*mut c_void, u32, i32, *mut c_void, *mut c_void, *const GUID, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(device, 12));
        let mut cmd_list = null_mut();
        let hr = create_cl(device, 0, D3D12_COMMAND_LIST_TYPE_COPY, alloc, null_mut(), &IID_ID3D12_GRAPHICS_COMMAND_LIST, &mut cmd_list);
        if hr < 0 || cmd_list.is_null() {
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateCommandList(COPY)", hr as u32));
        }
        // Close immediately; we Reset() before each copy batch.
        let close_cl: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(vfn(cmd_list, 9));
        let _ = close_cl(cmd_list);

        let mut upload_alloc = null_mut();
        let hr = create_alloc(device, D3D12_COMMAND_LIST_TYPE_COPY, &IID_ID3D12_COMMAND_ALLOCATOR, &mut upload_alloc);
        if hr < 0 || upload_alloc.is_null() {
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateCommandAllocator(UPLOAD COPY)", hr as u32));
        }
        let mut upload_cmd_list = null_mut();
        let hr = create_cl(device, 0, D3D12_COMMAND_LIST_TYPE_COPY, upload_alloc, null_mut(), &IID_ID3D12_GRAPHICS_COMMAND_LIST, &mut upload_cmd_list);
        if hr < 0 || upload_cmd_list.is_null() {
            release(upload_alloc);
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateCommandList(UPLOAD COPY)", hr as u32));
        }
        let _ = close_cl(upload_cmd_list);

        // ID3D12Device::CreateFence = 36
        let create_fence: unsafe extern "system" fn(*mut c_void, u64, i32, *const GUID, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(device, 36));
        let mut fence = null_mut();
        let hr = create_fence(device, 0, 0, &IID_ID3D12_FENCE, &mut fence);
        if hr < 0 || fence.is_null() {
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateFence", hr as u32));
        }

        let fence_event = CreateEventW(null_mut(), 0, 0, core::ptr::null());
        if fence_event.is_null() {
            release(fence);
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateEventW", GetLastError()));
        }

        // ID3D12Device::CreateCommittedResource = 27
        let create_res: unsafe extern "system" fn(
            *mut c_void,
            *const D3d12HeapProperties,
            i32,
            *const D3d12ResourceDesc,
            u32,
            *const c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = core::mem::transmute(vfn(device, 27));

        let mut vram_res = null_mut();
        let hr = create_res(
            device,
            &heap_props(D3D12_HEAP_TYPE_DEFAULT),
            0,
            &buffer_desc(size as u64),
            D3D12_RESOURCE_STATE_COMMON,
            null_mut(),
            &IID_ID3D12_RESOURCE,
            &mut vram_res,
        );
        if hr < 0 || vram_res.is_null() {
            CloseHandle(fence_event);
            release(fence);
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateCommittedResource(DEFAULT VRAM)", hr as u32));
        }

        let mut upload_res = null_mut();
        let hr = create_res(
            device,
            &heap_props(D3D12_HEAP_TYPE_UPLOAD),
            0,
            &buffer_desc(STAGING_BYTES as u64),
            D3D12_RESOURCE_STATE_GENERIC_READ,
            null_mut(),
            &IID_ID3D12_RESOURCE,
            &mut upload_res,
        );
        if hr < 0 || upload_res.is_null() {
            release(vram_res);
            CloseHandle(fence_event);
            release(fence);
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateCommittedResource(UPLOAD)", hr as u32));
        }

        let mut readback_res = null_mut();
        let hr = create_res(
            device,
            &heap_props(D3D12_HEAP_TYPE_READBACK),
            0,
            &buffer_desc(STAGING_BYTES as u64),
            D3D12_RESOURCE_STATE_COPY_DEST,
            null_mut(),
            &IID_ID3D12_RESOURCE,
            &mut readback_res,
        );
        if hr < 0 || readback_res.is_null() {
            release(upload_res);
            release(vram_res);
            CloseHandle(fence_event);
            release(fence);
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("CreateCommittedResource(READBACK)", hr as u32));
        }

        // Persistently map staging buffers (ID3D12Resource::Map = 8).
        let map_upload: unsafe extern "system" fn(*mut c_void, u32, *const D3d12Range, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(upload_res, 8));
        let empty_range = D3d12Range { begin: 0, end: 0 };
        let mut up_p = null_mut();
        let hr = map_upload(upload_res, 0, &empty_range, &mut up_p);
        if hr < 0 || up_p.is_null() {
            release(readback_res);
            release(upload_res);
            release(vram_res);
            CloseHandle(fence_event);
            release(fence);
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("Map(UPLOAD)", hr as u32));
        }

        let map_readback: unsafe extern "system" fn(*mut c_void, u32, *const D3d12Range, *mut *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(readback_res, 8));
        let mut rb_p = null_mut();
        let hr = map_readback(readback_res, 0, null_mut(), &mut rb_p);
        if hr < 0 || rb_p.is_null() {
            release(readback_res);
            release(upload_res);
            release(vram_res);
            CloseHandle(fence_event);
            release(fence);
            release(cmd_list);
            release(alloc);
            release(queue);
            release(device);
            return Err(UmaError::Os("Map(READBACK)", hr as u32));
        }

        Ok(Self {
            device,
            queue,
            alloc,
            cmd_list,
            upload_alloc,
            upload_cmd_list,
            fence,
            fence_event,
            vram_res,
            upload_res,
            readback_res,
            upload_ptr: up_p as *mut u8,
            readback_ptr: rb_p as *mut u8,
            size,
            adapter_name,
            copy_lock: SpinLock::new(),
            fence_value: core::cell::UnsafeCell::new(0),
            batch_used: core::cell::UnsafeCell::new(0),
            batch_open: core::cell::UnsafeCell::new(false),
        })
    }

    pub fn device_ptr(&self) -> *mut c_void {
        self.device
    }

    pub fn vram_resource_ptr(&self) -> *mut c_void {
        self.vram_res
    }

    /// Executes a `CopyBufferRegion` on the dedicated `COPY` queue and waits
    /// for the GPU fence. Caller must hold `self.copy_lock`.
    unsafe fn exec_copy_and_wait(&self, dst_res: *mut c_void, dst_off: u64, src_res: *mut c_void, src_off: u64, len: u64) {
        let reset_alloc: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(vfn(self.alloc, 8));
        let reset_cl: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(self.cmd_list, 10));
        let copy_buf: unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut c_void, u64, u64) =
            core::mem::transmute(vfn(self.cmd_list, 15));
        let close_cl: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(vfn(self.cmd_list, 9));
        let exec_cls: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
            core::mem::transmute(vfn(self.queue, 10));
        let signal_q: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT =
            core::mem::transmute(vfn(self.queue, 14));
        let get_completed: unsafe extern "system" fn(*mut c_void) -> u64 = core::mem::transmute(vfn(self.fence, 8));
        let set_event: unsafe extern "system" fn(*mut c_void, u64, HANDLE) -> HRESULT =
            core::mem::transmute(vfn(self.fence, 9));

        if reset_alloc(self.alloc) < 0 {
            return;
        }
        if reset_cl(self.cmd_list, self.alloc, null_mut()) < 0 {
            return;
        }
        copy_buf(self.cmd_list, dst_res, dst_off, src_res, src_off, len);
        if close_cl(self.cmd_list) < 0 {
            return;
        }

        let lists = [self.cmd_list];
        exec_cls(self.queue, 1, lists.as_ptr());

        let v = *self.fence_value.get() + 1;
        *self.fence_value.get() = v;
        if signal_q(self.queue, self.fence, v) < 0 {
            return;
        }
        if get_completed(self.fence) < v && set_event(self.fence, v, self.fence_event) >= 0 {
            WaitForSingleObject(self.fence_event, INFINITE);
        }
    }

    /// Writes `word_index ^ seed` into real VRAM (via staging upload) to
    /// simulate GPU shader output for verification tests.
    pub fn gpu_fill_pattern(&self, offset: usize, len: usize, seed: u32) {
        assert!(offset % 4 == 0 && len % 4 == 0 && offset + len <= self.size);
        let _g = self.copy_lock.lock();
        let mut done = 0usize;
        while done < len {
            let chunk = (len - done).min(STAGING_BYTES);
            let first_word = ((offset + done) / 4) as u32;
            unsafe {
                let words = core::slice::from_raw_parts_mut(self.upload_ptr as *mut u32, chunk / 4);
                for (i, w) in words.iter_mut().enumerate() {
                    *w = first_word.wrapping_add(i as u32) ^ seed;
                }
                self.exec_copy_and_wait(self.vram_res, (offset + done) as u64, self.upload_res, 0, chunk as u64);
            }
            done += chunk;
        }
    }

    pub fn read_u32(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.size);
        let mut out = 0u32;
        unsafe { self.download(offset, &mut out as *mut u32 as *mut u8, 4) };
        out
    }
}

impl DeviceMemory for D3D12DeviceMemory {
    fn size(&self) -> usize {
        self.size
    }

    fn name(&self) -> &str {
        &self.adapter_name
    }

    unsafe fn download(&self, offset: usize, dst: *mut u8, len: usize) {
        if len == 0 || offset.checked_add(len).map_or(true, |e| e > self.size) {
            return;
        }
        let _g = self.copy_lock.lock();
        let mut done = 0usize;
        while done < len {
            let chunk = (len - done).min(STAGING_BYTES);
            self.exec_copy_and_wait(self.readback_res, 0, self.vram_res, (offset + done) as u64, chunk as u64);
            core::ptr::copy_nonoverlapping(self.readback_ptr, dst.add(done), chunk);
            done += chunk;
        }
    }

    unsafe fn upload(&self, offset: usize, src: *const u8, len: usize) {
        if len == 0 || offset.checked_add(len).map_or(true, |e| e > self.size) {
            return;
        }
        let _g = self.copy_lock.lock();
        let mut done = 0usize;
        while done < len {
            let chunk = (len - done).min(STAGING_BYTES);
            core::ptr::copy_nonoverlapping(src.add(done), self.upload_ptr, chunk);
            self.exec_copy_and_wait(self.vram_res, (offset + done) as u64, self.upload_res, 0, chunk as u64);
            done += chunk;
        }
    }

    unsafe fn begin_upload_batch(&self) {
        let _g = self.copy_lock.lock();
        let reset_alloc: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(vfn(self.upload_alloc, 8));
        let reset_cl: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT =
            core::mem::transmute(vfn(self.upload_cmd_list, 10));
        if reset_alloc(self.upload_alloc) >= 0 && reset_cl(self.upload_cmd_list, self.upload_alloc, null_mut()) >= 0 {
            *self.batch_used.get() = 0;
            *self.batch_open.get() = true;
        }
    }

    unsafe fn queue_upload(&self, offset: usize, src: *const u8, len: usize) {
        if len == 0 || offset.checked_add(len).map_or(true, |e| e > self.size) {
            return;
        }
        let _g = self.copy_lock.lock();
        if !*self.batch_open.get() {
            let reset_alloc: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(vfn(self.upload_alloc, 8));
            let reset_cl: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT =
                core::mem::transmute(vfn(self.upload_cmd_list, 10));
            if reset_alloc(self.upload_alloc) < 0 || reset_cl(self.upload_cmd_list, self.upload_alloc, null_mut()) < 0 {
                return;
            }
            *self.batch_used.get() = 0;
            *self.batch_open.get() = true;
        }

        let copy_buf: unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut c_void, u64, u64) =
            core::mem::transmute(vfn(self.upload_cmd_list, 15));

        let mut done = 0usize;
        while done < len {
            let used = *self.batch_used.get();
            if used == STAGING_BYTES {
                self.flush_open_batch_locked();
                let reset_alloc: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(vfn(self.upload_alloc, 8));
                let reset_cl: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT =
                    core::mem::transmute(vfn(self.upload_cmd_list, 10));
                if reset_alloc(self.upload_alloc) < 0 || reset_cl(self.upload_cmd_list, self.upload_alloc, null_mut()) < 0 {
                    return;
                }
                *self.batch_used.get() = 0;
                *self.batch_open.get() = true;
            }
            let used = *self.batch_used.get();
            let avail = STAGING_BYTES - used;
            let chunk = (len - done).min(avail);
            core::ptr::copy_nonoverlapping(src.add(done), self.upload_ptr.add(used), chunk);
            copy_buf(self.upload_cmd_list, self.vram_res, (offset + done) as u64, self.upload_res, used as u64, chunk as u64);
            *self.batch_used.get() = used + chunk;
            done += chunk;
        }
    }

    unsafe fn commit_upload_batch(&self) {
        let _g = self.copy_lock.lock();
        if *self.batch_open.get() {
            self.flush_open_batch_locked();
        }
    }
}

impl D3D12DeviceMemory {
    /// Caller must hold `self.copy_lock` and have `batch_open == true`.
    unsafe fn flush_open_batch_locked(&self) {
        let close_cl: unsafe extern "system" fn(*mut c_void) -> HRESULT = core::mem::transmute(vfn(self.upload_cmd_list, 9));
        let _ = close_cl(self.upload_cmd_list);
        if *self.batch_used.get() > 0 {
            let exec_cls: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void) =
                core::mem::transmute(vfn(self.queue, 10));
            let signal_q: unsafe extern "system" fn(*mut c_void, *mut c_void, u64) -> HRESULT =
                core::mem::transmute(vfn(self.queue, 14));
            let get_completed: unsafe extern "system" fn(*mut c_void) -> u64 = core::mem::transmute(vfn(self.fence, 8));
            let set_event: unsafe extern "system" fn(*mut c_void, u64, HANDLE) -> HRESULT =
                core::mem::transmute(vfn(self.fence, 9));

            let lists = [self.upload_cmd_list];
            exec_cls(self.queue, 1, lists.as_ptr());

            let v = *self.fence_value.get() + 1;
            *self.fence_value.get() = v;
            if signal_q(self.queue, self.fence, v) >= 0
                && get_completed(self.fence) < v
                && set_event(self.fence, v, self.fence_event) >= 0
            {
                WaitForSingleObject(self.fence_event, INFINITE);
            }
        }
        *self.batch_used.get() = 0;
        *self.batch_open.get() = false;
    }
}

impl Drop for D3D12DeviceMemory {
    fn drop(&mut self) {
        unsafe {
            release(self.readback_res);
            release(self.upload_res);
            release(self.vram_res);
            CloseHandle(self.fence_event);
            release(self.fence);
            release(self.upload_cmd_list);
            release(self.upload_alloc);
            release(self.cmd_list);
            release(self.alloc);
            release(self.queue);
            release(self.device);
        }
    }
}

unsafe fn create_primary_d3d12_device() -> Result<(*mut c_void, String), UmaError> {
    let dxgi = LoadLibraryA(b"dxgi.dll\0".as_ptr());
    let d3d12 = LoadLibraryA(b"d3d12.dll\0".as_ptr());
    if dxgi.is_null() || d3d12.is_null() {
        return Err(UmaError::PlaceholderApiUnavailable);
    }
    let f_factory = GetProcAddress(dxgi, b"CreateDXGIFactory1\0".as_ptr());
    let f_create = GetProcAddress(d3d12, b"D3D12CreateDevice\0".as_ptr());
    if f_factory.is_null() || f_create.is_null() {
        return Err(UmaError::PlaceholderApiUnavailable);
    }
    let create_factory: unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT = core::mem::transmute(f_factory);
    let create_device: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT = core::mem::transmute(f_create);

    let mut factory = null_mut();
    let hr = create_factory(&IID_IDXGI_FACTORY1, &mut factory);
    if hr < 0 || factory.is_null() {
        return Err(UmaError::Os("CreateDXGIFactory1", hr as u32));
    }
    let enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT = core::mem::transmute(vfn(factory, 12));

    let mut best: Option<(*mut c_void, String, usize)> = None;
    for i in 0..16u32 {
        let mut ad = null_mut();
        if enum_adapters1(factory, i, &mut ad) < 0 || ad.is_null() {
            break;
        }
        let get_desc1: unsafe extern "system" fn(*mut c_void, *mut DxgiAdapterDesc1) -> HRESULT = core::mem::transmute(vfn(ad, 10));
        let mut d: DxgiAdapterDesc1 = core::mem::zeroed();
        if get_desc1(ad, &mut d) < 0 || (d.flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0 {
            release(ad);
            continue;
        }
        let len = d.description.iter().position(|&c| c == 0).unwrap_or(128);
        let name = String::from_utf16_lossy(&d.description[..len]);
        let better = best.as_ref().map_or(true, |(_, _, vram)| d.dedicated_video_memory > *vram);
        if better {
            if let Some((old, _, _)) = best.take() {
                release(old);
            }
            best = Some((ad, name, d.dedicated_video_memory));
        } else {
            release(ad);
        }
    }
    release(factory);

    let (ad, name, _) = best.ok_or(UmaError::Os("EnumAdapters1(no hardware adapter)", 0))?;
    let mut dev = null_mut();
    let hr = create_device(ad, D3D_FEATURE_LEVEL_11_0, &IID_ID3D12_DEVICE, &mut dev);
    release(ad);
    if hr < 0 || dev.is_null() {
        return Err(UmaError::Os("D3D12CreateDevice", hr as u32));
    }
    Ok((dev, name))
}
