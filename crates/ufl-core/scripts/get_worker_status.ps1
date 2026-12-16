# Emit worker status JSON. Soft-fail was often a dead SSH-job child; still verify live hosts.
$ProgressPreference = 'SilentlyContinue'
$WorkerType = '@@WORKER_TYPE@@'
$WorkerName = '@@WORKER_NAME@@'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $WorkerType) $WorkerName
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'
if (-not (Test-Path -LiteralPath $metaPath)) {
    Write-Output '{"Status":"missing","WorkerPid":null,"ErrorMessage":null}'
    return
}
try {
    $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
    $status = [string]$meta.Status
    $workerPid = $meta.WorkerPid
    $controllerPid = $meta.ControllerPid
    $errorMessage = $null

    $flamencoAlive = $null -ne (Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | Select-Object -First 1)

    function Test-LivePwsh([object]$procId) {
        if (-not $procId) { return $false }
        $proc = Get-Process -Id ([int]$procId) -ErrorAction SilentlyContinue
        if (-not $proc) { return $false }
        $n = $proc.ProcessName.ToLowerInvariant()
        return ($n -eq 'pwsh' -or $n -eq 'powershell')
    }

    $payloadAlive = Test-LivePwsh $workerPid
    $controllerAlive = Test-LivePwsh $controllerPid

    if ($status -eq 'running' -or $status -eq 'launching') {
        if ($flamencoAlive -or $payloadAlive -or $controllerAlive) {
            $status = 'running'
        } else {
            $status = 'stopped'
            $errorMessage = 'No controller, payload, or flamenco-worker process'
            $workerPid = $null
        }
    }

    $out = [ordered]@{
        Status        = $status
        WorkerPid     = $workerPid
        ControllerPid = $controllerPid
        ErrorMessage  = $errorMessage
        FlamencoAlive = $flamencoAlive
    }
    ($out | ConvertTo-Json -Compress)
} catch {
    Write-Output (([ordered]@{ Status = 'error'; WorkerPid = $null; ErrorMessage = $_.Exception.Message } | ConvertTo-Json -Compress))
}
