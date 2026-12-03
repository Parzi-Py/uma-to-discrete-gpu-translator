//! uma_profiler — Realistic AAA open-world workload profiler over real D3D12 VRAM.
//! Measures per-frame translation overhead, PCIe bus traffic, RAM efficiency,
//! promotion/LRU behavior, and latency percentiles (p50/p95/p99/max).

use std::sync::Arc;
use std::time::Instant;
use uma_translator::*;

const MB: usize = 1024 * 1024;
const FRAMES: usize = 120;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn rd(p: *mut u8, off: usize) -> u32 {
    unsafe { std::ptr::read_volatile(p.add(off) as *const u32) }
}

fn wr(p: *mut u8, off: usize, v: u32) {
    unsafe { std::ptr::write_volatile(p.add(off) as *mut u32, v) }
}

fn main() {
    let pool_size = 256 * MB;
    let ram_budget = 32 * MB; // 8x overcommit vs virtual pool

    let dev = Arc::new(D3D12DeviceMemory::new(pool_size).expect("D3D12DeviceMemory"));
    let cfg = PoolConfig {
        size_bytes: pool_size,
        ram_budget_bytes: ram_budget,
        mode: PoolMode::Discrete,
        promote_after_frames: 6,
        slab_capacity: 64,
        ..PoolConfig::default()
    };
    let pool = UmaPool::new(cfg, Some(dev.clone() as Arc<dyn DeviceMemory>)).expect("UmaPool");

    // AAA-style mixed resources
    let gbuffer = pool.create_resource(64 * MB).unwrap();
    let shadows = pool.create_resource(64 * MB).unwrap();
    let physics = pool.create_resource(16 * MB).unwrap();
    let uniforms = pool.create_resource(8 * MB).unwrap();
    let streaming = pool.create_resource(64 * MB).unwrap();

    let p_phys = pool.resource_ptr(physics).unwrap();
    let p_uni = pool.resource_ptr(uniforms).unwrap();
    let p_stream = pool.resource_ptr(streaming).unwrap();

    let b_phys = pool.resource_device_offset(physics).unwrap();
    let b_stream = pool.resource_device_offset(streaming).unwrap();

    // Pre-populate real VRAM once (simulates initial GPU/streaming load)
    dev.gpu_fill_pattern(b_phys, 16 * MB, 0x1111_0000);
    dev.gpu_fill_pattern(b_stream, 64 * MB, 0x2222_0000);

    // Measure naive baseline cost for 1 frame of full sync (216 MB total resources)
    let mut naive_scratch = vec![0u8; 16 * MB];
    let t_naive = Instant::now();
    unsafe {
        dev.download(b_phys, naive_scratch.as_mut_ptr(), 16 * MB);
    }
    let naive_16mb_ms = t_naive.elapsed().as_secs_f64() * 1000.0;
    // Extrapolate naive full-pool (144 MB/frame GPU-written + 8 MB CPU-written = 152 MB/frame)
    let naive_bytes_per_frame: u64 = (64 + 64 + 16 + 8) * MB as u64;
    let naive_total_bytes: u64 = naive_bytes_per_frame * FRAMES as u64;
    let naive_est_ms_per_frame = naive_16mb_ms * (152.0 / 16.0);

    pool.reset_telemetry();

    let mut frame_trans_us = Vec::with_capacity(FRAMES);
    let mut flush_us = Vec::with_capacity(FRAMES);
    let mut gpu_wrote_us = Vec::with_capacity(FRAMES);
    let mut end_frame_us = Vec::with_capacity(FRAMES);
    let mut cpu_read_us = Vec::with_capacity(FRAMES);

    let mut useful_cpu_read_bytes: u64 = 0;
    let mut useful_cpu_write_bytes: u64 = 0;
    let mut errors: u64 = 0;

    let total_wall = Instant::now();
    for f in 0..FRAMES {
        // 1. CPU updates 8 scattered pages in Dynamic_Uniforms (32 bytes useful data)
        for k in 0..8 {
            let off = ((f * 13 + k * 7) % (8 * MB / PAGE)) * PAGE + 16;
            wr(p_uni, off, (f as u32) ^ (k as u32));
            useful_cpu_write_bytes += 4;
        }

        // 2. Flush CPU writes -> GPU VRAM before submit
        let t0 = Instant::now();
        let _ = pool.flush_cpu_writes();
        let dt_flush = t0.elapsed().as_secs_f64() * 1e6;

        // 3. Simulated GPU work: update Physics_Readback (1st 256 KB) & notify all GPU-written RTs
        if f % 4 == 0 {
            dev.gpu_fill_pattern(b_phys, 256 * 1024, 0x3300_0000 + f as u32);
        }
        let t1 = Instant::now();
        pool.gpu_wrote(gbuffer, 0, 64 * MB).unwrap();
        pool.gpu_wrote(shadows, 0, 64 * MB).unwrap();
        if f % 4 == 0 {
            pool.gpu_wrote(physics, 0, 256 * 1024).unwrap();
        }
        let dt_gpu_wrote = t1.elapsed().as_secs_f64() * 1e6;

        // 4. CPU reads 4 scattered words from Physics_Readback (triggers VEH only when dirty)
        let t2 = Instant::now();
        for k in 0..4 {
            let off = k * BLOCK + 64;
            let got = rd(p_phys, off);
            let seed = 0x3300_0000 + ((f / 4) * 4) as u32;
            let exp = SimulatedDiscreteDevice::expected(b_phys + off, seed);
            if got != exp {
                errors += 1;
            }
            useful_cpu_read_bytes += 4;
        }
        // Every 3 frames, CPU streams 1 MB across Streaming_World_Chunks (pressures 32 MB LRU budget)
        if f % 3 == 0 {
            let chunk_base = ((f / 3) * MB) % (64 * MB);
            for blk in 0..(MB / BLOCK) {
                let off = chunk_base + blk * BLOCK + 8;
                let got = rd(p_stream, off);
                let exp = SimulatedDiscreteDevice::expected(b_stream + off, 0x2222_0000);
                if got != exp {
                    errors += 1;
                }
                useful_cpu_read_bytes += 4;
            }
        }
        let dt_read = t2.elapsed().as_secs_f64() * 1e6;

        // 5. End of frame maintenance (promotion + elastic LRU + slab refill)
        let t3 = Instant::now();
        pool.end_frame();
        let dt_end = t3.elapsed().as_secs_f64() * 1e6;

        flush_us.push(dt_flush);
        gpu_wrote_us.push(dt_gpu_wrote);
        cpu_read_us.push(dt_read);
        end_frame_us.push(dt_end);
        frame_trans_us.push(dt_flush + dt_gpu_wrote + dt_read + dt_end);
    }
    let total_wall_ms = total_wall.elapsed().as_secs_f64() * 1000.0;

    let t = pool.telemetry();
    let pm = process_metrics();
    let backend = detect();

    frame_trans_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    flush_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    gpu_wrote_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    end_frame_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    cpu_read_us.sort_by(|a, b| a.partial_cmp(b).unwrap());

    let total_translator_ms = frame_trans_us.iter().sum::<f64>() / 1000.0;
    let avg_frame_trans_ms = total_translator_ms / FRAMES as f64;
    let total_pcie_bytes = t.bytes_device_to_cpu + t.bytes_cpu_to_device;
    let pcie_saved_pct = 100.0 * (naive_total_bytes as f64 - total_pcie_bytes as f64) / naive_total_bytes as f64;
    let slab_total = t.slab_hits + t.slab_misses;
    let slab_hit_pct = if slab_total > 0 { 100.0 * t.slab_hits as f64 / slab_total as f64 } else { 100.0 };
    let gpu_skip_pct = if t.gpu_write_calls > 0 {
        100.0 * t.gpu_writes_skipped_promoted as f64 / t.gpu_write_calls as f64
    } else {
        0.0
    };
    let virtual_allocated_bytes: u64 = (64 + 64 + 16 + 8 + 64) * MB as u64;
    let ram_saved_pct = 100.0 * (virtual_allocated_bytes as f64 - t.peak_resident_bytes as f64) / virtual_allocated_bytes as f64;

    println!(
        "{{\
        \"frames\":{},\
        \"errors\":{},\
        \"total_wall_ms\":{:.3},\
        \"total_translator_ms\":{:.3},\
        \"avg_frame_translator_ms\":{:.3},\
        \"frame_budget_60fps_pct\":{:.2},\
        \"naive_est_ms_per_frame\":{:.3},\
        \"speedup_vs_naive\":{:.2},\
        \"latencies_us\":{{\
            \"frame_total\":{{\"p50\":{:.1},\"p95\":{:.1},\"p99\":{:.1},\"max\":{:.1}}},\
            \"flush_cpu_to_gpu\":{{\"p50\":{:.1},\"p95\":{:.1},\"max\":{:.1}}},\
            \"gpu_wrote_notify\":{{\"p50\":{:.1},\"p95\":{:.1},\"max\":{:.1}}},\
            \"cpu_read_with_veh\":{{\"p50\":{:.1},\"p95\":{:.1},\"max\":{:.1}}},\
            \"end_frame_maint\":{{\"p50\":{:.1},\"p95\":{:.1},\"max\":{:.1}}},\
            \"single_fault_avg_us\":{:.2},\
            \"single_fault_max_us\":{:.2}\
        }},\
        \"bus_pcie\":{{\
            \"device_to_cpu_bytes\":{},\
            \"cpu_to_device_bytes\":{},\
            \"total_transfer_bytes\":{},\
            \"naive_total_bytes\":{},\
            \"pcie_saved_pct\":{:.3},\
            \"throughput_mb_s\":{:.2},\
            \"useful_cpu_bytes\":{}\
        }},\
        \"memory\":{{\
            \"virtual_allocated_mb\":{},\
            \"ram_budget_mb\":{},\
            \"peak_resident_mb\":{:.2},\
            \"ram_saved_pct\":{:.2},\
            \"os_working_set_mb\":{:.2},\
            \"os_peak_working_set_mb\":{:.2},\
            \"os_private_mb\":{:.2}\
        }},\
        \"efficiency\":{{\
            \"slab_hit_pct\":{:.2},\
            \"promotions\":{},\
            \"demotions\":{},\
            \"gpu_writes_skipped_pct\":{:.2},\
            \"evictions\":{},\
            \"hot_refaults\":{},\
            \"faults\":{},\
            \"spurious_faults\":{}\
        }},\
        \"process\":{{\"cpu_user_ms\":{:.1},\"cpu_kernel_ms\":{:.1},\"os_page_faults\":{}}},\
        \"backend\":{},\
        \"telemetry\":{}\
        }}",
        FRAMES,
        errors,
        total_wall_ms,
        total_translator_ms,
        avg_frame_trans_ms,
        (avg_frame_trans_ms / 16.667) * 100.0,
        naive_est_ms_per_frame,
        if avg_frame_trans_ms > 0.0 { naive_est_ms_per_frame / avg_frame_trans_ms } else { 0.0 },
        percentile(&frame_trans_us, 0.50),
        percentile(&frame_trans_us, 0.95),
        percentile(&frame_trans_us, 0.99),
        *frame_trans_us.last().unwrap_or(&0.0),
        percentile(&flush_us, 0.50),
        percentile(&flush_us, 0.95),
        *flush_us.last().unwrap_or(&0.0),
        percentile(&gpu_wrote_us, 0.50),
        percentile(&gpu_wrote_us, 0.95),
        *gpu_wrote_us.last().unwrap_or(&0.0),
        percentile(&cpu_read_us, 0.50),
        percentile(&cpu_read_us, 0.95),
        *cpu_read_us.last().unwrap_or(&0.0),
        percentile(&end_frame_us, 0.50),
        percentile(&end_frame_us, 0.95),
        *end_frame_us.last().unwrap_or(&0.0),
        t.avg_fault_us(),
        t.fault_ns_max as f64 / 1000.0,
        t.bytes_device_to_cpu,
        t.bytes_cpu_to_device,
        total_pcie_bytes,
        naive_total_bytes,
        pcie_saved_pct,
        (total_pcie_bytes as f64 / MB as f64) / (total_wall_ms / 1000.0),
        useful_cpu_read_bytes + useful_cpu_write_bytes,
        virtual_allocated_bytes / MB as u64,
        ram_budget / MB,
        t.peak_resident_bytes as f64 / MB as f64,
        ram_saved_pct,
        pm.working_set_bytes as f64 / MB as f64,
        pm.peak_working_set_bytes as f64 / MB as f64,
        pm.private_bytes as f64 / MB as f64,
        slab_hit_pct,
        t.promotions,
        t.demotions,
        gpu_skip_pct,
        t.evictions,
        t.hot_refaults,
        t.faults,
        t.spurious_faults,
        pm.cpu_user_ms,
        pm.cpu_kernel_ms,
        pm.os_page_faults,
        backend.to_json(),
        t.to_json()
    );

    if errors > 0 {
        std::process::exit(1);
    }
}
