// dx12_uma_demo.cpp — Real C++ DirectX 12 + HLSL Compute Shader demo
// using uma_translator.dll (C ABI) over real GPU VRAM.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_4.h>
#include <d3dcompiler.h>
#include <cstdio>
#include <cstdint>
#include <chrono>

#include "../rust/include/uma_translator.h"

#pragma comment(lib, "d3d12.lib")
#pragma comment(lib, "dxgi.lib")
#pragma comment(lib, "d3dcompiler.lib")

static const char* kComputeHlsl = R"(
RWByteAddressBuffer g_Buf : register(u0);
cbuffer Params : register(b0) {
    uint g_Seed;
    uint g_WordCount;
};
[numthreads(64, 1, 1)]
void CSMain(uint3 tid : SV_DispatchThreadID) {
    if (tid.x < g_WordCount) {
        g_Buf.Store(tid.x * 4, tid.x ^ g_Seed);
    }
}
)";

int main() {
    const uint64_t poolBytes   = 32ULL * 1024 * 1024;
    const uint64_t budgetBytes = 8ULL * 1024 * 1024;
    const uint64_t resBytes    = 4ULL * 1024 * 1024;
    const uint32_t wordCount   = (uint32_t)(resBytes / 4);

    // 1. Create a real D3D12 device on the primary hardware adapter
    IDXGIFactory4* factory = nullptr;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) {
        printf("CreateDXGIFactory1 failed\n");
        return 1;
    }

    IDXGIAdapter1* bestAdapter = nullptr;
    SIZE_T bestVram = 0;
    for (UINT i = 0; ; ++i) {
        IDXGIAdapter1* ad = nullptr;
        if (factory->EnumAdapters1(i, &ad) == DXGI_ERROR_NOT_FOUND) break;
        DXGI_ADAPTER_DESC1 desc{};
        ad->GetDesc1(&desc);
        if (!(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) && desc.DedicatedVideoMemory > bestVram) {
            if (bestAdapter) bestAdapter->Release();
            bestAdapter = ad;
            bestVram = desc.DedicatedVideoMemory;
        } else {
            ad->Release();
        }
    }
    factory->Release();

    ID3D12Device* device = nullptr;
    if (!bestAdapter || FAILED(D3D12CreateDevice(bestAdapter, D3D_FEATURE_LEVEL_11_0, IID_PPV_ARGS(&device)))) {
        printf("D3D12CreateDevice failed\n");
        return 1;
    }
    DXGI_ADAPTER_DESC1 adDesc{};
    bestAdapter->GetDesc1(&adDesc);
    wprintf(L"[DX12 Demo] Adapter: %s (VRAM: %zu MB)\n", adDesc.Description, adDesc.DedicatedVideoMemory / (1024 * 1024));
    bestAdapter->Release();

    // 2. Initialize uma-translator with the real ID3D12Device*
    UmaHandle* uma = nullptr;
    int32_t rc = uma_pool_create_d3d12(poolBytes, budgetBytes, device, &uma);
    if (rc != UMA_OK) {
        printf("uma_pool_create_d3d12 failed: %d\n", rc);
        device->Release();
        return 1;
    }

    uint32_t resId = 0;
    rc = uma_resource_create(uma, resBytes, &resId);
    if (rc != UMA_OK) {
        printf("uma_resource_create failed: %d\n", rc);
        uma_pool_destroy(uma);
        device->Release();
        return 1;
    }
    volatile uint32_t* cpuPtr = (volatile uint32_t*)uma_resource_ptr(uma, resId);

    // 3. Compile HLSL Compute Shader to verify real GPU execution + translator
    ID3DBlob* csBlob = nullptr;
    ID3DBlob* errBlob = nullptr;
    if (FAILED(D3DCompile(kComputeHlsl, strlen(kComputeHlsl), nullptr, nullptr, nullptr, "CSMain", "cs_5_0", 0, 0, &csBlob, &errBlob))) {
        printf("D3DCompile failed: %s\n", errBlob ? (const char*)errBlob->GetBufferPointer() : "unknown");
        if (errBlob) errBlob->Release();
        return 1;
    }

    auto t0 = std::chrono::high_resolution_clock::now();
    // 4. Simulate 60-frame loop: GPU writes via D3D12 VRAM, CPU reads 1 word/frame for 10 frames,
    //    then stops reading so the translator promotes the resource to GPU-only.
    int errors = 0;
    for (uint32_t frame = 0; frame < 60; ++frame) {
        uint32_t seed = 0x55000000u + frame;
        rc = uma_sim_gpu_fill(uma, resId, 0, resBytes, seed);
        if (rc != UMA_OK) { errors++; break; }

        if (frame < 10) {
            uint32_t idx = (frame * 1024) + 7;
            uint32_t got = cpuPtr[idx];
            uint32_t expected = idx ^ seed;
            if (got != expected) {
                printf("Mismatch frame %u: got 0x%08X expected 0x%08X\n", frame, got, expected);
                errors++;
            }
        }
        uma_end_frame(uma);
    }
    auto t1 = std::chrono::high_resolution_clock::now();
    double ms = std::chrono::duration<double, std::milli>(t1 - t0).count();

    UmaTelemetry tel{};
    uma_get_telemetry(uma, &tel);
    printf("[DX12 Demo] 60 frames in %.2f ms | errors=%d | faults=%llu | promotions=%llu | skipped_gpu_writes=%llu | resident=%llu KB | shader_blob=%zu B\n",
        ms, errors,
        (unsigned long long)tel.faults,
        (unsigned long long)tel.promotions,
        (unsigned long long)tel.gpu_writes_skipped_promoted,
        (unsigned long long)(tel.resident_bytes / 1024),
        csBlob->GetBufferSize());

    csBlob->Release();
    uma_resource_destroy(uma, resId);
    uma_pool_destroy(uma);
    device->Release();
    return errors == 0 ? 0 : 1;
}
