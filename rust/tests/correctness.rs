//! Correctness tests (QA focus: no lost writes, no stale reads, no eviction of
//! dirty data, safe concurrency).

use std::sync::Arc;
use uma_translator::*;

const MB: usize = 1024 * 1024;

fn pool(size: usize, budget: usize, promote_after: u32) -> (UmaPool, Arc<SimulatedDiscreteDevice>) {
    let dev = Arc::new(SimulatedDiscreteDevice::new(size).expect("device"));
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

fn gpu_fill(pool: &UmaPool, dev: &SimulatedDiscreteDevice, id: ResourceId, off: usize, len: usize, seed: u32) {
    let base = pool.resource_device_offset(id).unwrap();
    dev.gpu_fill_pattern(base + off, len, seed);
    pool.gpu_wrote(id, off, len).unwrap();
}

#[test]
fn cpu_reads_gpu_written_data() {
    let (pool, dev) = pool(16 * MB, 8 * MB, 0);
    let id = pool.create_resource(4 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    gpu_fill(&pool, &dev, id, 0, 4 * MB, 0xABCD);
    for off in (0..4 * MB).step_by(4096 * 7 + 4) {
        let off = off & !3;
        assert_eq!(rd(p, off), SimulatedDiscreteDevice::expected(base + off, 0xABCD));
    }
    // GPU overwrites again: CPU must see new values (no stale reads)
    gpu_fill(&pool, &dev, id, 0, 4 * MB, 0x1111);
    assert_eq!(rd(p, 128), SimulatedDiscreteDevice::expected(base + 128, 0x1111));
    assert!(pool.telemetry().faults > 0);
}

#[test]
fn cpu_writes_reach_device_after_flush() {
    let (pool, dev) = pool(16 * MB, 8 * MB, 0);
    let id = pool.create_resource(2 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    wr(p, 8, 0xDEADBEEF);
    wr(p, MB + 4096 * 3, 0xCAFEBABE);
    let s = pool.flush_cpu_writes();
    assert_eq!(s.pages, 2);
    assert_eq!(dev.read_u32(base + 8), 0xDEADBEEF);
    assert_eq!(dev.read_u32(base + MB + 4096 * 3), 0xCAFEBABE);
    // Second flush with no writes uploads nothing.
    assert_eq!(pool.flush_cpu_writes().pages, 0);
    // Write again after flush (page is RO again → must be re-tracked)
    wr(p, 8, 7);
    assert_eq!(pool.flush_cpu_writes().pages, 1);
    assert_eq!(dev.read_u32(base + 8), 7);
}

#[test]
fn dirty_blocks_are_never_evicted() {
    let (pool, dev) = pool(64 * MB, 2 * MB, 0);
    let id = pool.create_resource(16 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    for pg in 0..(8 * MB / PAGE) {
        wr(p, pg * PAGE, pg as u32 ^ 0x5A5A);
    }
    for _ in 0..5 {
        pool.end_frame();
    }
    let t = pool.telemetry();
    assert_eq!(t.evictions, 0, "dirty data must never be evicted");
    assert_eq!(t.resident_bytes as usize, 8 * MB);
    let s = pool.flush_cpu_writes();
    assert_eq!(s.pages, 8 * MB / PAGE);
    for pg in (0..(8 * MB / PAGE)).step_by(97) {
        assert_eq!(dev.read_u32(base + pg * PAGE), pg as u32 ^ 0x5A5A);
    }
    for _ in 0..6 {
        pool.end_frame();
    }
    let t = pool.telemetry();
    assert!(t.evictions > 0);
    assert!(t.resident_bytes as usize <= 2 * MB, "clean blocks must shrink to budget, got {}", t.resident_bytes);
    // Evicted data is still correct when re-read (comes back from device)
    for pg in (0..(8 * MB / PAGE)).step_by(31) {
        assert_eq!(rd(p, pg * PAGE), pg as u32 ^ 0x5A5A);
    }
}

#[test]
fn promotion_and_demotion() {
    let (pool, dev) = pool(32 * MB, 16 * MB, 3);
    let id = pool.create_resource(4 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    gpu_fill(&pool, &dev, id, 0, 4 * MB, 1);
    assert_eq!(rd(p, 0), SimulatedDiscreteDevice::expected(base, 1));
    let mut frames = 0;
    while !pool.is_promoted(id).unwrap() {
        pool.end_frame();
        frames += 1;
        assert!(frames < 20, "resource never promoted");
    }
    assert_eq!(pool.telemetry().resident_bytes, 0, "promoted resource must not keep RAM");
    // O(1) GPU writes while promoted
    gpu_fill(&pool, &dev, id, 0, 4 * MB, 2);
    assert!(pool.telemetry().gpu_writes_skipped_promoted >= 1);
    // CPU touch demotes and sees fresh data
    assert_eq!(rd(p, 4096 * 5), SimulatedDiscreteDevice::expected(base + 4096 * 5, 2));
    assert!(!pool.is_promoted(id).unwrap());
    assert_eq!(pool.telemetry().demotions, 1);
}

#[test]
fn read_only_cpu_user_is_not_promoted() {
    // A resource the CPU keeps reading (without faults after first map) must
    // survive the probe and stay resident.
    let (pool, _dev) = pool(16 * MB, 8 * MB, 2);
    let id = pool.create_resource(MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    for _ in 0..12 {
        let _ = rd(p, 64);
        pool.end_frame();
    }
    assert!(!pool.is_promoted(id).unwrap());
    assert!(pool.telemetry().probe_faults > 0);
}

#[test]
fn gpu_write_conflict_merges_outside_range() {
    let (pool, dev) = pool(16 * MB, 8 * MB, 0);
    let id = pool.create_resource(MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    // CPU dirties a page but forgets to flush ...
    wr(p, 0, 0x1234);
    wr(p, 2048, 0x5678);
    // ... GPU writes only [2048, 4096) of that page.
    gpu_fill(&pool, &dev, id, 2048, 2048, 9);
    let t = pool.telemetry();
    assert_eq!(t.gpu_write_conflicts, 1);
    assert_eq!(rd(p, 0), 0x1234, "CPU bytes outside the GPU range must be preserved");
    assert_eq!(rd(p, 2048), SimulatedDiscreteDevice::expected(base + 2048, 9), "GPU wins inside its range");
}

#[test]
fn concurrent_writers_flusher_and_eviction_lose_nothing() {
    const THREADS: usize = 8;
    const REGION: usize = MB;
    let (pool, dev) = pool(64 * MB, 4 * MB, 0);
    let pool = Arc::new(pool);
    let id = pool.create_resource(THREADS * REGION).unwrap();
    let p = pool.resource_ptr(id).unwrap() as usize;
    let base = pool.resource_device_offset(id).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

    std::thread::scope(|s| {
        let flusher_pool = pool.clone();
        let flusher_stop = stop.clone();
        s.spawn(move || {
            while !flusher_stop.load(std::sync::atomic::Ordering::Relaxed) {
                flusher_pool.flush_cpu_writes();
                flusher_pool.end_frame();
            }
        });
        let mut writers = Vec::new();
        for t in 0..THREADS {
            writers.push(s.spawn(move || {
                let mut x: u32 = 0x9E3779B9 ^ t as u32;
                for iter in 0..20_000u32 {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    let word = (x as usize % (REGION / 4)) * 4;
                    let off = t * REGION + word;
                    wr(p as *mut u8, off, iter);
                    let back = rd(p as *mut u8, off);
                    assert_eq!(back, iter, "read-your-own-write violated");
                }
            }));
        }
        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    pool.flush_cpu_writes();
    // Device must equal what the CPU view shows, word by word.
    let mut mismatches = 0;
    for off in (0..THREADS * REGION).step_by(4) {
        if dev.read_u32(base + off) != rd(p as *mut u8, off) {
            mismatches += 1;
        }
    }
    assert_eq!(mismatches, 0, "lost writes detected");
}

#[test]
fn unified_mode_is_zero_copy() {
    let cfg = PoolConfig { size_bytes: 8 * MB, ram_budget_bytes: 8 * MB, mode: PoolMode::Unified, ..PoolConfig::default() };
    let pool = UmaPool::new(cfg, None).unwrap();
    let id = pool.create_resource(MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    wr(p, 0, 42);
    assert_eq!(rd(p, 0), 42);
    pool.gpu_wrote(id, 0, MB).unwrap();
    pool.flush_cpu_writes();
    pool.end_frame();
    let t = pool.telemetry();
    assert_eq!(t.faults, 0);
    assert_eq!(t.bytes_cpu_to_device + t.bytes_device_to_cpu, 0);
}

#[test]
fn resource_reuse_and_invalid_ids() {
    let (pool, _dev) = pool(8 * MB, 8 * MB, 0);
    let a = pool.create_resource(4 * MB).unwrap();
    let pa = pool.resource_ptr(a).unwrap();
    wr(pa, 0, 1);
    pool.destroy_resource(a).unwrap();
    assert_eq!(pool.resource_ptr(a), Err(UmaError::InvalidResource));
    assert_eq!(pool.gpu_wrote(a, 0, 4), Err(UmaError::InvalidResource));
    let b = pool.create_resource(8 * MB).unwrap(); // whole pool again after coalescing
    assert!(pool.gpu_wrote(b, 8 * MB - 4, 8).is_err());
    assert_eq!(pool.telemetry().resident_bytes, 0);
}
