# Guía de Integración (Rust y C/C++)

## 1. Uso desde Rust
Importa el crate desde `rust/` (o por Git) y usa `D3D12DeviceMemory` o implementa tu propio `DeviceMemory`:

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

// La CPU lee/escribe `ptr` libremente como si fuera memoria unificada.
// Antes de enviar comandos a la GPU:
pool.flush_cpu_writes();

// Tras la señal del fence indicando que la GPU escribió [offset, offset + len):
pool.gpu_wrote(res, 0, 4 * 1024 * 1024)?;

// Al final de cada frame:
pool.end_frame();
```

## 2. Uso desde C / C++ (`uma_translator.dll`)
Incluye `rust/include/uma_translator.h` y enlaza contra `uma_translator.dll.lib`:

```c
#include "uma_translator.h"

UmaHandle* uma = NULL;
// Pasa NULL en raw_d3d12_device para crear uno en la GPU principal,
// o pasa tu ID3D12Device* existente.
uma_pool_create_d3d12(32ULL * 1024 * 1024, 8ULL * 1024 * 1024, device, &uma);

uint32_t res_id = 0;
uma_resource_create(uma, 4ULL * 1024 * 1024, &res_id);
void* cpu_ptr = uma_resource_ptr(uma, res_id);

// Bucle por frame:
uma_flush_cpu_writes(uma);
// ... enviar trabajo a la GPU ...
uma_gpu_wrote(uma, res_id, 0, 4ULL * 1024 * 1024);
uma_end_frame(uma);

// Liberación:
uma_resource_destroy(uma, res_id);
uma_pool_destroy(uma);
```

Revisa `dx12_demo/dx12_uma_demo.cpp` para ver un ejemplo completo en C++ conectado a DirectX 12.
