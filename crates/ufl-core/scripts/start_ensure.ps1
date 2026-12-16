# Start remote_worker_controller; payload.b64 must already exist at PAYLOAD_B64_PATH.
# Keep this script small (no inline payload).
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$workerName = '@@WORKER_NAME@@'
$workerType = '@@WORKER_TYPE@@'
$payloadBase64Path = '@@PAYLOAD_B64_PATH@@'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $workerType) $workerName
$logsRoot = Join-Path $instanceRoot 'logs'
$stateRoot = Join-Path $instanceRoot 'state'
New-Item -ItemType Directory -Path $logsRoot -Force | Out-Null
New-Item -ItemType Directory -Path $stateRoot -Force | Out-Null
$logPath = Join-Path $logsRoot 'worker.log'
$commandPath = Join-Path $stateRoot 'commands.txt'
$payloadPath = Join-Path $stateRoot 'payload.ps1'
$metaPath = Join-Path $stateRoot 'worker-info.json'
$controllerPath = Join-Path $dataRoot 'controller.ps1'
if (-not (Test-Path -LiteralPath $logPath)) { New-Item -Path $logPath -ItemType File -Force | Out-Null }
# Clear leftover quit/commands from a prior Stop so a fresh start is not killed immediately.
[IO.File]::WriteAllText($commandPath, '', [Text.Encoding]::UTF8)
if (-not (Test-Path -LiteralPath $payloadBase64Path)) { throw "Payload missing at $payloadBase64Path" }
if (-not (Test-Path -LiteralPath $controllerPath)) { throw "Controller missing at $controllerPath" }

$shouldStart = $true
if (Test-Path -LiteralPath $metaPath) {
    try {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
        if ($meta.Status -eq 'running' -and $meta.WorkerPid) {
            $existing = Get-Process -Id ([int]$meta.WorkerPid) -ErrorAction SilentlyContinue
            $pname = if ($existing) { $existing.ProcessName.ToLowerInvariant() } else { '' }
            if ($pname -eq 'pwsh' -or $pname -eq 'powershell') {
                Write-Output "Worker $workerName already running (PID $($meta.WorkerPid))."
                $shouldStart = $false
            } else {
                Write-Output "Stale metadata PID $($meta.WorkerPid) ($pname); starting fresh."
            }
        }
    } catch {
        Write-Output 'Failed to read metadata. Controller will restart worker.'
    }
}

if (-not $shouldStart) { return }

$launchMeta = [pscustomobject]@{
    WorkerName = $workerName; WorkerType = $workerType; Status = 'launching'
    ControllerPid = $null; WorkerPid = $null; Restarts = 0; LastExitCode = $null
    LogPath = $logPath; CommandPath = $commandPath; PayloadPath = $payloadPath
    UpdatedAtUtc = (Get-Date).ToUniversalTime()
} | ConvertTo-Json -Depth 5
Set-Content -LiteralPath $metaPath -Value $launchMeta -Encoding UTF8

$pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
$psExe = if ($pwsh) { $pwsh.Source } else { (Get-Command powershell -ErrorAction Stop).Source }

# OpenSSH puts the session in a Job that kills children when the SSH command returns.
# Process.Start/CreateNoWindow stays in that job (soft-fail: meta says running, PIDs gone).
# Win32_Process.Create is spawned via WMI and survives session teardown (legacy keeps SSH open instead).
$argLine = "-NoLogo -NoProfile -ExecutionPolicy Bypass -File `"$controllerPath`" -WorkerName `"$workerName`" -WorkerType `"$workerType`" -PayloadBase64Path `"$payloadBase64Path`""
$commandLine = "`"$psExe`" $argLine"
Write-Output "Attempting to start controller with: $psExe"
try {
    $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine      = $commandLine
        CurrentDirectory = $dataRoot
    }
    if ($null -eq $created -or [int]$created.ReturnValue -ne 0) {
        throw "Win32_Process.Create failed (ReturnValue=$($created.ReturnValue))"
    }
    $controllerPid = [int]$created.ProcessId
    Start-Sleep -Milliseconds 800
    if (-not (Get-Process -Id $controllerPid -ErrorAction SilentlyContinue)) {
        throw "Controller process (PID: $controllerPid) exited immediately after start"
    }
    # Do not rewrite worker-info.json here — the controller owns Status/WorkerPid.
    Write-Output "Worker $workerName started under controller (PID: $controllerPid)."
} catch {
    $errorMeta = [pscustomobject]@{
        WorkerName = $workerName; WorkerType = $workerType; Status = 'error'
        ControllerPid = $null; WorkerPid = $null; Restarts = 0; LastExitCode = 1
        LogPath = $logPath; CommandPath = $commandPath; PayloadPath = $payloadPath
        UpdatedAtUtc = (Get-Date).ToUniversalTime()
        ErrorMessage = "Controller startup failed: $($_.Exception.Message)"
    } | ConvertTo-Json -Depth 5
    Set-Content -LiteralPath $metaPath -Value $errorMeta -Encoding UTF8
    throw
}
