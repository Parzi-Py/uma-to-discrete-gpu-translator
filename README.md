# UMA Translator (`uma-translator`)

**[Leer en Español](README.es.md)** | **[English Docs](docs/en/ARCHITECTURE.md)** | **[Documentación en Español](docs/es/ARQUITECTURA.md)**

A universal, low-overhead **Unified Memory Architecture (UMA) → Discrete Memory (CPU RAM + GPU VRAM)** translator written in **Rust** (with zero external crate dependencies and a C ABI for C/C++ integration).

Designed for compatibility layers, emulators, and graphics engines that expose a single unified CPU/GPU address space on hardware where RAM and VRAM are physically separated by PCIe.

---

## Key Features
* **2 Hardware Routes Only:**
  * `Unified`: zero-copy pass-through on real UMA hardware (APUs, Steam Deck, Strix Halo).
  * `Discrete`: one universal route for any PCIe discrete GPU (NVIDIA, AMD, Intel) with or without ReBAR.
* **Zero-RAM Virtual Reservation:** Uses Windows placeholders (`VirtualAlloc2` + `MEM_RESERVE_PLACEHOLDER`) so virtual pools consume **0 bytes** of physical RAM until touched.
* **Race-Free Double-Mapped 64 KiB Blocks:** Each resident block is backed by a pagefile section mapped into a private alias view (for filling/reading) and a public view (exposed to the application), preventing torn reads.
* **Per-Page State Machine (`DEVICE` / `CLEAN` / `DIRTY`):** Enforced via `VirtualProtect` + a lock-safe Vectored Exception Handler (`AddVectoredExceptionHandler`).
* **Runtime Promotion (`GPU-Only`):** Resources untouched by the CPU for `N` frames are promoted to VRAM-only (`0` resident RAM, `O(1)` `gpu_wrote` notifications) and demoted on demand if touched again.
* **Elastic LRU Over Clean Blocks Only:** Never evicts `DIRTY` pages (zero data loss, zero emergency flushes).
* **Batched PCIe Uploads + Off-Thread Slab Refill:** `flush_cpu_writes()` batches all dirty pages into a single `ExecuteCommandLists` + single fence wait per frame, while a background thread refills pre-allocated sections.
* **Real DirectX 12 VRAM Backend & C ABI:** Includes `D3D12DeviceMemory` and `uma_translator.h` / `uma_translator.dll`.

---

## Measured Performance (RTX 4050 Laptop GPU, 120-frame AAA workload)
* **Translator time / frame:** **0.709 ms** (`4.25%` of a 60 FPS budget; `p50 = 334.7 µs`, `p99 = 3,259 µs`) — **89.1x faster** than naive full-buffer synchronization (`63.16 ms/frame`).
* **PCIe traffic saved:** **99.685%** (`57.50 MB` transferred vs. `18,240.00 MB` naive).
* **RAM saved:** **88.45%** (`24.94 MB` peak resident RAM for a `216 MB` virtual pool).
* **Data integrity errors:** `0`.

See [Benchmarks (EN)](docs/en/BENCHMARKS.md) for full details.

---

## Quick Start

### Requirements
* Windows 10 (1803+) or Windows 11 (x64)
* Rust toolchain (`1.75+`, tested on `1.100.1` `x86_64-pc-windows-msvc`) + MSVC Linker (Visual Studio 2022)

### Build & Test
```powershell
cd rust
cargo build --release
cargo test --release --test correctness
cargo test --release --test d3d12_vram   # requires a DirectX 12 GPU
```

### Run the 120-Frame Profiler
```powershell
powershell -ExecutionPolicy Bypass -File scripts/run_profiler.ps1
```

---

## Documentation
* **English:**
  * [Architecture & QA Design](docs/en/ARCHITECTURE.md)
  * [Integration Guide (Rust & C/C++)](docs/en/INTEGRATION.md)
  * [Benchmarks & Telemetry](docs/en/BENCHMARKS.md)
* **Español:**
  * [Arquitectura y Diseño QA](docs/es/ARQUITECTURA.md)
  * [Guía de Integración (Rust y C/C++)](docs/es/INTEGRACION.md)
  * [Benchmarks y Telemetría](docs/es/BENCHMARKS.md)

## License
[MIT](LICENSE)
