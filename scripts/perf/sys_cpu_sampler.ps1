# Aggregate CPU consumed by the whole test tree, measured by summing
# TotalProcessorTime over every live process each sample (includes children).
param([int]$SampleMs = 3000)

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$env:RUSTUP_TOOLCHAIN = "stable-x86_64-pc-windows-gnu"
$env:PATH = "C:\msys64\ucrt64\bin;" + $env:PATH
$env:CARGO_TARGET_DIR = "target-gnu"

$seen = @{}   # pid -> last TotalProcessorTime
$sw = [Diagnostics.Stopwatch]::StartNew()
$proc = Start-Process -FilePath "cargo" -ArgumentList @(
    "nextest","run","--workspace","--exclude","pir-native-shell",
    "--profile","default","--no-fail-fast","--status-level=none"
) -PassThru -NoNewWindow -RedirectStandardOutput "logs\speed\syscpu.out" -RedirectStandardError "logs\speed\syscpu.err"

while (-not $proc.HasExited) {
    foreach ($p in (Get-Process -ErrorAction SilentlyContinue)) {
        try { $seen[$p.Id] = [math]::Max([double]($seen[$p.Id]), $p.TotalProcessorTime.TotalSeconds) } catch {}
    }
    Start-Sleep -Milliseconds $SampleMs
}
$proc.WaitForExit()
# Final sweep: processes that already exited still hold their last seen value.
$sw.Stop()

$cpu = ($seen.Values | Measure-Object -Sum).Sum
$wall = $sw.Elapsed.TotalSeconds
$cores = [Environment]::ProcessorCount
Write-Host ""
Write-Host ("WALL        = {0:N1}s" -f $wall)
Write-Host ("CPU TOTAL   = {0:N1}s   (unique-process sum; double-counting possible" -f $cpu)
Write-Host ("              if a pid was reused, but that is rare in one run)")
Write-Host ("CORES       = {0}" -f $cores)
Write-Host ("AVG BUSY    = {0:N1} cores = {1:N1}%" -f ($cpu / $wall), (100 * $cpu / $wall / $cores))
Write-Host ("PROCESSES   = {0}" -f $seen.Count)
Write-Host ("EXIT        = {0}" -f $proc.ExitCode)
