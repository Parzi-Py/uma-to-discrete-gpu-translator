param(
    [int]$SampleIntervalMs = 100
)

$ErrorActionPreference = "Stop"

$ProjectRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$RustDir = Join-Path $ProjectRoot "rust"
$ResultsDir = Join-Path $ProjectRoot "results"
$ExePath = Join-Path $RustDir "target\release\uma_profiler.exe"
$ReportPath = Join-Path $ResultsDir "profiler_report.json"
New-Item -ItemType Directory -Force -Path $ResultsDir | Out-Null

$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) {
    $fallback = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path $fallback) { $cargo = $fallback } else { throw "cargo no encontrado." }
} else { $cargo = $cargo.Source }

Push-Location $RustDir
try {
    Write-Host "=== [1/3] Compilando uma_profiler (--release) ===" -ForegroundColor Cyan
    & $cargo build --release --bin uma_profiler
    if ($LASTEXITCODE -ne 0) { throw "Error compilando uma_profiler" }
} finally { Pop-Location }

function Get-GpuSample {
    if (-not (Get-Command nvidia-smi -ErrorAction SilentlyContinue)) { return $null }
    try {
        $line = (& nvidia-smi --query-gpu=name,utilization.gpu,utilization.memory,memory.used,memory.total,temperature.gpu,power.draw,pcie.link.gen.current,pcie.link.width.current --format=csv,noheader,nounits 2>$null | Select-Object -First 1)
        $p = $line -split ",\s*"
        return [PSCustomObject]@{
            name = $p[0]; gpu_util = [double]$p[1]; mem_ctrl_util = [double]$p[2]
            vram_used_mb = [double]$p[3]; vram_total_mb = [double]$p[4]
            temp_c = [double]$p[5]; power_w = [double]$p[6]
            pcie_gen = [int]$p[7]; pcie_width = [int]$p[8]
        }
    } catch { return $null }
}

Write-Host "`n=== [2/3] Ejecutando perfilado AAA (120 frames sobre VRAM D3D12 real) ===" -ForegroundColor Cyan
$stdout = Join-Path $ResultsDir "profiler_stdout.json"
$stderr = Join-Path $ResultsDir "profiler_stderr.txt"
$cores = [Environment]::ProcessorCount
$gpuBefore = Get-GpuSample
$sw = [Diagnostics.Stopwatch]::StartNew()
$proc = Start-Process -FilePath $ExePath -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru -NoNewWindow

$samples = @(); $prevCpu = [TimeSpan]::Zero; $prevMs = 0.0
$peakWs = 0.0; $peakPriv = 0.0; $peakCpu = 0.0; $peakGpu = 0.0; $peakMemCtrl = 0.0; $peakVram = 0.0

while (-not $proc.HasExited) {
    Start-Sleep -Milliseconds $SampleIntervalMs
    try {
        $proc.Refresh(); if ($proc.HasExited) { break }
        $now = $sw.Elapsed.TotalMilliseconds; $cpu = $proc.TotalProcessorTime
        $pct = if ($now -gt $prevMs) { [Math]::Round((($cpu - $prevCpu).TotalMilliseconds / (($now - $prevMs) * $cores)) * 100, 2) } else { 0 }
        $ws = [Math]::Round($proc.WorkingSet64 / 1MB, 2); $pv = [Math]::Round($proc.PrivateMemorySize64 / 1MB, 2)
        $peakWs = [Math]::Max($peakWs, $ws); $peakPriv = [Math]::Max($peakPriv, $pv); $peakCpu = [Math]::Max($peakCpu, $pct)
        $g = Get-GpuSample
        if ($g) {
            $peakGpu = [Math]::Max($peakGpu, $g.gpu_util)
            $peakMemCtrl = [Math]::Max($peakMemCtrl, $g.mem_ctrl_util)
            $peakVram = [Math]::Max($peakVram, $g.vram_used_mb)
        }
        $samples += [PSCustomObject]@{ t_ms = [Math]::Round($now, 1); cpu_pct = $pct; ram_ws_mb = $ws; ram_priv_mb = $pv; gpu_pct = $g.gpu_util; mem_ctrl_pct = $g.mem_ctrl_util; vram_mb = $g.vram_used_mb }
        $prevCpu = $cpu; $prevMs = $now
    } catch { break }
}
$proc.WaitForExit(); $sw.Stop()
$gpuAfter = Get-GpuSample

