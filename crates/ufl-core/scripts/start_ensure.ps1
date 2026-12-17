# Start remote_worker_controller; payload.b64 must already exist at PAYLOAD_B64_PATH.
# No backtick line-continuations; they break after SSH stdin temp-file write.
# No .cmd action; that spawns a blank console; use a hidden Interactive scheduled task.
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

function Start-ViaScheduledTask {
    # Interactive task runs wscript (GUI subsystem) which starts pwsh with Run style 0; no WT/cmd spawn.
    $tn = 'UFL-{0}-{1}' -f $workerType, $workerName
    Unregister-ScheduledTask -TaskName $tn -Confirm:$false -ErrorAction SilentlyContinue

    $wscript = Join-Path $env:SystemRoot 'System32\wscript.exe'
    $action = New-ScheduledTaskAction -Execute $wscript -Argument ('//B //Nologo "{0}"' -f $vbsPath) -WorkingDirectory $dataRoot
    $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -ExecutionTimeLimit ([TimeSpan]::Zero) -Hidden
    $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Limited
    Register-ScheduledTask -TaskName $tn -Action $action -Settings $settings -Principal $principal -Force | Out-Null
    Start-ScheduledTask -TaskName $tn
    Write-Output ("Controller launched via hidden Interactive wscript task {0}." -f $tn)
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
    Write-Output ("Controller launched via Win32_Process.Create (PID {0}, Session 0 fallback)." -f $created.ProcessId)
}

Write-Output ("Attempting to start controller with: {0}" -f $psExe)
try {
    if (Test-InteractiveConsole) {
        Start-ViaScheduledTask
    } else {
        Write-Output 'No active console session; using Session 0 WMI spawn.'
        Start-ViaWmi
    }
    Start-Sleep -Milliseconds 800
    $deadline = (Get-Date).AddSeconds(8)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path -LiteralPath $metaPath) {
            try {
                $m = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
                if ($m.Status -eq 'running' -and $m.ControllerPid) {
                    Write-Output ("Worker {0} started under controller (PID: {1})." -f $workerName, $m.ControllerPid)
                    return
                }
                if ($m.Status -eq 'error') {
                    throw ("Controller reported error: {0}" -f $m.ErrorMessage)
                }
            } catch {
                if ($_.Exception.Message -like 'Controller reported error:*') { throw }
            }
        }
        Start-Sleep -Milliseconds 250
    }
    Write-Output ("Worker {0} start issued (controller metadata not running yet)." -f $workerName)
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
