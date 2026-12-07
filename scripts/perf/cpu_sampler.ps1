# Measure aggregate CPU of the whole test process tree during a full nextest run.
param([int]$SampleMs = 1000)

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$env:RUSTUP_TOOLCHAIN = "stable-x86_64-pc-windows-gnu"
$env:PATH = "C:\msys64\ucrt64\bin;" + $env:PATH
$env:CARGO_TARGET_DIR = "target-gnu"

$names = @("zz_merged_*", "g_durable*", "worker_threads*", "feature_off*", "print_native*",
           "resume_on_error*", "sdk_consumer*", "pir-mock-mcp*", "pir_mock_mcp*",
           "bash", "tasklist", "sh", "pir", "pir-*", "node", "python*", "conhost")

$cpu = @{}   # pid -> max cpu seconds seen
$peak = 0
$sw = [Diagnostics.Stopwatch]::StartNew()

$proc = Start-Process -FilePath "cargo" -ArgumentList @(
    "nextest","run","--workspace","--exclude","pir-native-shell",
    "--profile","default","--no-fail-fast","--status-level=none"
) -PassThru -NoNewWindow -RedirectStandardOutput "logs\speed\cpu-run.out" -RedirectStandardError "logs\speed\cpu-run.err"

while (-not $proc.HasExited) {
    $batch = Get-Process -ErrorAction SilentlyContinue |
        Where-Object { $n = $_.ProcessName; $names | Where-Object { $n -like $_ } }
    $live = 0
    foreach ($p in $batch) {
        $live++
        try {
            $c = $p.TotalProcessorTime.TotalSeconds
            if (-not $cpu.ContainsKey($p.Id) -or $c -gt $cpu[$p.Id]) { $cpu[$p.Id] = $c }
        } catch {}
    }
    if ($live -gt $peak) { $peak = $live }
    Start-Sleep -Milliseconds $SampleMs
}
$proc.WaitForExit()
$sw.Stop()

$totalCpu = ($cpu.Values | Measure-Object -Sum).Sum
$top = $cpu.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First 12
Write-Host ""
Write-Host ("WALL   = {0:N1}s" -f $sw.Elapsed.TotalSeconds)
Write-Host ("CPU    = {0:N1}s  (sum over {1} processes)" -f $totalCpu, $cpu.Count)
Write-Host ("RATIO  = {0:P0} busy across {1} cores" -f ($totalCpu / $sw.Elapsed.TotalSeconds), 16)
Write-Host ("PEAK   = {0} concurrent matched processes" -f $peak)
Write-Host "top CPU consumers (pid, cpu-seconds):"
foreach ($e in $top) { Write-Host ("   {0,8}  {1,8:N1}" -f $e.Key, $e.Value) }
Write-Host ("EXIT   = {0}" -f $proc.ExitCode)
