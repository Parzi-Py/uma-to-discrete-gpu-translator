# UMA Translator (`uma-translator`)

**[Read in English](README.md)** | **[Documentación en Español](docs/es/ARQUITECTURA.md)** | **[English Docs](docs/en/ARCHITECTURE.md)**

Traductor universal de bajo consumo de recursos para convertir **Memoria Unificada (UMA) → Memoria Discreta (RAM de CPU + VRAM de GPU)**, escrito en **Rust** (sin dependencias externas y con ABI C para integración desde C/C++).

Diseñado para capas de compatibilidad, emuladores y motores gráficos que asumen un único espacio de direcciones compartido entre CPU y GPU sobre PCs donde la RAM y la VRAM están separadas por el bus PCIe.

---

## Características Principales
* **Solo 2 Rutas de Hardware:**
  * `Unified`: ruta *zero-copy* directa en hardware con UMA real (APUs, Steam Deck, Strix Halo).
  * `Discrete`: una única ruta universal para cualquier GPU PCIe discreta (NVIDIA, AMD, Intel), con o sin ReBAR.
* **Reserva Virtual sin Consumo de RAM:** Usa *placeholders* de Windows (`VirtualAlloc2` + `MEM_RESERVE_PLACEHOLDER`), consumiendo **0 bytes** de RAM física hasta que un bloque se toca realmente.
* **Bloques de 64 KiB con Doble Mapeo:** Cada bloque residente se respalda con una sección mapeada en una vista *alias* privada (para rellenar/leer) y una vista pública (visible para la aplicación), evitando lecturas parciales (*torn reads*).
* **Máquina de Estados por Página (`DEVICE` / `CLEAN` / `DIRTY`):** Controlada mediante `VirtualProtect` + un *Vectored Exception Handler* (`AddVectoredExceptionHandler`) seguro sin asignaciones dinámicas.
* **Promoción en Tiempo de Ejecución (`GPU-Only`):** Los recursos que la CPU no toca durante `N` frames se promueven a solo-VRAM (`0` RAM residente, `gpu_wrote` en `O(1)`) y se degradan bajo demanda si vuelven a leerse.
* **LRU Elástico solo sobre Bloques Limpios:** Nunca expulsa páginas `DIRTY` (cero pérdida de datos y cero *flushes* de emergencia).
* **Batching PCIe + Slab en Segundo Plano:** `flush_cpu_writes()` agrupa todas las páginas sucias del frame en un único `ExecuteCommandLists` + un único *fence*, mientras un hilo secundario rellena las secciones pre-creadas.
* **Backend DirectX 12 Real y ABI C:** Incluye `D3D12DeviceMemory` y `uma_translator.h` / `uma_translator.dll`.

---

## Rendimiento Medido (RTX 4050 Laptop GPU, carga AAA de 120 frames)
* **Tiempo de traductor / frame:** **0.709 ms** (`4.25%` del presupuesto de 60 FPS; `p50 = 334.7 µs`, `p99 = 3,259 µs`) — **89.1x más rápido** que sincronizar el buffer completo (*Naive*: `63.16 ms/frame`).
* **Tráfico PCIe ahorrado:** **99.685%** (`57.50 MB` transferidos frente a `18,240.00 MB` en *Naive*).
* **RAM ahorrada:** **88.45%** (`24.94 MB` pico residente para `216 MB` virtuales).
* **Errores de integridad de datos:** `0`.

Consulta [Benchmarks (ES)](docs/es/BENCHMARKS.md) para ver todas las métricas y percentiles.

---

## Inicio Rápido

### Requisitos
* Windows 10 (1803+) o Windows 11 (x64)
* Rust (`1.75+`, probado en `1.100.1` `x86_64-pc-windows-msvc`) + Linker MSVC (Visual Studio 2022)

### Compilar y Probar
```powershell
cd rust
cargo build --release
cargo test --release --test correctness
cargo test --release --test d3d12_vram   # requiere GPU con DirectX 12
```

### Ejecutar el Profiler de 120 Frames
```powershell
powershell -ExecutionPolicy Bypass -File scripts/run_profiler.ps1
```

---

## Documentación
* **Español:**
  * [Arquitectura y Diseño QA](docs/es/ARQUITECTURA.md)
  * [Guía de Integración (Rust y C/C++)](docs/es/INTEGRACION.md)
  * [Benchmarks y Telemetría](docs/es/BENCHMARKS.md)
* **English:**
  * [Architecture & QA Design](docs/en/ARCHITECTURE.md)
  * [Integration Guide (Rust & C/C++)](docs/en/INTEGRATION.md)
  * [Benchmarks & Telemetry](docs/en/BENCHMARKS.md)

## Licencia
[MIT](LICENSE)
