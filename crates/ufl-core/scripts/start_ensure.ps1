# Start remote_worker_controller; payload.b64 must already exist at PAYLOAD_B64_PATH.
# No backtick line-continuations; they break after SSH stdin temp-file write.
# No .cmd action; that spawns a blank console. Use schtasks /IT → wscript → VBS Run style 0.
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
$vbsPath = Join-Path $stateRoot 'start-controller.vbs'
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
    UpdatedAtUtc = (Get-Date).ToUniversalTime().ToString('o')
} | ConvertTo-Json -Depth 5
Set-Content -LiteralPath $metaPath -Value $launchMeta -Encoding UTF8

$pwsh = Get-Command pwsh -ErrorAction SilentlyContinue
$psExe = if ($pwsh) { $pwsh.Source } else { (Get-Command powershell -ErrorAction Stop).Source }

function Escape-SingleQuoted([string]$Value) {
    return $Value.Replace([string][char]39, ([string][char]39 + [char]39))
}

function New-SingleQuoted([string]$Value) {
    return ([string][char]39) + (Escape-SingleQuoted $Value) + ([char]39)
}

$launcherLines = New-Object System.Collections.Generic.List[string]
[void]$launcherLines.Add('$ErrorActionPreference = ''Stop''')
[void]$launcherLines.Add('Set-Location -LiteralPath ' + (New-SingleQuoted $dataRoot))
$call = ([string][char]38) + ' ' + (New-SingleQuoted $psExe) + ' -NoLogo -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File ' + (New-SingleQuoted $controllerPath) + ' -WorkerName ' + (New-SingleQuoted $workerName) + ' -WorkerType ' + (New-SingleQuoted $workerType) + ' -PayloadBase64Path ' + (New-SingleQuoted $payloadBase64Path)
[void]$launcherLines.Add($call)
[IO.File]::WriteAllLines($launcherPath, $launcherLines.ToArray(), [Text.UTF8Encoding]::new($false))

# VBS Run style 0 avoids Windows Terminal grabbing a blank console for pwsh (Hidden is not enough).
$vbs = @(
    'Set sh = CreateObject("WScript.Shell")'
    ('sh.CurrentDirectory = "{0}"' -f $dataRoot.Replace('"', '""'))
    ('sh.Run """{0}"" -NoLogo -NoProfile -ExecutionPolicy Bypass -File ""{1}""", 0, False' -f $psExe.Replace('"', '""'), $launcherPath.Replace('"', '""'))
) -join "`r`n"
[IO.File]::WriteAllText($vbsPath, $vbs, [Text.ASCIIEncoding]::new())

function Test-InteractiveConsole {
    try {
        $outFile = Join-Path $env:TEMP ('ufl-quser-' + [guid]::NewGuid().ToString() + '.txt')
        $errFile = Join-Path $env:TEMP ('ufl-quser-err-' + [guid]::NewGuid().ToString() + '.txt')
        $p = Start-Process -FilePath "$env:SystemRoot\System32\query.exe" -ArgumentList @('user') -NoNewWindow -PassThru -RedirectStandardOutput $outFile -RedirectStandardError $errFile
        if (-not $p.WaitForExit(3000)) {
            try { $p.Kill() } catch {}
            Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
            return $false
        }
        $q = Get-Content -LiteralPath $outFile -Raw -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
        return [bool]($q -match '(?i)console\s+\d+\s+Active')
    } catch {
        return $false
    }
}

function Write-EnsureLog([string]$Message) {
    # Bootstrap lines prove ensure ran even when the controller never opens the log.
    $line = '[{0}] ensure: {1}' -f (Get-Date).ToString('o'), $Message
    try { Add-Content -LiteralPath $logPath -Value $line -Encoding UTF8 } catch {}
    Write-Output $Message
}

function Get-MetaStatus {
    if (-not (Test-Path -LiteralPath $metaPath)) { return $null }
    try { return (Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json) } catch { return $null }
}

function Wait-ForControllerProgress {
    param([int]$Seconds = 8)
    # initializing = VBS/pwsh reached controller; running = payload host up.
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        $m = Get-MetaStatus
        if ($null -ne $m) {
            if ($m.Status -eq 'error') {
                throw ("Controller reported error: {0}" -f $m.ErrorMessage)
            }
            if ($m.Status -eq 'running' -and $m.ControllerPid) {
                return 'running'
            }
            if ($m.Status -eq 'initializing' -and $m.ControllerPid) {
                return 'initializing'
            }
        }
        Start-Sleep -Milliseconds 250
    }
    return 'timeout'
}

function Get-TaskDiag([string]$TaskName) {
    try {
        $info = Get-ScheduledTaskInfo -TaskName $TaskName -ErrorAction Stop
        return ('LastTaskResult={0}; LastRunTime={1}; State={2}' -f $info.LastTaskResult, $info.LastRunTime, (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue).State)
    } catch {
        return 'task info unavailable'
    }
}

