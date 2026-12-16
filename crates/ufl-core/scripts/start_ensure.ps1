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
$launcherPath = Join-Path $stateRoot 'start-controller.ps1'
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

# Tiny launcher keeps schtasks /TR under the 261-char limit.
$launcherBody = @"
`$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath '$($dataRoot.Replace('''', ''''''))'
& '$($psExe.Replace('''', ''''''))' -NoLogo -NoProfile -ExecutionPolicy Bypass -File '$($controllerPath.Replace('''', ''''''))' -WorkerName '$($workerName.Replace('''', ''''''))' -WorkerType '$($workerType.Replace('''', ''''''))' -PayloadBase64Path '$($payloadBase64Path.Replace('''', ''''''))'
"@
[IO.File]::WriteAllText($launcherPath, $launcherBody, [Text.UTF8Encoding]::new($false))

function Test-InteractiveConsole {
    try {
        $q = &(Get-Command query.exe) user 2>$null | Out-String
        return [bool]($q -match '(?i)console\s+\d+\s+Active')
    } catch {
        return $false
    }
}

function Start-ViaScheduledTask {
    # Interactive console session has the user's mapped drives (A:, F:, ...); Session-0 WMI does not.
    $tn = "UFL-$workerType-$workerName"
    $cmdPath = Join-Path $stateRoot 'run-controller.cmd'
    # .cmd keeps schtasks /TR short and avoids nested-quote breakage.
    $cmdBody = "@echo off`r`n`"$psExe`" -NoLogo -NoProfile -ExecutionPolicy Bypass -File `"$launcherPath`"`r`n"
    [IO.File]::WriteAllText($cmdPath, $cmdBody, [Text.Encoding]::ASCII)
    cmd /c "schtasks /Delete /TN `"$tn`" /F" | Out-Null
    $create = cmd /c "schtasks /Create /TN `"$tn`" /TR `"$cmdPath`" /SC ONCE /ST 23:59 /RL LIMITED /IT /F"
    if ($LASTEXITCODE -ne 0) { throw "schtasks /Create failed: $create" }
    $run = cmd /c "schtasks /Run /TN `"$tn`""
    if ($LASTEXITCODE -ne 0) { throw "schtasks /Run failed: $run" }
    # Keep the task registered; schtasks /Delete stops a running task. Stop ends/deletes it.
    Write-Output "Controller launched via schtasks /IT (task $tn, interactive session)."
}

function Start-ViaWmi {
    # Fallback when nobody is logged on at the console (no mapped drives unless payload remaps).
    $argLine = "-NoLogo -NoProfile -ExecutionPolicy Bypass -File `"$launcherPath`""
    $commandLine = "`"$psExe`" $argLine"
    $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine      = $commandLine
        CurrentDirectory = $dataRoot
    }
    if ($null -eq $created -or [int]$created.ReturnValue -ne 0) {
        throw "Win32_Process.Create failed (ReturnValue=$($created.ReturnValue))"
    }
    Write-Output "Controller launched via Win32_Process.Create (PID $($created.ProcessId); Session 0 fallback)."
}

Write-Output "Attempting to start controller with: $psExe"
try {
    if (Test-InteractiveConsole) {
        Start-ViaScheduledTask
    } else {
        Write-Output 'No active console session; using Session 0 WMI spawn.'
        Start-ViaWmi
    }
    Start-Sleep -Milliseconds 500
    # Controller owns worker-info.json; briefly wait for it to flip off 'launching'.
    $deadline = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path -LiteralPath $metaPath) {
            try {
                $m = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
                if ($m.Status -eq 'running' -and $m.ControllerPid) {
                    Write-Output "Worker $workerName started under controller (PID: $($m.ControllerPid))."
                    return
                }
                if ($m.Status -eq 'error') {
                    throw "Controller reported error: $($m.ErrorMessage)"
                }
            } catch {
                if ($_.Exception.Message -like 'Controller reported error:*') { throw }
            }
        }
        Start-Sleep -Milliseconds 250
    }
    Write-Output "Worker $workerName start issued (controller metadata not running yet)."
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
