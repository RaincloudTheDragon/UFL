# Write payload.b64 and start remote_worker_controller if the worker is not already running.
# Rust replaces @@JSON_PARAMS_B64@@ with UTF-16LE JSON params (WorkerName, WorkerType, PayloadBase64).
param(
    [Parameter(Mandatory = $false)]
    [string]$JsonParamsBase64 = '@@JSON_PARAMS_B64@@'
)

$ProgressPreference = 'SilentlyContinue'
$params = ConvertFrom-Json ([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String($JsonParamsBase64)))
$workerName = $params.WorkerName
$workerType = $params.WorkerType
$payloadBase64 = $params.PayloadBase64
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $workerType) $workerName
$logsRoot = Join-Path $instanceRoot 'logs'
$stateRoot = Join-Path $instanceRoot 'state'
New-Item -ItemType Directory -Path $logsRoot -Force | Out-Null
New-Item -ItemType Directory -Path $stateRoot -Force | Out-Null
$logPath = Join-Path $logsRoot 'worker.log'
$commandPath = Join-Path $stateRoot 'commands.txt'
$payloadPath = Join-Path $stateRoot 'payload.ps1'
$payloadBase64Path = Join-Path $stateRoot 'payload.b64'
if (-not (Test-Path $logPath)) {
    New-Item -Path $logPath -ItemType File -Force | Out-Null
}
if (-not (Test-Path $commandPath)) {
    New-Item -Path $commandPath -ItemType File -Force | Out-Null
}
[IO.File]::WriteAllText($payloadBase64Path, $payloadBase64, [System.Text.Encoding]::UTF8)
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'
$controllerPath = Join-Path $dataRoot 'controller.ps1'

if (-not (Test-Path $controllerPath)) {
    throw "Controller missing at $controllerPath"
}

$shouldStart = $true
if (Test-Path $metaPath) {
    try {
        $meta = Get-Content $metaPath -Raw | ConvertFrom-Json
        if ($meta.Status -eq 'running' -and $meta.WorkerPid) {
            if (Get-Process -Id $meta.WorkerPid -ErrorAction SilentlyContinue) {
                Write-Host "Worker $workerName already running (PID $($meta.WorkerPid))."
                $shouldStart = $false
            }
        }
    }
    catch {
        Write-Host 'Failed to read metadata. Controller will restart worker.' -ForegroundColor Yellow
    }
}

if ($shouldStart) {
    $initialMeta = [pscustomobject]@{
        WorkerName    = $workerName
        WorkerType    = $workerType
        Status        = 'launching'
        ControllerPid = $null
        WorkerPid     = $null
        Restarts      = 0
        LastExitCode  = $null
        LogPath       = $logPath
        CommandPath   = $commandPath
        PayloadPath   = $payloadPath
        UpdatedAtUtc  = (Get-Date).ToUniversalTime()
    } | ConvertTo-Json -Depth 5
    $initialMeta | Set-Content -Path $metaPath -Encoding UTF8

    $pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
    if ($pwsh) {
        $psExe = $pwsh.Source
    }
    else {
        $psExe = (Get-Command powershell -ErrorAction Stop).Source
    }

    $controllerArgs = @(
        '-NoLogo', '-NoProfile', '-ExecutionPolicy', 'Bypass',
        '-File', "$controllerPath",
        '-WorkerName', "$workerName",
        '-WorkerType', "$workerType",
        '-PayloadBase64Path', "$payloadBase64Path"
    )

    Write-Host "Attempting to start controller with: $psExe" -ForegroundColor Cyan
    try {
        $controllerProcess = Start-Process -FilePath $psExe -ArgumentList $controllerArgs -WindowStyle Hidden -PassThru -ErrorAction Stop
        if ($controllerProcess) {
            $controllerPid = $controllerProcess.Id
            Start-Sleep -Milliseconds 500
            $stillRunning = Get-Process -Id $controllerPid -ErrorAction SilentlyContinue
            if (-not $stillRunning) {
                throw "Controller process (PID: $controllerPid) exited immediately after start"
            }
            $updatedMeta = [pscustomobject]@{
                WorkerName    = $workerName
                WorkerType    = $workerType
                Status        = 'launching'
                ControllerPid = $controllerPid
                WorkerPid     = $null
                Restarts      = 0
                LastExitCode  = $null
                LogPath       = $logPath
                CommandPath   = $commandPath
                PayloadPath   = $payloadPath
                UpdatedAtUtc  = (Get-Date).ToUniversalTime()
            } | ConvertTo-Json -Depth 5
            $updatedMeta | Set-Content -Path $metaPath -Encoding UTF8
            Start-Sleep -Milliseconds 200
            Write-Host "Worker $workerName started under controller (PID: $controllerPid)." -ForegroundColor Green
        }
        else {
            throw 'Start-Process returned null - controller failed to start'
        }
    }
    catch {
        $errorMsg = $_.Exception.Message
        $errorMeta = [pscustomobject]@{
            WorkerName    = $workerName
            WorkerType    = $workerType
            Status        = 'error'
            ControllerPid = $null
            WorkerPid     = $null
            Restarts      = 0
            LastExitCode  = 1
            LogPath       = $logPath
            CommandPath   = $commandPath
            PayloadPath   = $payloadPath
            UpdatedAtUtc  = (Get-Date).ToUniversalTime()
            ErrorMessage  = "Controller startup failed: $errorMsg"
        } | ConvertTo-Json -Depth 5
        $errorMeta | Set-Content -Path $metaPath -Encoding UTF8
        throw
    }
}
