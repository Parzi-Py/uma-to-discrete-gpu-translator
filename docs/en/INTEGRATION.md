# Integration Guide (Rust & C/C++)

## 1. Using from Rust
Add the crate from `rust/` (or via Git) and wrap your GPU device or use the built-in `D3D12DeviceMemory`:

```rust
use std::sync::Arc;
use uma_translator::*;

let pool_bytes = 256 * 1024 * 1024;
let ram_budget = 32 * 1024 * 1024;

let dev = Arc::new(D3D12DeviceMemory::new(pool_bytes)?);
let cfg = PoolConfig {
    size_bytes: pool_bytes,
    ram_budget_bytes: ram_budget,
    mode: detect().mode,
    ..PoolConfig::default()
};

let pool = UmaPool::new(cfg, Some(dev.clone()))?;
let res = pool.create_resource(4 * 1024 * 1024)?;
let ptr = pool.resource_ptr(res)?;

// CPU reads/writes `ptr` freely as if memory were unified.
// Before submitting GPU work:
pool.flush_cpu_writes();

// After GPU fence signals that GPU wrote [offset, offset + len):
pool.gpu_wrote(res, 0, 4 * 1024 * 1024)?;

// At end of frame:
pool.end_frame();
```

## 2. Using from C / C++ (`uma_translator.dll`)
Include `rust/include/uma_translator.h` and link against `uma_translator.dll.lib`:

```c
#include "uma_translator.h"

UmaHandle* uma = NULL;
// Pass NULL for raw_d3d12_device to auto-create on the primary GPU,
// or pass your existing ID3D12Device*.
uma_pool_create_d3d12(32ULL * 1024 * 1024, 8ULL * 1024 * 1024, device, &uma);

uint32_t res_id = 0;
uma_resource_create(uma, 4ULL * 1024 * 1024, &res_id);
void* cpu_ptr = uma_resource_ptr(uma, res_id);

// Frame loop:
uma_flush_cpu_writes(uma);
// ... submit GPU work ...
uma_gpu_wrote(uma, res_id, 0, 4ULL * 1024 * 1024);
uma_end_frame(uma);

// Cleanup:
uma_resource_destroy(uma, res_id);
uma_pool_destroy(uma);
```

See `dx12_demo/dx12_uma_demo.cpp` for a complete working C++ example.
