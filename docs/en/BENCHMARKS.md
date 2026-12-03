# Benchmarks & Telemetry

All measurements below were captured on:
* **GPU:** NVIDIA GeForce RTX 4050 Laptop GPU (`PCIe Gen4 x4`, 6 GB VRAM)
* **CPU:** 12 logical cores (x86_64 Windows)
* **Backend:** Real DirectX 12 VRAM (`D3D12_HEAP_TYPE_DEFAULT`) via `D3D12DeviceMemory`

## 120-Frame AAA Mixed Workload (`uma_profiler`)
Simulates 216 MB of virtual unified resources (G-Buffer 64 MB, Shadow Maps 64 MB, Physics Readback 16 MB, Dynamic Uniforms 8 MB, Streaming Chunks 64 MB) under a **32 MB RAM budget**.

| Metric | Without Batching (v0.2 initial) | With PCIe Batching + Off-Thread Slab | Improvement |
| :--- | :---: | :---: | :---: |
| **Total time (120 frames)** | 362.44 ms | **101.56 ms** | **3.57x faster** |
| **Avg translator / frame** | 2.684 ms (16.10% of 60 FPS) | **0.709 ms (4.25% of 60 FPS)** | **-73.6% time** |
| **Frame total (`p50` / `p99` / `max`)** | 1,269 µs / 20,822 µs / 26,277 µs | **334.7 µs / 3,259 µs / 3,883.9 µs** | **6.4x better p99** |
| **`Flush CPU → VRAM` (`p50` / `max`)** | 742.9 µs / 17,048.6 µs | **72.4 µs / 381.0 µs** | **44.7x lower peak** |
| **`end_frame` (`p50` / `p95`)** | 29.3 µs / 220.4 µs | **5.6 µs / 37.0 µs** | **~6x faster** |
| **Speedup vs. Naive full-sync** | 31.4x | **89.1x** (`63.16 ms` → `0.709 ms`) | — |
| **PCIe traffic transferred** | 57.50 MB vs 18,240 MB naive | **57.50 MB** (**99.685% saved**) | — |
| **Peak resident RAM** | 24.94 MB / 216 MB | **24.94 MB** (**88.45% saved**) | — |
| **Slab Hit Rate / Hot Refaults** | 100% / 0 | **100% / 0** | **0 errors** |

## Running Locally
```powershell
powershell -ExecutionPolicy Bypass -File scripts/run_profiler.ps1
powershell -ExecutionPolicy Bypass -File scripts/run_rust_benchmark.ps1
```
