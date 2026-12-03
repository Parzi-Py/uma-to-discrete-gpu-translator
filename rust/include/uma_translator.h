/* uma_translator.h — C ABI for uma-translator v0.1 (Rust cdylib). */
#ifndef UMA_TRANSLATOR_H
#define UMA_TRANSLATOR_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct UmaHandle UmaHandle;

enum {
    UMA_OK = 0,
    UMA_ERR_NULL = -1,
    UMA_ERR_CONFIG = -2,
    UMA_ERR_OS = -3,
    UMA_ERR_NO_SPACE = -4,
    UMA_ERR_INVALID_RESOURCE = -5,
    UMA_ERR_RANGE = -6,
    UMA_ERR_UNSUPPORTED = -7
};

/* Field order must match src/telemetry.rs (counters! macro). */
typedef struct UmaTelemetry {
    uint64_t faults, read_faults, write_faults, probe_faults, spurious_faults;
    uint64_t fault_ns_total, fault_ns_max;
    uint64_t bytes_device_to_cpu, bytes_cpu_to_device;
    uint64_t block_maps, evictions, budget_evictions, hot_refaults;
    uint64_t promotions, demotions, probes_started;
    uint64_t gpu_write_calls, gpu_writes_skipped_promoted, gpu_write_conflicts;
    uint64_t flush_calls, flush_ns_total, flushed_pages;
    uint64_t protect_calls, slab_hits, slab_misses, map_failures;
    uint64_t peak_resident_bytes, budget_overshoot_peak_bytes;
    uint64_t resident_bytes, budget_bytes, slab_entries, frame;
} UmaTelemetry;

/* mode: 0 = auto-detect, 1 = discrete (any PCIe GPU), 2 = unified (APU, zero-copy) */
int32_t  uma_pool_create(uint64_t size_bytes, uint64_t ram_budget_bytes, int32_t mode, UmaHandle** out);
/* Real D3D12 VRAM backend. Pass NULL for raw_d3d12_device to auto-create on primary GPU. */
int32_t  uma_pool_create_d3d12(uint64_t size_bytes, uint64_t ram_budget_bytes, void* raw_d3d12_device, UmaHandle** out);
void     uma_pool_destroy(UmaHandle* h);
int32_t  uma_detect_backend(void); /* 1 = discrete, 2 = unified */

int32_t  uma_resource_create(UmaHandle* h, uint64_t size, uint32_t* out_id);
int32_t  uma_resource_destroy(UmaHandle* h, uint32_t id);
void*    uma_resource_ptr(UmaHandle* h, uint32_t id);

int32_t  uma_gpu_wrote(UmaHandle* h, uint32_t id, uint64_t offset, uint64_t len); /* after GPU fence */
uint64_t uma_flush_cpu_writes(UmaHandle* h);                                     /* before GPU submit */
void     uma_end_frame(UmaHandle* h);
int32_t  uma_get_telemetry(UmaHandle* h, UmaTelemetry* out);

/* Test helper (simulated device): GPU writes pattern word_index ^ seed. */
int32_t  uma_sim_gpu_fill(UmaHandle* h, uint32_t id, uint64_t offset, uint64_t len, uint32_t seed);

#ifdef __cplusplus
}
#endif

#endif /* UMA_TRANSLATOR_H */
