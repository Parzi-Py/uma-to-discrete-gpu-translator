# Architecture & QA Design

## 1. The Problem
In Unified Memory Architecture (UMA) systems (such as consoles or APUs), CPU and GPU share the same physical memory pool. On traditional discrete-GPU PCs, system RAM and GPU VRAM are separated by the PCIe bus. Naive translation layers that unconditionally copy buffers back and forth cause:
* **PCIe bus saturation** and pipeline stalls (`1–24 FPS` in complex titles).
* **Extreme RAM bloat** (`22–52 GB` reported in community console-to-PC experiments).

## 2. The 2-Route QA Architecture
To maximize reliability, hardware universality, and resource efficiency, `uma-translator` enforces **only two hardware routes** (`src/backend.rs`):
1. **`Unified`:** Selected when DXGI/D3D12 reports `UMA == TRUE` (APUs). Operates zero-copy with zero page faults.
2. **`Discrete`:** Universal route for **any** PCIe GPU (NVIDIA, AMD, Intel), regardless of ReBAR support.

## 3. Core Mechanisms (`src/pool.rs`)
* **Placeholder Reservation:** Reserves the entire virtual pool using `VirtualAlloc2(..., MEM_RESERVE_PLACEHOLDER)` and splits it into 64 KiB placeholders (`0` bytes of physical RAM consumed up front).
* **Double-Mapped 64 KiB Blocks:** Each resident 64 KiB block is backed by a pagefile section mapped twice:
  * **Alias view** (private): used by the translator to download/upload bytes from/to VRAM.
  * **Public view** (in the placeholder): exposed to the application, protected per 4 KiB page.
  This prevents torn reads while a page is being populated.
* **Per-Page State Machine:**
  * `DEVICE` → `PAGE_NOACCESS` (GPU has newer data or block not resident).
  * `CLEAN` → `PAGE_READONLY` (CPU and VRAM match).
  * `DIRTY` → `PAGE_READWRITE` (CPU wrote new bytes; queued for `flush_cpu_writes()`).
* **Vectored Exception Handler (`src/veh.rs`):** Lock-safe, zero-allocation handler with a static in-flight counter per pool slot so a pool can never be freed while a fault is executing.
* **Runtime Promotion (`GPU-Only`):** If a resource has no CPU touches for `promote_after_frames`, it is probed for 1 frame and unmapped from RAM. Subsequent `gpu_wrote()` calls become `O(1)` no-ops. Any future CPU read/write demotes it seamlessly.
* **Elastic LRU (CLOCK) Over Clean Blocks Only:** When resident RAM exceeds `soft_watermark * ram_budget_bytes`, clean blocks are probed and evicted down to `low_watermark`. **`DIRTY` blocks are never evicted.**
* **Batched PCIe Transfers & Off-Thread Slab (`src/d3d12_device.rs`):**
  * `flush_cpu_writes()` copies dirty pages into a pre-allocated scratch buffer, releases block locks, and submits **all** `CopyBufferRegion` commands in **one** `ExecuteCommandLists` + **one** fence wait.
  * A dedicated background thread (`uma-slab-refill`) replenishes pre-created 64 KiB sections when the slab drops below 50%.