$wallMs = [Math]::Round($sw.Elapsed.TotalMilliseconds, 2)
$cpuMs = [Math]::Round($proc.TotalProcessorTime.TotalMilliseconds, 2)
$avgCpuPct = if ($wallMs -gt 0) { [Math]::Round(($cpuMs / ($wallMs * $cores)) * 100, 2) } else { 0 }
$data = Get-Content $stdout -Raw | ConvertFrom-Json

# Theoretical PCIe link bandwidth (approx effective payload GB/s: Gen3=0.985/lane, Gen4=1.969/lane, Gen5=3.938/lane)
$pcieMaxMbS = 0.0
if ($gpuAfter) {
    $perLane = switch ($gpuAfter.pcie_gen) { 1 { 250 } 2 { 500 } 3 { 985 } 4 { 1969 } 5 { 3938 } default { 985 } }
    $pcieMaxMbS = $perLane * $gpuAfter.pcie_width
}
$pcieBusUtilPct = if ($pcieMaxMbS -gt 0) { [Math]::Round(($data.bus_pcie.throughput_mb_s / $pcieMaxMbS) * 100, 3) } else { 0 }

Write-Host "`n=== [3/3] REPORTE DE EFICIENCIA Y VIABILIDAD ===" -ForegroundColor Cyan
Write-Host ("Errores de integridad : {0}" -f $data.errors) -ForegroundColor $(if ($data.errors -eq 0) { "Green" } else { "Red" })
Write-Host ("Tiempo total (120 fr) : {0:N2} ms | Tiempo traductor/frame: {1:N3} ms ({2:N2}% del budget 60 FPS)" -f $data.total_wall_ms, $data.avg_frame_translator_ms, $data.frame_budget_60fps_pct)
Write-Host ("Aceleracion vs Naive  : {0:N1}x ({1:N2} ms/frame naive -> {2:N3} ms/frame traductor)" -f $data.speedup_vs_naive, $data.naive_est_ms_per_frame, $data.avg_frame_translator_ms)

Write-Host "`n--- Tiempos de Traduccion (percentiles por frame) ---" -ForegroundColor Yellow
Write-Host ("Frame total traductor : p50={0,7:N1} us | p95={1,7:N1} us | p99={2,7:N1} us | max={3,7:N1} us" -f $data.latencies_us.frame_total.p50, $data.latencies_us.frame_total.p95, $data.latencies_us.frame_total.p99, $data.latencies_us.frame_total.max)
Write-Host ("Flush (CPU -> VRAM)   : p50={0,7:N1} us | p95={1,7:N1} us | max={2,7:N1} us" -f $data.latencies_us.flush_cpu_to_gpu.p50, $data.latencies_us.flush_cpu_to_gpu.p95, $data.latencies_us.flush_cpu_to_gpu.max)
Write-Host ("Notif gpu_wrote       : p50={0,7:N1} us | p95={1,7:N1} us | max={2,7:N1} us" -f $data.latencies_us.gpu_wrote_notify.p50, $data.latencies_us.gpu_wrote_notify.p95, $data.latencies_us.gpu_wrote_notify.max)
Write-Host ("Lectura CPU (c/ VEH)  : p50={0,7:N1} us | p95={1,7:N1} us | max={2,7:N1} us" -f $data.latencies_us.cpu_read_with_veh.p50, $data.latencies_us.cpu_read_with_veh.p95, $data.latencies_us.cpu_read_with_veh.max)
Write-Host ("Mantenimiento end_fr  : p50={0,7:N1} us | p95={1,7:N1} us | max={2,7:N1} us" -f $data.latencies_us.end_frame_maint.p50, $data.latencies_us.end_frame_maint.p95, $data.latencies_us.end_frame_maint.max)
Write-Host ("Latencia 1 page fault : prom={0:N2} us | max={1:N2} us" -f $data.latencies_us.single_fault_avg_us, $data.latencies_us.single_fault_max_us)

