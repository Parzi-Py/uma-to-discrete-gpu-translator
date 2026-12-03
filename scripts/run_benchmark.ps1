param(
    [int]$SampleIntervalMs = 200
)

$ErrorActionPreference = "Stop"

$ProjectRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$SrcFile = Join-Path $ProjectRoot "src\UmaTranslator.cs"
$BuildDir = Join-Path $ProjectRoot "build"
$ResultsDir = Join-Path $ProjectRoot "results"
$DemosDir = Join-Path $ProjectRoot "demos\DirectX-Graphics-Samples"
$ExePath = Join-Path $BuildDir "UmaTranslator.exe"
$ReportPath = Join-Path $ResultsDir "benchmark_report.json"

New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null
New-Item -ItemType Directory -Force -Path $ResultsDir | Out-Null

$CscPath = "C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if (-not (Test-Path $CscPath)) {
    throw "No se encontro csc.exe en $CscPath"
}

Write-Host "=== [1/4] Compilando UmaTranslator.cs ===" -ForegroundColor Cyan
& $CscPath /nologo /unsafe /optimize+ /platform:x64 /out:$ExePath $SrcFile
if ($LASTEXITCODE -ne 0) {
    throw "Error de compilacion en UmaTranslator.cs"
}
Write-Host "Compilacion exitosa: $ExePath" -ForegroundColor Green

function Get-NvidiaGpuSnapshot {
    $nvidiaSmi = Get-Command nvidia-smi -ErrorAction SilentlyContinue
    if (-not $nvidiaSmi) { return $null }
    try {
        $raw = & nvidia-smi --query-gpu=name,utilization.gpu,utilization.memory,memory.used,memory.total,temperature.gpu,power.draw --format=csv,noheader,nounits 2>$null
        if (-not $raw) { return $null }
        $firstLine = ($raw -split "`n")[0].Trim()
        $parts = $firstLine -split ",\s*"
        if ($parts.Count -ge 7) {
            return [PSCustomObject]@{
                gpu_name           = $parts[0]
                gpu_util_pct       = [double]$parts[1]
                vram_ctrl_util_pct = [double]$parts[2]
                vram_used_mb       = [double]$parts[3]
                vram_total_mb      = [double]$parts[4]
                gpu_temp_c         = [double]$parts[5]
                gpu_power_w        = [double]$parts[6]
            }
        }
    } catch {
        return $null
    }
    return $null
}

Write-Host "`n=== [2/4] Ejecutando pruebas y midiendo CPU / GPU / RAM ===" -ForegroundColor Cyan

$StdOutFile = Join-Path $BuildDir "stdout.json"
$StdErrFile = Join-Path $BuildDir "stderr.txt"

$gpuBefore = Get-NvidiaGpuSnapshot
$cpuCores = [Environment]::ProcessorCount
$sw = [System.Diagnostics.Stopwatch]::StartNew()

$proc = Start-Process -FilePath $ExePath -RedirectStandardOutput $StdOutFile -RedirectStandardError $StdErrFile -PassThru -NoNewWindow

$samples = @()
$prevCpuTime = [TimeSpan]::Zero
$prevWallMs = 0.0
$peakWorkingSetMb = 0.0
$peakPrivateMb = 0.0

while (-not $proc.HasExited) {
    Start-Sleep -Milliseconds $SampleIntervalMs
    try {
        $proc.Refresh()
        if ($proc.HasExited) { break }
        $wallMs = $sw.Elapsed.TotalMilliseconds
        $cpuTime = $proc.TotalProcessorTime
        $dtWall = $wallMs - $prevWallMs
        $dtCpu = ($cpuTime - $prevCpuTime).TotalMilliseconds

        $cpuPct = 0.0
        if ($dtWall -gt 0) {
            $cpuPct = [Math]::Round(($dtCpu / ($dtWall * $cpuCores)) * 100.0, 2)
        }

        $wsMb = [Math]::Round($proc.WorkingSet64 / 1MB, 2)
        $privMb = [Math]::Round($proc.PrivateMemorySize64 / 1MB, 2)
        if ($wsMb -gt $peakWorkingSetMb) { $peakWorkingSetMb = $wsMb }
        if ($privMb -gt $peakPrivateMb) { $peakPrivateMb = $privMb }

        $gpuSnap = Get-NvidiaGpuSnapshot
        $samples += [PSCustomObject]@{
            elapsed_ms       = [Math]::Round($wallMs, 1)
            cpu_pct          = $cpuPct
            ram_working_mb   = $wsMb
            ram_private_mb   = $privMb
            gpu_util_pct     = if ($gpuSnap) { $gpuSnap.gpu_util_pct } else { $null }
            vram_used_mb     = if ($gpuSnap) { $gpuSnap.vram_used_mb } else { $null }
        }

        $prevCpuTime = $cpuTime
        $prevWallMs = $wallMs
    } catch {
        break
    }
}

