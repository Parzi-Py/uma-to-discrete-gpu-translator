//! C ABI so the translator can be loaded from C/C++ hooks (d3d12/vulkan
//! wrappers) or any language with an FFI. See `include/uma_translator.h`.
//!
//! v0.1: discrete pools are backed by the simulated device.
#![allow(improper_ctypes_definitions, clippy::missing_safety_doc)]

use crate::backend;
use crate::d3d12_device::D3D12DeviceMemory;
use crate::device::{DeviceMemory, SimulatedDiscreteDevice};
use crate::pool::{PoolConfig, PoolMode, ResourceId, UmaError, UmaPool};
use crate::telemetry::Telemetry;
use core::ffi::c_void;
use std::sync::Arc;

pub struct UmaHandle {
    pool: UmaPool,
    sim: Option<Arc<SimulatedDiscreteDevice>>,
    d3d12: Option<Arc<D3D12DeviceMemory>>,
}

pub const UMA_OK: i32 = 0;
pub const UMA_ERR_NULL: i32 = -1;
pub const UMA_ERR_CONFIG: i32 = -2;
pub const UMA_ERR_OS: i32 = -3;
pub const UMA_ERR_NO_SPACE: i32 = -4;
pub const UMA_ERR_INVALID_RESOURCE: i32 = -5;
pub const UMA_ERR_RANGE: i32 = -6;
pub const UMA_ERR_UNSUPPORTED: i32 = -7;

fn code(e: &UmaError) -> i32 {
    match e {
        UmaError::BadConfig(_) | UmaError::DeviceTooSmall => UMA_ERR_CONFIG,
        UmaError::PlaceholderApiUnavailable => UMA_ERR_UNSUPPORTED,
        UmaError::OutOfAddressSpace | UmaError::OutOfPoolSpace | UmaError::TooManyResources | UmaError::TooManyPools => UMA_ERR_NO_SPACE,
        UmaError::InvalidResource => UMA_ERR_INVALID_RESOURCE,
        UmaError::InvalidRange => UMA_ERR_RANGE,
        UmaError::Os(..) => UMA_ERR_OS,
    }
}

/// mode: 0 = auto-detect, 1 = discrete, 2 = unified.
#[no_mangle]
pub unsafe extern "C" fn uma_pool_create(size_bytes: u64, ram_budget_bytes: u64, mode: i32, out: *mut *mut UmaHandle) -> i32 {
    if out.is_null() {
        return UMA_ERR_NULL;
    }
    let mode = match mode {
        1 => PoolMode::Discrete,
        2 => PoolMode::Unified,
        _ => backend::detect().mode,
    };
    let cfg = PoolConfig { size_bytes: size_bytes as usize, ram_budget_bytes: ram_budget_bytes as usize, mode, ..PoolConfig::default() };
    let (dev, sim) = if mode == PoolMode::Discrete {
        match SimulatedDiscreteDevice::new(cfg.size_bytes) {
            Ok(d) => {
                let d = Arc::new(d);
                (Some(d.clone() as Arc<dyn DeviceMemory>), Some(d))
            }
            Err(e) => return code(&e),
        }
    } else {
        (None, None)
    };
    match UmaPool::new(cfg, dev) {
        Ok(pool) => {
            *out = Box::into_raw(Box::new(UmaHandle { pool, sim, d3d12: None }));
            UMA_OK
        }
        Err(e) => code(&e),
    }
}

