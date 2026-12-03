//! Real DirectX 12 VRAM integration tests (runs on actual GPU VRAM over PCIe).

use std::sync::Arc;
use uma_translator::*;

const MB: usize = 1024 * 1024;

fn d3d12_pool(size: usize, budget: usize, promote_after: u32) -> (UmaPool, Arc<D3D12DeviceMemory>) {
    let dev = Arc::new(D3D12DeviceMemory::new(size).expect("D3D12DeviceMemory"));
    let cfg = PoolConfig {
        size_bytes: size,
        ram_budget_bytes: budget,
        mode: PoolMode::Discrete,
        promote_after_frames: promote_after,
        ..PoolConfig::default()
    };
    let p = UmaPool::new(cfg, Some(dev.clone() as Arc<dyn DeviceMemory>)).expect("pool");
    (p, dev)
}

fn rd(p: *mut u8, off: usize) -> u32 {
    unsafe { std::ptr::read_volatile(p.add(off) as *const u32) }
}

fn wr(p: *mut u8, off: usize, v: u32) {
    unsafe { std::ptr::write_volatile(p.add(off) as *mut u32, v) }
}

#[test]
fn d3d12_real_vram_roundtrip_and_promotion() {
    let (pool, dev) = d3d12_pool(32 * MB, 8 * MB, 3);
    let id = pool.create_resource(8 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();

    // 1. Write into real VRAM and read on CPU via VEH page fault
    dev.gpu_fill_pattern(base, 8 * MB, 0xCAFE_1234);
    pool.gpu_wrote(id, 0, 8 * MB).unwrap();
    assert_eq!(rd(p, 4096 * 3 + 12), SimulatedDiscreteDevice::expected(base + 4096 * 3 + 12, 0xCAFE_1234));
    assert_eq!(pool.telemetry().faults, 1);

    // 2. Write from CPU, flush over PCIe to real VRAM, verify from VRAM
    wr(p, 4096 * 100 + 8, 0xDEAD_BEEF);
    let s = pool.flush_cpu_writes();
    assert_eq!(s.pages, 1);
    assert_eq!(dev.read_u32(base + 4096 * 100 + 8), 0xDEAD_BEEF);

    // 3. Idle frames promote resource to GPU-only (0 MB resident RAM)
    let mut frames = 0;
    while !pool.is_promoted(id).unwrap() && frames < 20 {
        pool.end_frame();
        frames += 1;
    }
    assert!(pool.is_promoted(id).unwrap());
    assert_eq!(pool.telemetry().resident_bytes, 0);

    // 4. GPU writes while promoted -> O(1), then CPU read demotes and sees new VRAM data
    dev.gpu_fill_pattern(base, 8 * MB, 0x7777_8888);
    pool.gpu_wrote(id, 0, 8 * MB).unwrap();
    assert_eq!(rd(p, 4096 * 200), SimulatedDiscreteDevice::expected(base + 4096 * 200, 0x7777_8888));
    assert!(!pool.is_promoted(id).unwrap());
}

#[test]
fn d3d12_real_vram_lru_budget_enforcement() {
    let (pool, dev) = d3d12_pool(64 * MB, 4 * MB, 0);
    let id = pool.create_resource(16 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();

    dev.gpu_fill_pattern(base, 16 * MB, 0x1020_3040);
    pool.gpu_wrote(id, 0, 16 * MB).unwrap();

    // Read across 12 MB (exceeds 4 MB budget) across frames to trigger elastic LRU
    for blk in 0..192 {
        let off = blk * BLOCK;
        assert_eq!(rd(p, off), SimulatedDiscreteDevice::expected(base + off, 0x1020_3040));
        if blk % 32 == 31 {
            pool.end_frame();
        }
    }
    for _ in 0..4 {
        pool.end_frame();
    }
    let t = pool.telemetry();
    assert!(t.evictions > 0);
    assert!(t.resident_bytes <= 4 * MB as u64);
}