function Invoke-Schtasks {
    param([Parameter(Mandatory)][string[]]$ArgumentList)
    # Array args avoid cmd /c quote mangling on /TR paths with spaces.
    $outFile = Join-Path $env:TEMP ('ufl-schtasks-' + [guid]::NewGuid().ToString() + '.txt')
    $errFile = Join-Path $env:TEMP ('ufl-schtasks-err-' + [guid]::NewGuid().ToString() + '.txt')
    $p = Start-Process -FilePath (Join-Path $env:SystemRoot 'System32\schtasks.exe') -ArgumentList $ArgumentList -Wait -PassThru -NoNewWindow -RedirectStandardOutput $outFile -RedirectStandardError $errFile
    $text = ''
    try { $text = ((Get-Content -LiteralPath $outFile -Raw -ErrorAction SilentlyContinue) + (Get-Content -LiteralPath $errFile -Raw -ErrorAction SilentlyContinue)).Trim() } catch {}
    Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
    return [pscustomobject]@{ ExitCode = [int]$p.ExitCode; Output = $text }
}

function Start-ViaScheduledTask {
    # schtasks /IT injects into the logged-on console (mapped drives). The PowerShell task cmdlets from SSH Session 0 often queue but never run; that left meta stuck at launching.
    # /TR is wscript (GUI) → VBS Run style 0 → no blank console; VBS exits immediately so /Run does not hang.
    $tn = 'UFL-{0}-{1}' -f $workerType, $workerName
    $wscript = Join-Path $env:SystemRoot 'System32\wscript.exe'
    # One /TR argv: quoted exe + args; spaces in the vbs path are fine.
    $tr = '"{0}" //B //Nologo "{1}"' -f $wscript, $vbsPath
    [void](Invoke-Schtasks -ArgumentList @('/Delete', '/TN', $tn, '/F'))
    $create = Invoke-Schtasks -ArgumentList @('/Create', '/TN', $tn, '/TR', $tr, '/SC', 'ONCE', '/ST', '23:59', '/RL', 'LIMITED', '/IT', '/F')
    if ($create.ExitCode -ne 0) { throw ("schtasks /Create failed: {0}" -f $create.Output) }
    $run = Invoke-Schtasks -ArgumentList @('/Run', '/TN', $tn)
    if ($run.ExitCode -ne 0) { throw ("schtasks /Run failed: {0}" -f $run.Output) }
    Write-EnsureLog ("Controller launched via schtasks /IT wscript task {0}." -f $tn)
    return $tn
}

function Start-ViaWmi {
    $commandLine = '"{0}" -NoLogo -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "{1}"' -f $psExe, $launcherPath
    $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine      = $commandLine
        CurrentDirectory = $dataRoot
    }
    if ($null -eq $created -or [int]$created.ReturnValue -ne 0) {
        throw ("Win32_Process.Create failed (ReturnValue={0})" -f $created.ReturnValue)
    }
    Write-EnsureLog ("Controller launched via Win32_Process.Create (PID {0}, Session 0 fallback)." -f $created.ProcessId)
}

Write-EnsureLog ("Attempting to start controller with: {0}" -f $psExe)
$taskName = $null
try {
    $progress = 'timeout'
    if (Test-InteractiveConsole) {
        $taskName = Start-ViaScheduledTask
        Start-Sleep -Milliseconds 500
        $progress = Wait-ForControllerProgress -Seconds 6
        if ($progress -eq 'timeout') {
            $diag = Get-TaskDiag $taskName
            Write-EnsureLog ("schtasks /IT did not advance metadata ({0}); falling back to WMI." -f $diag)
            Start-ViaWmi
            $progress = Wait-ForControllerProgress -Seconds 8
        }
    } else {
        Write-EnsureLog 'No active console session; using Session 0 WMI spawn.'
        Start-ViaWmi
        $progress = Wait-ForControllerProgress -Seconds 8
    }

    if ($progress -eq 'running') {
        $m = Get-MetaStatus
        Write-EnsureLog ("Worker {0} started under controller (PID: {1})." -f $workerName, $m.ControllerPid)
        return
    }
    if ($progress -eq 'initializing') {
        $m = Get-MetaStatus
        Write-EnsureLog ("Worker {0} controller initializing (PID: {1})." -f $workerName, $m.ControllerPid)
        return
    }

    $diag = if ($taskName) { Get-TaskDiag $taskName } else { 'no scheduled task' }
    throw ("Controller never left launching ({0})." -f $diag)
} catch {
    $errorMeta = [pscustomobject]@{
        WorkerName = $workerName; WorkerType = $workerType; Status = 'error'
        ControllerPid = $null; WorkerPid = $null; Restarts = 0; LastExitCode = 1
        LogPath = $logPath; CommandPath = $commandPath; PayloadPath = $payloadPath
        UpdatedAtUtc = (Get-Date).ToUniversalTime().ToString('o')
        ErrorMessage = ("Controller startup failed: {0}" -f $_.Exception.Message)
    } | ConvertTo-Json -Depth 5
    Set-Content -LiteralPath $metaPath -Value $errorMeta -Encoding UTF8
    throw
}