Write-Host "`n--- Uso del Bus de Datos (PCIe) ---" -ForegroundColor Yellow
Write-Host ("Transferencia GPU->CPU: {0:N2} MB | CPU->GPU: {1:N2} MB | Total: {2:N2} MB" -f ($data.bus_pcie.device_to_cpu_bytes / 1MB), ($data.bus_pcie.cpu_to_device_bytes / 1MB), ($data.bus_pcie.total_transfer_bytes / 1MB))
Write-Host ("Baseline Naive        : {0:N2} MB -> Ahorro de bus PCIe: {1:N3}%" -f ($data.bus_pcie.naive_total_bytes / 1MB), $data.bus_pcie.pcie_saved_pct)
Write-Host ("Throughput PCIe real  : {0:N2} MB/s ({1:N3}% de un enlace Gen{2} x{3} de {4} MB/s)" -f $data.bus_pcie.throughput_mb_s, $pcieBusUtilPct, $gpuAfter.pcie_gen, $gpuAfter.pcie_width, $pcieMaxMbS)

Write-Host "`n--- CPU, GPU y RAM ---" -ForegroundColor Yellow
Write-Host ("CPU  : Promedio {0}% | Pico {1}% ({2} nucleos) | User {3} ms / Kernel {4} ms" -f $avgCpuPct, $peakCpu, $cores, $data.process.cpu_user_ms, $data.process.cpu_kernel_ms)
Write-Host ("RAM  : Pool virtual {0} MB | Presupuesto {1} MB | Pico residente {2} MB ({3}% ahorro) | WS OS pico {4} MB" -f $data.memory.virtual_allocated_mb, $data.memory.ram_budget_mb, $data.memory.peak_resident_mb, $data.memory.ram_saved_pct, $data.memory.os_peak_working_set_mb)
if ($gpuAfter) {
    Write-Host ("GPU  : {0} | Util pico {1}% | CtrlMem pico {2}% | VRAM {3}/{4} MB | {5} C | {6} W" -f $gpuAfter.name, $peakGpu, $peakMemCtrl, $peakVram, $gpuAfter.vram_total_mb, $gpuAfter.temp_c, $gpuAfter.power_w)
}

Write-Host "`n--- Eficiencia Interna del Traductor ---" -ForegroundColor Yellow
Write-Host ("Slab Hit Rate: {0}% | Promociones GPU-Only: {1} ({2}% gpu_wrote saltados) | Demociones: {3}" -f $data.efficiency.slab_hit_pct, $data.efficiency.promotions, $data.efficiency.gpu_writes_skipped_pct, $data.efficiency.demotions)
Write-Host ("Page Faults  : {0} (espurios: {1}) | Evictions LRU: {2} | Hot Refaults (thrashing): {3}" -f $data.efficiency.faults, $data.efficiency.spurious_faults, $data.efficiency.evictions, $data.efficiency.hot_refaults)

[PSCustomObject]@{
    timestamp_utc = (Get-Date).ToUniversalTime().ToString("o")
    system = [PSCustomObject]@{ cores = $cores; wall_ms = $wallMs; cpu_ms = $cpuMs; avg_cpu_pct = $avgCpuPct; peak_cpu_pct = $peakCpu; peak_ws_mb = $peakWs; peak_priv_mb = $peakPriv; peak_gpu_pct = $peakGpu; peak_mem_ctrl_pct = $peakMemCtrl; peak_vram_mb = $peakVram; pcie_max_mb_s = $pcieMaxMbS; pcie_bus_util_pct = $pcieBusUtilPct; gpu_before = $gpuBefore; gpu_after = $gpuAfter; samples = $samples }
    profiler = $data
} | ConvertTo-Json -Depth 8 | Set-Content -Path $ReportPath -Encoding UTF8
Write-Host "`nReporte guardado en: $ReportPath" -ForegroundColor Green
if ($data.errors -gt 0) { exit 1 }
