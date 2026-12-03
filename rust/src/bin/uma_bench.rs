//! uma_bench — benchmark + self-check for the QA architecture (v0.1).
//! Prints a JSON report on stdout (consumed by scripts/run_rust_benchmark.ps1).

use std::sync::Arc;
use std::time::Instant;
use uma_translator::*;

const MB: usize = 1024 * 1024;

struct Result_ {
    name: &'static str,
    passed: bool,
    naive_ms: f64,
    translator_ms: f64,
    naive_bytes: u64,
    translator_bytes: u64,
    notes: String,
    t: Telemetry,
}

impl Result_ {
    fn json(&self) -> String {
        let saved = if self.naive_bytes > 0 {
            100.0 * (self.naive_bytes as f64 - self.translator_bytes as f64) / self.naive_bytes as f64
        } else {
            0.0
        };
        format!(
            "{{\"test\":\"{}\",\"passed\":{},\"naive_ms\":{:.3},\"translator_ms\":{:.3},\"naive_transfer_bytes\":{},\"translator_transfer_bytes\":{},\"pcie_traffic_saved_pct\":{:.2},\"notes\":\"{}\",\"telemetry\":{}}}",
            self.name, self.passed, self.naive_ms, self.translator_ms, self.naive_bytes, self.translator_bytes, saved, self.notes, self.t.to_json()
        )
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn rd(p: *mut u8, off: usize) -> u32 {
    unsafe { std::ptr::read_volatile(p.add(off) as *const u32) }
}

fn wr(p: *mut u8, off: usize, v: u32) {
    unsafe { std::ptr::write_volatile(p.add(off) as *mut u32, v) }
}

fn make(size: usize, budget: usize, promote_after: u32) -> (UmaPool, Arc<SimulatedDiscreteDevice>) {
    let dev = Arc::new(SimulatedDiscreteDevice::new(size).expect("device"));
    let cfg = PoolConfig {
        size_bytes: size,
        ram_budget_bytes: budget,
        mode: PoolMode::Discrete,
        promote_after_frames: promote_after,
        ..PoolConfig::default()
    };
    (UmaPool::new(cfg, Some(dev.clone() as Arc<dyn DeviceMemory>)).expect("pool"), dev)
}

/// Full-copy baseline (what a naive translator does every sync).
fn naive_copy(src: *const u8, dst: *mut u8, len: usize) {
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
    std::hint::black_box(dst);
}

fn test_a() -> Result_ {
    let (pool, dev) = make(128 * MB, 64 * MB, 0);
    let id = pool.create_resource(64 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    let target = 33 * MB + 128;
    let mut host = vec![0u8; 64 * MB];

    dev.gpu_fill_pattern(base, 64 * MB, 0xCAFEBABE);
    let t0 = Instant::now();
    naive_copy(unsafe { dev.as_ptr().add(base) }, host.as_mut_ptr(), 64 * MB);
    let naive_val = u32::from_ne_bytes(host[target..target + 4].try_into().unwrap());
    let naive_ms = ms(t0);

    pool.reset_telemetry();
    let t0 = Instant::now();
    pool.gpu_wrote(id, 0, 64 * MB).unwrap();
    let v = rd(p, target);
    let tr_ms = ms(t0);
    let t = pool.telemetry();
    let exp = SimulatedDiscreteDevice::expected(base + target, 0xCAFEBABE);
    Result_ {
        name: "A_GpuWrite64MB_CpuRead4B",
        passed: v == exp && naive_val == exp && t.faults == 1,
        naive_ms,
        translator_ms: tr_ms,
        naive_bytes: (64 * MB) as u64,
        translator_bytes: t.bytes_device_to_cpu,
        notes: "on-demand 64 KiB block sync through alias view".into(),
        t,
    }
}

fn test_b() -> Result_ {
    let (pool, dev) = make(128 * MB, 64 * MB, 0);
    let id = pool.create_resource(64 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    let (o1, o2) = (4096 * 10, 4096 * 9000);
    // warm-up (first touch maps the blocks)
    wr(p, o1, 1);
    wr(p, o2, 2);
    pool.flush_cpu_writes();

    let host = vec![0u8; 64 * MB];
    let t0 = Instant::now();
    naive_copy(host.as_ptr(), unsafe { dev.as_ptr().add(base) }, 64 * MB);
    let naive_ms = ms(t0);

    pool.reset_telemetry();
    let t0 = Instant::now();
    wr(p, o1, 0xAABBCCDD);
    wr(p, o2, 0xEEFF0011);
    let s = pool.flush_cpu_writes();
    let tr_ms = ms(t0);
    let t = pool.telemetry();
    Result_ {
        name: "B_CpuWrite2Pages_Flush",
        passed: s.pages == 2 && dev.read_u32(base + o1) == 0xAABBCCDD && dev.read_u32(base + o2) == 0xEEFF0011,
        naive_ms,
        translator_ms: tr_ms,
        naive_bytes: (64 * MB) as u64,
        translator_bytes: t.bytes_cpu_to_device,
        notes: "steady state: write-fault tracking, 4 KiB upload granularity".into(),
        t,
    }
}

fn test_c() -> Result_ {
    let (pool, dev) = make(128 * MB, 64 * MB, 8);
    let id = pool.create_resource(32 * MB).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    let mut host = vec![0u8; 32 * MB];
    let frames = 60;

    let mut naive_ms = 0.0;
    for f in 0..frames {
        dev.gpu_fill_pattern(base, 32 * MB, f);
        let t0 = Instant::now();
        naive_copy(unsafe { dev.as_ptr().add(base) }, host.as_mut_ptr(), 32 * MB);
        naive_ms += ms(t0);
    }

    pool.reset_telemetry();
    let mut tr_ms = 0.0;
    for f in 0..frames {
        dev.gpu_fill_pattern(base, 32 * MB, f);
        let t0 = Instant::now();
        pool.gpu_wrote(id, 0, 32 * MB).unwrap();
        pool.end_frame();
        tr_ms += ms(t0);
    }
    let t = pool.telemetry();
    Result_ {
        name: "C_GpuOnly_60Frames",
        passed: t.bytes_device_to_cpu == 0 && t.faults == 0 && t.promotions == 1,
        naive_ms,
        translator_ms: tr_ms,
        naive_bytes: (frames as usize * 32 * MB) as u64,
        translator_bytes: t.bytes_device_to_cpu,
        notes: format!("promoted to GPU-only; {} gpu_wrote calls became O(1)", t.gpu_writes_skipped_promoted),
        t,
    }
}

fn test_d() -> Result_ {
    let (pool, dev) = make(64 * MB, 64 * MB, 0);
    let id = pool.create_resource(16 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap() as usize;
    let base = pool.resource_device_offset(id).unwrap();
    dev.gpu_fill_pattern(base, 16 * MB, 0x13572468);
    pool.gpu_wrote(id, 0, 16 * MB).unwrap();
    pool.reset_telemetry();
    let t0 = Instant::now();
    let errors: usize = std::thread::scope(|s| {
        let hs: Vec<_> = (0..4)
            .map(|tid| {
                s.spawn(move || {
                    let mut e = 0;
                    for i in 0..250usize {
                        let page = (tid * 250 + i) % (16 * MB / PAGE);
                        let off = page * PAGE + 16;
                        if rd(p as *mut u8, off) != SimulatedDiscreteDevice::expected(base + off, 0x13572468) {
                            e += 1;
                        }
                    }
                    e
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).sum()
    });
    let tr_ms = ms(t0);
    let t = pool.telemetry();
    Result_ {
        name: "D_Concurrent4Threads_1000Reads",
        passed: errors == 0 && t.faults <= 1000,
        naive_ms: 0.0,
        translator_ms: tr_ms,
        naive_bytes: (16 * MB) as u64,
        translator_bytes: t.bytes_device_to_cpu,
        notes: format!("{} faults for 1000 page reads (64 KiB coalescing)", t.faults),
        t,
    }
}

fn test_e() -> Result_ {
    let (pool, dev) = make(64 * MB, 64 * MB, 4);
    let id = pool.create_resource(8 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    dev.gpu_fill_pattern(base, 8 * MB, 1);
    pool.gpu_wrote(id, 0, 8 * MB).unwrap();
    for f in 0..3 {
        for pg in (0..8 * MB / PAGE).step_by(16) {
            let _ = rd(p, pg * PAGE);
        }
        let _ = f;
        pool.end_frame();
    }
    // cost of gpu_wrote while resident
    let t0 = Instant::now();
    pool.gpu_wrote(id, 0, 8 * MB).unwrap();
    let before_us = t0.elapsed().as_secs_f64() * 1e6;
    let mut frames = 0;
    while !pool.is_promoted(id).unwrap() && frames < 30 {
        pool.end_frame();
        frames += 1;
    }
    let t0 = Instant::now();
    pool.gpu_wrote(id, 0, 8 * MB).unwrap();
    let after_us = t0.elapsed().as_secs_f64() * 1e6;
    let resident_after = pool.telemetry().resident_bytes;
    dev.gpu_fill_pattern(base, 8 * MB, 77);
    pool.gpu_wrote(id, 0, 8 * MB).unwrap();
    let v = rd(p, 5 * PAGE);
    let t = pool.telemetry();
    Result_ {
        name: "E_Promotion_Demotion",
        passed: frames < 30 && resident_after == 0 && v == SimulatedDiscreteDevice::expected(base + 5 * PAGE, 77) && t.demotions == 1,
        naive_ms: before_us / 1000.0,
        translator_ms: after_us / 1000.0,
        naive_bytes: 0,
        translator_bytes: 0,
        notes: format!("promoted after {frames} idle frames; gpu_wrote {before_us:.1} us -> {after_us:.2} us; demoted on CPU read"),
        t,
    }
}

fn test_f() -> Result_ {
    let budget = 64 * MB;
    let (pool, dev) = make(512 * MB, budget, 0);
    let ids: Vec<_> = (0..6).map(|_| pool.create_resource(32 * MB).unwrap()).collect();
    for (i, &id) in ids.iter().enumerate() {
        let b = pool.resource_device_offset(id).unwrap();
        dev.gpu_fill_pattern(b, 32 * MB, i as u32 * 7919);
        pool.gpu_wrote(id, 0, 32 * MB).unwrap();
    }
    pool.reset_telemetry();
    let mut errors = 0;
    let t0 = Instant::now();
    for _pass in 0..3 {
        for (i, &id) in ids.iter().enumerate() {
            let p = pool.resource_ptr(id).unwrap();
            let b = pool.resource_device_offset(id).unwrap();
            for pg in 0..32 * MB / PAGE {
                let off = pg * PAGE + 8;
                if rd(p, off) != SimulatedDiscreteDevice::expected(b + off, i as u32 * 7919) {
                    errors += 1;
                }
            }
            pool.end_frame();
            pool.end_frame();
        }
    }
    let tr_ms = ms(t0);
    let t = pool.telemetry();
    let bound = (budget + 32 * MB) as u64; // elastic: soft watermark + one frame's working set
    Result_ {
        name: "F_LRU_Budget64MB_Over192MB",
        passed: errors == 0 && t.evictions > 0 && t.resident_bytes <= budget as u64 && t.peak_resident_bytes <= bound,
        naive_ms: 0.0,
        translator_ms: tr_ms,
        naive_bytes: 192 * MB as u64,
        translator_bytes: t.peak_resident_bytes,
        notes: format!(
            "peak resident {} MB (budget {} MB, elastic bound {} MB), {} evictions, {} errors",
            t.peak_resident_bytes / MB as u64,
            budget / MB,
            bound / MB as u64,
            t.evictions,
            errors
        ),
        t,
    }
}

fn test_g() -> Result_ {
    let (pool, dev) = make(128 * MB, 8 * MB, 0);
    let id = pool.create_resource(32 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();
    let n = 16 * MB / PAGE;
    let t0 = Instant::now();
    for pg in 0..n {
        wr(p, pg * PAGE, pg as u32 ^ 0xA5A5_0000);
    }
    for _ in 0..3 {
        pool.end_frame();
    }
    let ev_dirty = pool.telemetry().evictions;
    let s = pool.flush_cpu_writes();
    let mut ok = (0..n).step_by(13).all(|pg| dev.read_u32(base + pg * PAGE) == pg as u32 ^ 0xA5A5_0000);
    for _ in 0..4 {
        pool.end_frame();
    }
    ok &= (0..n).step_by(17).all(|pg| rd(p, pg * PAGE) == pg as u32 ^ 0xA5A5_0000);
    let tr_ms = ms(t0);
    let t = pool.telemetry();
    Result_ {
        name: "G_DirtyNeverEvicted",
        passed: ok && ev_dirty == 0 && s.pages == n && t.evictions > 0,
        naive_ms: 0.0,
        translator_ms: tr_ms,
        naive_bytes: 0,
        translator_bytes: t.bytes_cpu_to_device,
        notes: format!("16 MB dirty over 8 MB budget: 0 evictions while dirty; {} evictions after flush", t.evictions),
        t,
    }
}

fn test_h_real_d3d12() -> Result_ {
    let dev = Arc::new(D3D12DeviceMemory::new(32 * MB).expect("D3D12DeviceMemory"));
    let cfg = PoolConfig {
        size_bytes: 32 * MB,
        ram_budget_bytes: 8 * MB,
        mode: PoolMode::Discrete,
        promote_after_frames: 4,
        ..PoolConfig::default()
    };
    let pool = UmaPool::new(cfg, Some(dev.clone() as Arc<dyn DeviceMemory>)).expect("pool");
    let id = pool.create_resource(8 * MB).unwrap();
    let p = pool.resource_ptr(id).unwrap();
    let base = pool.resource_device_offset(id).unwrap();

    // Naive baseline: full 8 MB readback over PCIe from real D3D12 VRAM
    let mut host = vec![0u8; 8 * MB];
    dev.gpu_fill_pattern(base, 8 * MB, 0x2026_1203);
    let t0 = Instant::now();
    unsafe { dev.download(base, host.as_mut_ptr(), 8 * MB) };
    let naive_ms = ms(t0);

    // Translator: notify gpu_wrote, read 4 bytes on CPU, write 4 bytes, flush, then promote
    pool.reset_telemetry();
    let t0 = Instant::now();
    pool.gpu_wrote(id, 0, 8 * MB).unwrap();
    let v = rd(p, 4096 * 10 + 16);
    let exp = SimulatedDiscreteDevice::expected(base + 4096 * 10 + 16, 0x2026_1203);
    wr(p, 4096 * 20, 0xFACE_B00C);
    let s = pool.flush_cpu_writes();
    let vram_back = dev.read_u32(base + 4096 * 20);
    let tr_ms = ms(t0);
    let t = pool.telemetry();

    Result_ {
        name: "H_RealD3D12_VRAM_PCIe",
        passed: v == exp && s.pages == 1 && vram_back == 0xFACE_B00C,
        naive_ms,
        translator_ms: tr_ms,
        naive_bytes: (8 * MB) as u64,
        translator_bytes: t.bytes_device_to_cpu + t.bytes_cpu_to_device,
        notes: format!("real GPU '{}' over PCIe", dev.name()),
        t,
    }
}

fn main() {
    let backend = detect();
    let wall = Instant::now();
    let tests: Vec<fn() -> Result_> = vec![test_a, test_b, test_c, test_d, test_e, test_f, test_g, test_h_real_d3d12];
    let mut results = Vec::new();
    for t in tests {
        let r = t();
        eprintln!(
            "[{}] {:<32} naive {:>9.3} ms | translator {:>9.3} ms | faults {:>6} | avg fault {:>7.2} us | {}",
            if r.passed { "PASS" } else { "FAIL" },
            r.name,
            r.naive_ms,
            r.translator_ms,
            r.t.faults,
            r.t.avg_fault_us(),
            r.notes
        );
        results.push(r);
    }
    let pm = process_metrics();
    let all = results.iter().all(|r| r.passed);
    let race_free = {
        let (p, _) = make(BLOCK * 16, BLOCK * 16, 0);
        p.race_free_mapping()
    };
    println!(
        "{{\"engine\":\"rust-v0.1\",\"all_passed\":{},\"wall_ms\":{:.3},\"race_free_mapping\":{},\"backend\":{},\"process\":{{\"working_set_mb\":{:.2},\"peak_working_set_mb\":{:.2},\"private_mb\":{:.2},\"os_page_faults\":{},\"cpu_user_ms\":{:.1},\"cpu_kernel_ms\":{:.1}}},\"results\":[{}]}}",
        all,
        ms(wall),
        race_free,
        backend.to_json(),
        pm.working_set_bytes as f64 / MB as f64,
        pm.peak_working_set_bytes as f64 / MB as f64,
        pm.private_bytes as f64 / MB as f64,
        pm.os_page_faults,
        pm.cpu_user_ms,
        pm.cpu_kernel_ms,
        results.iter().map(|r| r.json()).collect::<Vec<_>>().join(",")
    );
    std::process::exit(if all { 0 } else { 1 });
}
