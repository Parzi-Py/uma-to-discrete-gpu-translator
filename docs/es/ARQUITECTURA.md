# Arquitectura y Diseño QA

## 1. El Problema
En sistemas con Memoria Unificada (UMA, como consolas o APUs), la CPU y la GPU comparten el mismo espacio físico de memoria. En un PC tradicional con GPU discreta, la RAM del sistema y la VRAM están separadas por el bus PCIe. Las capas de traducción ingenuas que copian buffers completos provocan:
* **Saturación del bus PCIe** y bloqueos del *pipeline* (`1–24 FPS` en títulos complejos).
* **Consumo extremo de RAM** (picos de `22–52 GB` observados en ports comunitarios).

## 2. Arquitectura QA de 2 Rutas
Para maximizar la estabilidad, la universalidad en hardware y el ahorro de recursos, `uma-translator` usa **únicamente dos rutas** (`src/backend.rs`):
1. **`Unified`:** Se selecciona cuando DXGI/D3D12 reporta `UMA == TRUE` (APUs). Opera en modo *zero-copy* sin *page faults*.
2. **`Discrete`:** Ruta universal para **cualquier** GPU PCIe (NVIDIA, AMD, Intel), independientemente de si tiene ReBAR o no.

## 3. Mecanismos Centrales (`src/pool.rs`)
* **Reserva con *Placeholders*:** Reserva el pool virtual completo con `VirtualAlloc2(..., MEM_RESERVE_PLACEHOLDER)` y lo divide en bloques de 64 KiB (`0` bytes de RAM física consumidos inicialmente).
* **Bloques de 64 KiB con Doble Mapeo:** Cada bloque residente usa una sección de memoria mapeada dos veces:
  * **Vista *alias*** (privada): usada por el traductor para leer o escribir bytes desde/hacia VRAM.
  * **Vista pública** (en el *placeholder*): expuesta a la aplicación, con permisos por página de 4 KiB.
  Esto evita lecturas parciales (*torn reads*) mientras se rellena una página.
* **Máquina de Estados por Página:**
  * `DEVICE` → `PAGE_NOACCESS` (la GPU tiene datos más recientes o el bloque no es residente).
  * `CLEAN` → `PAGE_READONLY` (CPU y VRAM coinciden).
  * `DIRTY` → `PAGE_READWRITE` (la CPU escribió datos nuevos; pendiente de `flush_cpu_writes()`).
* **Vectored Exception Handler (`src/veh.rs`):** Manejador sin asignaciones dinámicas en *heap*, protegido con un contador estático *in-flight* por slot para garantizar que un pool nunca se libere mientras hay un fallo en curso.
* **Promoción en Tiempo de Ejecución (`GPU-Only`):** Si un recurso no recibe accesos de CPU durante `promote_after_frames` frames, se sondea 1 frame y se desmapea de la RAM. Las llamadas `gpu_wrote()` posteriores pasan a ser `O(1)`. Si la CPU vuelve a tocarlo, se degrada bajo demanda sin fallos.
* **LRU Elástico (CLOCK) solo sobre Bloques Limpios:** Cuando la RAM residente supera `soft_watermark * ram_budget_bytes`, los bloques limpios se sondean y expulsan hasta alcanzar `low_watermark`. **Las páginas `DIRTY` jamás se expulsan.**
* **Batching PCIe y Slab en Segundo Plano (`src/d3d12_device.rs`):**
  * `flush_cpu_writes()` agrupa todas las páginas sucias en un buffer temporal pre-asignado, libera los *locks* de bloque y envía **todas** las `CopyBufferRegion` en **un solo** `ExecuteCommandLists` + **un solo** *fence*.
  * Un hilo dedicado (`uma-slab-refill`) repone las secciones de 64 KiB pre-creadas cuando el *slab* baja del 50%.