$proc.WaitForExit()
$sw.Stop()
$gpuAfter = Get-NvidiaGpuSnapshot

$totalWallMs = [Math]::Round($sw.Elapsed.TotalMilliseconds, 2)
$totalCpuMs = [Math]::Round($proc.TotalProcessorTime.TotalMilliseconds, 2)
$avgCpuPct = if ($totalWallMs -gt 0) { [Math]::Round(($totalCpuMs / ($totalWallMs * $cpuCores)) * 100.0, 2) } else { 0.0 }

$rawJson = Get-Content -Path $StdOutFile -Raw
$translatorOutput = $rawJson | ConvertFrom-Json

Write-Host "`n=== [3/4] Inventario de Demos Open-Source ===" -ForegroundColor Cyan
$dx12Samples = @()
$samplesSubdir = Join-Path $DemosDir "Samples\Desktop"
if (Test-Path $samplesSubdir) {
    $dx12Samples = Get-ChildItem -Path $samplesSubdir -Directory | Select-Object -ExpandProperty Name
    Write-Host "Demos DirectX 12 encontradas ($($dx12Samples.Count)): $($dx12Samples -join ', ')" -ForegroundColor Yellow
} else {
    Write-Host "Carpeta de demos aun no disponible en $samplesSubdir" -ForegroundColor DarkYellow
}

Write-Host "`n=== [4/4] Resultados del Traductor UMA ===" -ForegroundColor Cyan
$translatorOutput.results | ForEach-Object {
    $status = if ($_.passed) { "PASS" } else { "FAIL" }
    Write-Host ("[{0}] {1,-38} | Naive: {2,8:N2} ms | Traductor: {3,8:N2} ms | Sync/Trad: {4,7:N2} ms | Faults: {5,5} ({6,6:N2} us/fault) | Ahorro PCIe: {7,6:N2}%" -f `
        $status, $_.test, $_.naive_time_ms, $_.translator_time_ms, $_.translation_sync_ms, $_.page_faults, $_.avg_fault_latency_us, $_.pcie_traffic_saved_pct)
}

Write-Host "`n--- Telemetria del Sistema ---" -ForegroundColor Cyan
Write-Host ("Tiempo total wall: {0} ms | CPU total: {1} ms | CPU promedio: {2}% ({3} nucleos)" -f $totalWallMs, $totalCpuMs, $avgCpuPct, $cpuCores)
Write-Host ("RAM Pico (Working Set): {0} MB | RAM Privada Pico: {1} MB" -f $peakWorkingSetMb, $peakPrivateMb)
if ($gpuBefore) {
    Write-Host ("GPU: {0} | Utilizacion antes/despues: {1}% -> {2}% | VRAM: {3}/{4} MB | Temp: {5} C | Power: {6} W" -f `
        $gpuBefore.gpu_name, $gpuBefore.gpu_util_pct, $gpuAfter.gpu_util_pct, $gpuAfter.vram_used_mb, $gpuAfter.vram_total_mb, $gpuAfter.gpu_temp_c, $gpuAfter.gpu_power_w)
}

$report = [PSCustomObject]@{
    timestamp_utc       = (Get-Date).ToUniversalTime().ToString("o")
    system_metrics      = [PSCustomObject]@{
        cpu_cores           = $cpuCores
        total_wall_ms       = $totalWallMs
        total_cpu_ms        = $totalCpuMs
        avg_cpu_pct         = $avgCpuPct
        peak_ram_working_mb = $peakWorkingSetMb
        peak_ram_private_mb = $peakPrivateMb
        gpu_before          = $gpuBefore
        gpu_after           = $gpuAfter
        samples             = $samples
    }
    translator_benchmark = $translatorOutput
    available_dx12_demos = $dx12Samples
}

$report | ConvertTo-Json -Depth 6 | Set-Content -Path $ReportPath -Encoding UTF8
Write-Host "`nReporte completo guardado en: $ReportPath" -ForegroundColor Green

if (-not $translatorOutput.all_passed) {
    exit 1
}
