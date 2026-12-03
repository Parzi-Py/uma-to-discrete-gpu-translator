//! Hardware route selection (2 routes only, per QA).
//!
//! Picks the adapter a game would use (largest dedicated VRAM, non-software),
//! then asks D3D12 whether it is UMA. Everything is loaded dynamically, so a
//! missing DXGI/D3D12 simply falls back to the universal `Discrete` route.
//! Override with env var `UMA_TRANSLATOR_MODE=discrete|unified`.

use crate::pool::PoolMode;
use crate::sys::*;
use core::ffi::c_void;
use std::ptr::null_mut;

#[derive(Clone, Debug)]
pub struct BackendInfo {
    pub mode: PoolMode,
    pub adapter: String,
    pub vendor_id: u32,
    pub dedicated_vram: u64,
    pub shared_system_memory: u64,
    pub d3d12_uma: Option<bool>,
    pub d3d12_cache_coherent_uma: Option<bool>,
    pub reason: String,
}

impl BackendInfo {
    pub fn to_json(&self) -> String {
        let opt = |v: Option<bool>| v.map_or("null".to_string(), |b| b.to_string());
        format!(
            "{{\"mode\":\"{:?}\",\"adapter\":\"{}\",\"vendor_id\":{},\"dedicated_vram_mb\":{},\"shared_system_mb\":{},\"d3d12_uma\":{},\"d3d12_cache_coherent_uma\":{},\"reason\":\"{}\"}}",
            self.mode,
            self.adapter.replace('"', "'"),
            self.vendor_id,
            self.dedicated_vram / (1024 * 1024),
            self.shared_system_memory / (1024 * 1024),
            opt(self.d3d12_uma),
            opt(self.d3d12_cache_coherent_uma),
            self.reason.replace('"', "'")
        )
    }
}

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

#[repr(C)]
#[allow(dead_code)]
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
#[derive(Default)]
struct D3d12FeatureDataArchitecture {
    node_index: u32,
    tile_based_renderer: i32,
    uma: i32,
    cache_coherent_uma: i32,
}

const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
const D3D_FEATURE_LEVEL_11_0: u32 = 0xb000;
const D3D12_FEATURE_ARCHITECTURE: u32 = 1;

unsafe fn vfn(obj: *mut c_void, index: usize) -> *const c_void {
    let vtbl = *(obj as *const *const *const c_void);
    *vtbl.add(index)
}

unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = core::mem::transmute(vfn(obj, 2));
        f(obj);
    }
}

unsafe fn d3d12_architecture(adapter: *mut c_void) -> (Option<bool>, Option<bool>) {
    let m = LoadLibraryA(b"d3d12.dll\0".as_ptr());
    if m.is_null() {
        return (None, None);
    }
    let f = GetProcAddress(m, b"D3D12CreateDevice\0".as_ptr());
    if f.is_null() {
        return (None, None);
    }
    let create: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT = core::mem::transmute(f);
    let mut dev = null_mut();
    if create(adapter, D3D_FEATURE_LEVEL_11_0, &IID_ID3D12_DEVICE, &mut dev) < 0 || dev.is_null() {
        return (None, None);
    }
    // ID3D12Device vtable: IUnknown(3) + ID3D12Object(4) + GetNodeCount..CreateCommandList(6) → CheckFeatureSupport = 13
    let check: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> HRESULT = core::mem::transmute(vfn(dev, 13));
    let mut arch = D3d12FeatureDataArchitecture::default();
    let hr = check(
        dev,
        D3D12_FEATURE_ARCHITECTURE,
        &mut arch as *mut _ as *mut c_void,
        core::mem::size_of::<D3d12FeatureDataArchitecture>() as u32,
    );
    release(dev);
    if hr < 0 {
        (None, None)
    } else {
        (Some(arch.uma != 0), Some(arch.cache_coherent_uma != 0))
    }
}

