# Force-cleanup after soft signoff (or older Avalonia leftovers). Prefer signoff.ps1 first.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'SilentlyContinue'
$WorkerType = '@@WORKER_TYPE@@'
$WorkerName = '@@WORKER_NAME@@'
# Print immediately so the control-side SSH setup watchdog sees a live session before taskkill/schtasks.
Write-Output ("Orphan cleanup starting for {0}." -f $WorkerName)
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $WorkerType) $WorkerName
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'

$tn = 'UFL-{0}-{1}' -f $WorkerType, $WorkerName
cmd /c ("schtasks /End /TN `"{0}`" >nul 2>&1" -f $tn) | Out-Null
cmd /c ("schtasks /Delete /TN `"{0}`" /F >nul 2>&1" -f $tn) | Out-Null

if (Test-Path -LiteralPath $metaPath) {
    try {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
        if ($meta.ControllerPid) { cmd /c ("taskkill /PID {0} /T /F >nul 2>&1" -f ([int]$meta.ControllerPid)) | Out-Null }
        if ($meta.WorkerPid) { cmd /c ("taskkill /PID {0} /T /F >nul 2>&1" -f ([int]$meta.WorkerPid)) | Out-Null }
    } catch {}
}

if ($WorkerType -eq 'flamenco') {
    Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | ForEach-Object {
        cmd /c ("taskkill /PID {0} /T /F >nul 2>&1" -f $_.Id) | Out-Null
    }
}

Write-Output ("Orphan cleanup done for {0}." -f $WorkerName)
exit 0