/// Creates a discrete pool backed by real DirectX 12 VRAM on the primary GPU.
/// If `raw_d3d12_device` is non-null, uses that `ID3D12Device*`; otherwise creates one.
#[no_mangle]
pub unsafe extern "C" fn uma_pool_create_d3d12(
    size_bytes: u64,
    ram_budget_bytes: u64,
    raw_d3d12_device: *mut c_void,
    out: *mut *mut UmaHandle,
) -> i32 {
    if out.is_null() {
        return UMA_ERR_NULL;
    }
    let cfg = PoolConfig {
        size_bytes: size_bytes as usize,
        ram_budget_bytes: ram_budget_bytes as usize,
        mode: PoolMode::Discrete,
        ..PoolConfig::default()
    };
    let dev_res = if raw_d3d12_device.is_null() {
        D3D12DeviceMemory::new(cfg.size_bytes)
    } else {
        D3D12DeviceMemory::from_raw_device(raw_d3d12_device, cfg.size_bytes, "external-d3d12".into())
    };
    let d3d12 = match dev_res {
        Ok(d) => Arc::new(d),
        Err(e) => return code(&e),
    };
    match UmaPool::new(cfg, Some(d3d12.clone() as Arc<dyn DeviceMemory>)) {
        Ok(pool) => {
            *out = Box::into_raw(Box::new(UmaHandle {
                pool,
                sim: None,
                d3d12: Some(d3d12),
            }));
            UMA_OK
        }
        Err(e) => code(&e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn uma_pool_destroy(h: *mut UmaHandle) {
    if !h.is_null() {
        drop(Box::from_raw(h));
    }
}

/// Returns 1 = discrete, 2 = unified.
#[no_mangle]
pub extern "C" fn uma_detect_backend() -> i32 {
    match backend::detect().mode {
        PoolMode::Discrete => 1,
        PoolMode::Unified => 2,
    }
}

#[no_mangle]
pub unsafe extern "C" fn uma_resource_create(h: *mut UmaHandle, size: u64, out_id: *mut u32) -> i32 {
    let (Some(h), false) = (h.as_ref(), out_id.is_null()) else { return UMA_ERR_NULL };
    match h.pool.create_resource(size as usize) {
        Ok(id) => {
            *out_id = id.0;
            UMA_OK
        }
        Err(e) => code(&e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn uma_resource_destroy(h: *mut UmaHandle, id: u32) -> i32 {
    let Some(h) = h.as_ref() else { return UMA_ERR_NULL };
    h.pool.destroy_resource(ResourceId(id)).map_or_else(|e| code(&e), |_| UMA_OK)
}

#[no_mangle]
pub unsafe extern "C" fn uma_resource_ptr(h: *mut UmaHandle, id: u32) -> *mut c_void {
    let Some(h) = h.as_ref() else { return core::ptr::null_mut() };
    h.pool.resource_ptr(ResourceId(id)).map_or(core::ptr::null_mut(), |p| p as *mut c_void)
}

#[no_mangle]
pub unsafe extern "C" fn uma_gpu_wrote(h: *mut UmaHandle, id: u32, offset: u64, len: u64) -> i32 {
    let Some(h) = h.as_ref() else { return UMA_ERR_NULL };
    h.pool.gpu_wrote(ResourceId(id), offset as usize, len as usize).map_or_else(|e| code(&e), |_| UMA_OK)
}

/// Returns number of 4 KiB pages uploaded.
#[no_mangle]
pub unsafe extern "C" fn uma_flush_cpu_writes(h: *mut UmaHandle) -> u64 {
    h.as_ref().map_or(0, |h| h.pool.flush_cpu_writes().pages as u64)
}

#[no_mangle]
pub unsafe extern "C" fn uma_end_frame(h: *mut UmaHandle) {
    if let Some(h) = h.as_ref() {
        h.pool.end_frame();
    }
}

#[no_mangle]
pub unsafe extern "C" fn uma_get_telemetry(h: *mut UmaHandle, out: *mut Telemetry) -> i32 {
    let (Some(h), false) = (h.as_ref(), out.is_null()) else { return UMA_ERR_NULL };
    *out = h.pool.telemetry();
    UMA_OK
}

/// Test helper: simulated GPU writes the pattern `word_index ^ seed` into
/// `[offset, offset+len)` of the resource (works on both simulated and D3D12 VRAM),
/// then notifies the translator.
#[no_mangle]
pub unsafe extern "C" fn uma_sim_gpu_fill(h: *mut UmaHandle, id: u32, offset: u64, len: u64, seed: u32) -> i32 {
    let Some(h) = h.as_ref() else { return UMA_ERR_NULL };
    let id = ResourceId(id);
    let base = match h.pool.resource_device_offset(id) {
        Ok(b) => b,
        Err(e) => return code(&e),
    };
    if offset % 4 != 0 || len % 4 != 0 {
        return UMA_ERR_RANGE;
    }
    if let Some(sim) = h.sim.as_ref() {
        sim.gpu_fill_pattern(base + offset as usize, len as usize, seed);
    } else if let Some(d3d12) = h.d3d12.as_ref() {
        d3d12.gpu_fill_pattern(base + offset as usize, len as usize, seed);
    } else {
        return UMA_ERR_UNSUPPORTED;
    }
    h.pool.gpu_wrote(id, offset as usize, len as usize).map_or_else(|e| code(&e), |_| UMA_OK)
}
