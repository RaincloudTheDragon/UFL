# Print remote controller/metadata/log diagnostics for a failed start.
param(
    [Parameter(Mandatory = $false)]
    [string]$WorkerType = '@@WORKER_TYPE@@',

    [Parameter(Mandatory = $false)]
    [string]$WorkerName = '@@WORKER_NAME@@'
)

$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Continue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $WorkerType) $WorkerName
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'
$logPath = Join-Path $instanceRoot 'logs\worker.log'
$controllerPath = Join-Path $dataRoot 'controller.ps1'

Write-Host '=== Diagnostics ==='
Write-Host "Metadata file exists: $((Test-Path $metaPath))"
Write-Host "Log file exists: $((Test-Path $logPath))"
Write-Host "Controller script exists: $((Test-Path $controllerPath))"

if (Test-Path $metaPath) {
    try {
        $meta = Get-Content $metaPath -Raw | ConvertFrom-Json
        Write-Host "Metadata Status: $($meta.Status)"
        Write-Host "Controller PID: $($meta.ControllerPid)"
        Write-Host "Worker PID: $($meta.WorkerPid)"
        if ($meta.ErrorMessage) {
            Write-Host "Error Message: $($meta.ErrorMessage)"
        }
    }
    catch {
        Write-Host "Error reading metadata: $($_.Exception.Message)"
    }
}

Write-Host '=== Recent Log Entries (last 30 lines) ==='
if (Test-Path $logPath) {
    $logContent = Get-Content $logPath -ErrorAction SilentlyContinue
    if ($null -ne $logContent -and $logContent.Count -gt 0) {
        $logLines = if ($logContent.Count -gt 30) { $logContent[-30..-1] } else { $logContent }
        foreach ($line in $logLines) {
            Write-Host $line
        }
    }
    else {
        Write-Host 'Log empty or unreadable'
    }
}
else {
    Write-Host "Log file does not exist yet at: $logPath"
}
