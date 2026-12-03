param(
    [int]$SampleIntervalMs = 100,
    [switch]$SkipTests
)

$ErrorActionPreference = "Stop"

$ProjectRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$RustDir = Join-Path $ProjectRoot "rust"
$ResultsDir = Join-Path $ProjectRoot "results"
$ExePath = Join-Path $RustDir "target\release\uma_bench.exe"
$ReportPath = Join-Path $ResultsDir "rust_benchmark_report.json"
$CsReportPath = Join-Path $ResultsDir "benchmark_report.json"
New-Item -ItemType Directory -Force -Path $ResultsDir | Out-Null

$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) {
    $fallback = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path $fallback) { $cargo = $fallback } else { throw "cargo no encontrado. Instala Rust (rustup) primero." }
} else { $cargo = $cargo.Source }

Push-Location $RustDir
try {
    Write-Host "=== [1/4] cargo build --release ===" -ForegroundColor Cyan
    & $cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "Fallo la compilacion" }

    if (-not $SkipTests) {
        Write-Host "`n=== [2/4] cargo test --release (correctitud) ===" -ForegroundColor Cyan
        & $cargo test --release
        if ($LASTEXITCODE -ne 0) { throw "Fallaron los tests de correctitud" }
    }
} finally { Pop-Location }

function Get-GpuSnapshot {
    if (-not (Get-Command nvidia-smi -ErrorAction SilentlyContinue)) { return $null }
    try {
        $line = (& nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,pcie.link.gen.current,pcie.link.width.current --format=csv,noheader,nounits 2>$null | Select-Object -First 1)
        $p = $line -split ",\s*"
        return [PSCustomObject]@{
            name = $p[0]; util_pct = [double]$p[1]; vram_used_mb = [double]$p[2]; vram_total_mb = [double]$p[3]
            temp_c = [double]$p[4]; power_w = [double]$p[5]; pcie_gen = $p[6]; pcie_width = $p[7]
        }
    } catch { return $null }
}

Write-Host "`n=== [3/4] Ejecutando uma_bench con muestreo CPU / RAM / GPU ===" -ForegroundColor Cyan
$stdout = Join-Path $ResultsDir "rust_stdout.json"
$stderr = Join-Path $ResultsDir "rust_stderr.txt"
$cores = [Environment]::ProcessorCount
$gpuBefore = Get-GpuSnapshot
$sw = [Diagnostics.Stopwatch]::StartNew()
$proc = Start-Process -FilePath $ExePath -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru -NoNewWindow
$samples = @(); $prevCpu = [TimeSpan]::Zero; $prevMs = 0.0; $peakWs = 0.0; $peakPriv = 0.0; $peakGpu = 0.0
while (-not $proc.HasExited) {
    Start-Sleep -Milliseconds $SampleIntervalMs
    try {
        $proc.Refresh(); if ($proc.HasExited) { break }
        $now = $sw.Elapsed.TotalMilliseconds; $cpu = $proc.TotalProcessorTime
        $pct = if ($now -gt $prevMs) { [Math]::Round((($cpu - $prevCpu).TotalMilliseconds / (($now - $prevMs) * $cores)) * 100, 2) } else { 0 }
        $ws = [Math]::Round($proc.WorkingSet64 / 1MB, 2); $pv = [Math]::Round($proc.PrivateMemorySize64 / 1MB, 2)
        $peakWs = [Math]::Max($peakWs, $ws); $peakPriv = [Math]::Max($peakPriv, $pv)
        $g = Get-GpuSnapshot; if ($g) { $peakGpu = [Math]::Max($peakGpu, $g.util_pct) }
        $samples += [PSCustomObject]@{ t_ms = [Math]::Round($now, 1); cpu_pct = $pct; ram_ws_mb = $ws; ram_private_mb = $pv; gpu_pct = $g.util_pct; vram_mb = $g.vram_used_mb }
        $prevCpu = $cpu; $prevMs = $now
    } catch { break }
}
$proc.WaitForExit(); $sw.Stop()
$gpuAfter = Get-GpuSnapshot
$wallMs = [Math]::Round($sw.Elapsed.TotalMilliseconds, 2)
$cpuMs = [Math]::Round($proc.TotalProcessorTime.TotalMilliseconds, 2)
$bench = Get-Content $stdout -Raw | ConvertFrom-Json