unsafe fn probe() -> Option<BackendInfo> {
    let dxgi = LoadLibraryA(b"dxgi.dll\0".as_ptr());
    if dxgi.is_null() {
        return None;
    }
    let f = GetProcAddress(dxgi, b"CreateDXGIFactory1\0".as_ptr());
    if f.is_null() {
        return None;
    }
    let create: unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT = core::mem::transmute(f);
    let mut factory = null_mut();
    if create(&IID_IDXGI_FACTORY1, &mut factory) < 0 || factory.is_null() {
        return None;
    }
    // IDXGIFactory1::EnumAdapters1 = vtable index 12
    let enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT = core::mem::transmute(vfn(factory, 12));

    let mut best: Option<(*mut c_void, DxgiAdapterDesc1)> = None;
    for i in 0..16u32 {
        let mut ad = null_mut();
        if enum_adapters1(factory, i, &mut ad) < 0 || ad.is_null() {
            break;
        }
        // IDXGIAdapter1::GetDesc1 = vtable index 10
        let get_desc1: unsafe extern "system" fn(*mut c_void, *mut DxgiAdapterDesc1) -> HRESULT = core::mem::transmute(vfn(ad, 10));
        let mut d: DxgiAdapterDesc1 = core::mem::zeroed();
        if get_desc1(ad, &mut d) < 0 || d.flags & DXGI_ADAPTER_FLAG_SOFTWARE != 0 {
            release(ad);
            continue;
        }
        let better = best.as_ref().map_or(true, |(_, bd)| d.dedicated_video_memory > bd.dedicated_video_memory);
        if better {
            if let Some((old, _)) = best.take() {
                release(old);
            }
            best = Some((ad, d));
        } else {
            release(ad);
        }
    }
    release(factory);

    let (ad, d) = best?;
    let len = d.description.iter().position(|&c| c == 0).unwrap_or(128);
    let name = String::from_utf16_lossy(&d.description[..len]);
    let (uma, ccuma) = d3d12_architecture(ad);
    release(ad);

    let (mode, reason) = match uma {
        Some(true) => (PoolMode::Unified, "D3D12 reports UMA on the primary adapter → zero-copy route".to_string()),
        Some(false) => (PoolMode::Discrete, "D3D12 reports non-UMA (discrete VRAM) → universal discrete route".to_string()),
        None if (d.dedicated_video_memory as u64) < 512 * 1024 * 1024 => {
            (PoolMode::Unified, "D3D12 unavailable; <512 MB dedicated VRAM → assumed integrated/UMA".to_string())
        }
        None => (PoolMode::Discrete, "D3D12 unavailable; dedicated VRAM present → discrete route".to_string()),
    };

    Some(BackendInfo {
        mode,
        adapter: name,
        vendor_id: d.vendor_id,
        dedicated_vram: d.dedicated_video_memory as u64,
        shared_system_memory: d.shared_system_memory as u64,
        d3d12_uma: uma,
        d3d12_cache_coherent_uma: ccuma,
        reason,
    })
}

/// Detect the best route for this machine.
pub fn detect() -> BackendInfo {
    if let Ok(v) = std::env::var("UMA_TRANSLATOR_MODE") {
        let mode = match v.to_ascii_lowercase().as_str() {
            "unified" => Some(PoolMode::Unified),
            "discrete" => Some(PoolMode::Discrete),
            _ => None,
        };
        if let Some(mode) = mode {
            let mut info = unsafe { probe() }.unwrap_or_else(unknown);
            info.mode = mode;
            info.reason = format!("forced by UMA_TRANSLATOR_MODE={v}");
            return info;
        }
    }
    unsafe { probe() }.unwrap_or_else(unknown)
}

fn unknown() -> BackendInfo {
    BackendInfo {
        mode: PoolMode::Discrete,
        adapter: "unknown".into(),
        vendor_id: 0,
        dedicated_vram: 0,
        shared_system_memory: 0,
        d3d12_uma: None,
        d3d12_cache_coherent_uma: None,
        reason: "DXGI unavailable → universal discrete route (safe default)".into(),
    }
}
