# Benchmarks y Telemetría

Todas las mediciones se capturaron en hardware real:
* **GPU:** NVIDIA GeForce RTX 4050 Laptop GPU (`PCIe Gen4 x4`, 6 GB VRAM)
* **CPU:** 12 núcleos lógicos (Windows x86_64)
* **Backend:** VRAM real de DirectX 12 (`D3D12_HEAP_TYPE_DEFAULT`) mediante `D3D12DeviceMemory`

## Carga Mixta AAA de 120 Frames (`uma_profiler`)
Simula 216 MB de recursos virtuales unificados (G-Buffer 64 MB, Shadow Maps 64 MB, Physics Readback 16 MB, Uniforms Dinámicos 8 MB, Streaming 64 MB) bajo un **presupuesto de 32 MB de RAM**.

| Métrica | Sin Batching (v0.2 inicial) | Con Batching PCIe + Slab Off-Thread | Mejora |
| :--- | :---: | :---: | :---: |
| **Tiempo total (120 frames)** | 362.44 ms | **101.56 ms** | **3.57x más rápido** |
| **Traductor / frame (promedio)** | 2.684 ms (16.10% de 60 FPS) | **0.709 ms (4.25% de 60 FPS)** | **-73.6% tiempo** |
| **Frame total (`p50` / `p99` / `max`)** | 1,269 µs / 20,822 µs / 26,277 µs | **334.7 µs / 3,259 µs / 3,883.9 µs** | **6.4x mejor en p99** |
| **`Flush CPU → VRAM` (`p50` / `max`)** | 742.9 µs / 17,048.6 µs | **72.4 µs / 381.0 µs** | **44.7x menos pico** |
| **`end_frame` (`p50` / `p95`)** | 29.3 µs / 220.4 µs | **5.6 µs / 37.0 µs** | **~6x más rápido** |
| **Aceleración vs. Naive** | 31.4x | **89.1x** (`63.16 ms` → `0.709 ms`) | — |
| **Tráfico PCIe transferido** | 57.50 MB vs 18,240 MB naive | **57.50 MB** (**99.685% ahorro**) | — |
| **RAM residente pico** | 24.94 MB / 216 MB | **24.94 MB** (**88.45% ahorro**) | — |
| **Slab Hit Rate / Hot Refaults** | 100% / 0 | **100% / 0** | **0 errores** |

## Cómo ejecutarlo localmente
```powershell
powershell -ExecutionPolicy Bypass -File scripts/run_profiler.ps1
powershell -ExecutionPolicy Bypass -File scripts/run_rust_benchmark.ps1
```
