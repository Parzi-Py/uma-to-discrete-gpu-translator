//! Device-side ("VRAM") memory abstraction.
//!
//! v0.1 ships a `SimulatedDiscreteDevice` (a separate host buffer that plays
//! the role of VRAM behind PCIe). A D3D12/Vulkan implementation only needs to
//! implement `DeviceMemory` (staging copies + fence wait) — the pool is
//! agnostic of how bytes travel.

use crate::pool::UmaError;
use crate::sys::*;
use core::ffi::c_void;

pub trait DeviceMemory: Send + Sync {
    fn size(&self) -> usize;
    fn name(&self) -> &str;

    /// Copy `len` bytes from device memory at `offset` into `dst`.
    ///
    /// # Safety
    /// Called from exception context: must not allocate, panic, or take any
    /// lock that application threads might hold. `dst` must be valid for `len`.
    unsafe fn download(&self, offset: usize, dst: *mut u8, len: usize);

    /// Copy `len` bytes from `src` into device memory at `offset`.
    ///
    /// # Safety
    /// Same constraints as [`DeviceMemory::download`].
    unsafe fn upload(&self, offset: usize, src: *const u8, len: usize);

    /// Begin a batched upload sequence (defaults to no-op).
    unsafe fn begin_upload_batch(&self) {}

    /// Queue an upload inside an active batch (defaults to immediate `upload`).
    ///
    /// # Safety
    /// Same constraints as [`DeviceMemory::upload`].
    unsafe fn queue_upload(&self, offset: usize, src: *const u8, len: usize) {
        self.upload(offset, src, len);
    }

    /// Submit all queued uploads in a single GPU batch + fence wait.
    unsafe fn commit_upload_batch(&self) {}
}

/// Host buffer standing in for VRAM. Lets us validate correctness and
/// translator overhead without a GPU driver in the loop.
pub struct SimulatedDiscreteDevice {
    base: *mut u8,
    size: usize,
}

unsafe impl Send for SimulatedDiscreteDevice {}
unsafe impl Sync for SimulatedDiscreteDevice {}

impl SimulatedDiscreteDevice {
    pub fn new(size: usize) -> Result<Self, UmaError> {
        let p = unsafe { VirtualAlloc(core::ptr::null_mut(), size, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if p.is_null() {
            return Err(UmaError::Os("VirtualAlloc(device)", unsafe { GetLastError() }));
        }
        Ok(Self { base: p as *mut u8, size })
    }

    /// "GPU" writes the deterministic pattern `word_index ^ seed` (word index is
    /// relative to the start of device memory).
    pub fn gpu_fill_pattern(&self, offset: usize, len: usize, seed: u32) {
        assert!(offset % 4 == 0 && len % 4 == 0 && offset + len <= self.size);
        let words = unsafe { core::slice::from_raw_parts_mut(self.base.add(offset) as *mut u32, len / 4) };
        let first = (offset / 4) as u32;
        for (i, w) in words.iter_mut().enumerate() {
            *w = first.wrapping_add(i as u32) ^ seed;
        }
    }

    pub fn expected(offset: usize, seed: u32) -> u32 {
        ((offset / 4) as u32) ^ seed
    }

    pub fn read_u32(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.size);
        unsafe { core::ptr::read_volatile(self.base.add(offset) as *const u32) }
    }

    /// Raw pointer for naive baselines (full-copy readback/upload).
    pub fn as_ptr(&self) -> *mut u8 {
        self.base
    }
}

impl DeviceMemory for SimulatedDiscreteDevice {
    fn size(&self) -> usize {
        self.size
    }

    fn name(&self) -> &str {
        "simulated-discrete"
    }

    unsafe fn download(&self, offset: usize, dst: *mut u8, len: usize) {
        if offset.checked_add(len).map_or(true, |e| e > self.size) {
            return; // never panic in exception context
        }
        core::ptr::copy_nonoverlapping(self.base.add(offset), dst, len);
    }

    unsafe fn upload(&self, offset: usize, src: *const u8, len: usize) {
        if offset.checked_add(len).map_or(true, |e| e > self.size) {
            return;
        }
        core::ptr::copy_nonoverlapping(src, self.base.add(offset), len);
    }
}

impl Drop for SimulatedDiscreteDevice {
    fn drop(&mut self) {
        unsafe {
            VirtualFree(self.base as *mut c_void, 0, MEM_RELEASE);
        }
    }
}