Write-Host "`n=== [4/4] Resultados (Rust v0.1, arquitectura QA) ===" -ForegroundColor Cyan
foreach ($r in $bench.results) {
    $s = if ($r.passed) { "PASS" } else { "FAIL" }
    $color = if ($r.passed) { "Green" } else { "Red" }
    Write-Host ("[{0}] {1,-32} naive {2,9:N3} ms | trad {3,9:N3} ms | faults {4,6} ({5,6:N2} us) | PCIe ahorro {6,6:N2}% | resid pico {7,6:N1} MB" -f `
        $s, $r.test, $r.naive_ms, $r.translator_ms, $r.telemetry.faults, $r.telemetry.avg_fault_us, $r.pcie_traffic_saved_pct, ($r.telemetry.peak_resident_bytes / 1MB)) -ForegroundColor $color
    Write-Host ("       {0}" -f $r.notes) -ForegroundColor DarkGray
}
Write-Host "`n--- Sistema ---" -ForegroundColor Cyan
Write-Host ("Backend detectado: {0} | Adaptador: {1} | UMA D3D12: {2} | Motivo: {3}" -f $bench.backend.mode, $bench.backend.adapter, $bench.backend.d3d12_uma, $bench.backend.reason)
Write-Host ("Mapeo sin carreras (RO directo): {0}" -f $bench.race_free_mapping)
Write-Host ("Wall {0} ms | CPU {1} ms ({2}% de {3} nucleos) | user {4} ms / kernel {5} ms" -f $wallMs, $cpuMs, [Math]::Round($cpuMs / ($wallMs * $cores) * 100, 2), $cores, $bench.process.cpu_user_ms, $bench.process.cpu_kernel_ms)
Write-Host ("RAM pico WS {0} MB (muestreo) / {1} MB (proceso) | privada pico {2} MB | page faults SO {3}" -f $peakWs, $bench.process.peak_working_set_mb, $peakPriv, $bench.process.os_page_faults)
if ($gpuAfter) { Write-Host ("GPU {0} | uso pico {1}% | VRAM {2}/{3} MB | {4} C | {5} W | PCIe Gen{6} x{7}" -f $gpuAfter.name, $peakGpu, $gpuAfter.vram_used_mb, $gpuAfter.vram_total_mb, $gpuAfter.temp_c, $gpuAfter.power_w, $gpuAfter.pcie_gen, $gpuAfter.pcie_width) }

if (Test-Path $CsReportPath) {
    $cs = Get-Content $CsReportPath -Raw | ConvertFrom-Json
    Write-Host "`n--- Comparativa vs prototipo C# ---" -ForegroundColor Cyan
    $map = @{ "TestA_GpuWrite_CpuRead4B" = "A_GpuWrite64MB_CpuRead4B"; "TestB_CpuWrite2Pages_GpuRead" = "B_CpuWrite2Pages_Flush"; "TestC_GpuOnly_60Frames_ZeroReadback" = "C_GpuOnly_60Frames"; "TestD_Concurrent_MultiThread_Faults" = "D_Concurrent4Threads_1000Reads" }
    foreach ($k in $map.Keys) {
        $c = $cs.translator_benchmark.results | Where-Object { $_.test -eq $k }
        $r = $bench.results | Where-Object { $_.test -eq $map[$k] }
        if ($c -and $r) {
            Write-Host ("{0,-32} C#: {1,9:N3} ms / {2,5} faults | Rust: {3,9:N3} ms / {4,5} faults" -f $map[$k], $c.translator_time_ms, $c.page_faults, $r.translator_ms, $r.telemetry.faults)
        }
    }
}

[PSCustomObject]@{
    timestamp_utc = (Get-Date).ToUniversalTime().ToString("o")
    system = [PSCustomObject]@{ cores = $cores; wall_ms = $wallMs; cpu_ms = $cpuMs; peak_ws_mb = $peakWs; peak_private_mb = $peakPriv; peak_gpu_pct = $peakGpu; gpu_before = $gpuBefore; gpu_after = $gpuAfter; samples = $samples }
    bench = $bench
} | ConvertTo-Json -Depth 8 | Set-Content -Path $ReportPath -Encoding UTF8
Write-Host "`nReporte: $ReportPath" -ForegroundColor Green
if (-not $bench.all_passed) { exit 1 }
