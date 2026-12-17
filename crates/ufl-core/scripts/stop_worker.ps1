# Stop like closing a legacy unified_flamenco_launcher WT tab: Ctrl+C the shared console, return fast.
# Do not block SSH for Flamenco sign-off (legacy tab close is instantaneous from the control side).
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'SilentlyContinue'
$WorkerType = '@@WORKER_TYPE@@'
$WorkerName = '@@WORKER_NAME@@'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $WorkerType) $WorkerName
$stateRoot = Join-Path $instanceRoot 'state'
$commandPath = Join-Path $stateRoot 'commands.txt'
$metaPath = Join-Path $stateRoot 'worker-info.json'
$payloadPath = Join-Path $stateRoot 'payload.ps1'
$logPath = Join-Path (Join-Path $instanceRoot 'logs') 'worker.log'
New-Item -ItemType Directory -Path $stateRoot -Force | Out-Null

$workerPid = $null
$controllerPid = $null
if (Test-Path -LiteralPath $metaPath) {
    try {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
        if ($meta.WorkerPid) { $workerPid = [int]$meta.WorkerPid }
        if ($meta.ControllerPid) { $controllerPid = [int]$meta.ControllerPid }
    } catch {}
}

function Stop-Tree([int]$procId) {
    if ($procId -le 0) { return }
    cmd /c ("taskkill /PID {0} /T /F >nul 2>&1" -f $procId) | Out-Null
    Write-Output ("taskkill tree PID {0}" -f $procId)
}

# Same signal as closing a Windows Terminal tab attached to -NoNewWindow flamenco-worker.
if (-not ('Ufl.ConsoleCtrl' -as [type])) {
    Add-Type -Namespace Ufl -Name ConsoleCtrl -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
public static extern bool AttachConsole(uint dwProcessId);
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
public static extern bool FreeConsole();
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
public static extern bool GenerateConsoleCtrlEvent(uint dwCtrlEvent, uint dwProcessGroupId);
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError=true)]
public static extern bool SetConsoleCtrlHandler(System.IntPtr handler, bool add);
public const uint CTRL_C_EVENT = 0;
"@
}

function Send-CtrlC([int]$ProcessId) {
    if ($ProcessId -le 0) { return $false }
    # Ignore Ctrl+C in THIS process before attaching, or we abort the stop script ourselves.
    [Ufl.ConsoleCtrl]::SetConsoleCtrlHandler([IntPtr]::Zero, $true) | Out-Null
    try { [Ufl.ConsoleCtrl]::FreeConsole() | Out-Null } catch {}
    if (-not [Ufl.ConsoleCtrl]::AttachConsole([uint32]$ProcessId)) {
        [Ufl.ConsoleCtrl]::SetConsoleCtrlHandler([IntPtr]::Zero, $false) | Out-Null
        return $false
    }
    $ok = [Ufl.ConsoleCtrl]::GenerateConsoleCtrlEvent([Ufl.ConsoleCtrl]::CTRL_C_EVENT, 0)
    Start-Sleep -Milliseconds 100
    [Ufl.ConsoleCtrl]::FreeConsole() | Out-Null
    [Ufl.ConsoleCtrl]::SetConsoleCtrlHandler([IntPtr]::Zero, $false) | Out-Null
    return [bool]$ok
}

# 1) Ctrl+C the shared console (legacy tab-close). Prefer metadata PIDs; fall back to flamenco-worker.
$ctrlTargets = @()
if ($workerPid) { $ctrlTargets += $workerPid }
Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | ForEach-Object { $ctrlTargets += [int]$_.Id }
$ctrlTargets = @($ctrlTargets | Select-Object -Unique)
foreach ($procId in $ctrlTargets) {
    if (Send-CtrlC -ProcessId $procId) {
        Write-Output ("Sent Ctrl+C to PID {0}" -f $procId)
    }
}

# 2) Tell controller not to restart after Ctrl+C (and handle quit if it still owns the console).
[IO.File]::WriteAllText($commandPath, 'quit', [Text.Encoding]::UTF8)

# 3) Tear down this worker's launcher scheduled task (if any).
$tn = 'UFL-{0}-{1}' -f $WorkerType, $WorkerName
try { Stop-ScheduledTask -TaskName $tn -ErrorAction SilentlyContinue } catch {}
try { Unregister-ScheduledTask -TaskName $tn -Confirm:$false -ErrorAction SilentlyContinue } catch {}
cmd /c ("schtasks /End /TN `"{0}`" >nul 2>&1" -f $tn) | Out-Null
cmd /c ("schtasks /Delete /TN `"{0}`" /F >nul 2>&1" -f $tn) | Out-Null

# 4) Very short grace only; do not wait for Manager sign-off on the SSH path.
Start-Sleep -Milliseconds 500

function Test-PidAlive([int]$procId) {
    if ($procId -le 0) { return $false }
    return $null -ne (Get-Process -Id $procId -ErrorAction SilentlyContinue)
}

$stillWorker = Test-PidAlive $workerPid
$stillCtrl = Test-PidAlive $controllerPid
$stillFlamenco = $null -ne (Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | Select-Object -First 1)

# 5) Last resort: metadata PIDs only (no full CIM process sweep).
if ($stillWorker) { Stop-Tree $workerPid }
if ($stillCtrl) { Stop-Tree $controllerPid }
if ($stillFlamenco -and -not $workerPid) {
    # No metadata PID; force leftover flamenco-worker as last resort (same as stuck tab).
    Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | ForEach-Object {
        Stop-Tree ([int]$_.Id)
    }
}

[IO.File]::WriteAllText($commandPath, '', [Text.Encoding]::UTF8)

$stopped = [ordered]@{
    WorkerName    = $WorkerName
    WorkerType    = $WorkerType
    Status        = 'stopped'
    WorkerPid     = $null
    ControllerPid = $null
    Restarts      = 0
    LastExitCode  = 0
    LogPath       = $logPath
    CommandPath   = $commandPath
    PayloadPath   = $payloadPath
    UpdatedAtUtc  = (Get-Date).ToUniversalTime().ToString('o')
}
($stopped | ConvertTo-Json -Depth 5) | Set-Content -LiteralPath $metaPath -Encoding UTF8
Write-Output ("Stop complete for worker {0}." -f $WorkerName)
# Native schtasks/taskkill "not found" must not make the SSH wrapper see $? = false.
exit 0
