# Stop Flamenco/SheepIt like closing a legacy terminal tab: Ctrl+C the console group, then clean up.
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
$launcherPath = Join-Path $stateRoot 'start-controller.ps1'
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

# Same signal you get from closing a terminal tab attached to the worker console.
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
    Start-Sleep -Milliseconds 200
    [Ufl.ConsoleCtrl]::FreeConsole() | Out-Null
    [Ufl.ConsoleCtrl]::SetConsoleCtrlHandler([IntPtr]::Zero, $false) | Out-Null
    return [bool]$ok
}

# Prefer Ctrl+C against flamenco-worker (and the payload host that shares its console).
$ctrlTargets = @()
Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | ForEach-Object { $ctrlTargets += [int]$_.Id }
if ($workerPid) { $ctrlTargets += $workerPid }
$ctrlTargets = @($ctrlTargets | Select-Object -Unique)
foreach ($procId in $ctrlTargets) {
    if (Send-CtrlC -ProcessId $procId) {
        Write-Output ("Sent Ctrl+C to PID {0}" -f $procId)
    }
}

# Let Flamenco finish sign-off (legacy tab-close path).
$deadline = (Get-Date).AddSeconds(15)
while ((Get-Date) -lt $deadline) {
    if (-not (Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 400
}

# Ask controller to exit without restart once the worker is gone / signaled.
[IO.File]::WriteAllText($commandPath, 'quit', [Text.Encoding]::UTF8)
Start-Sleep -Milliseconds 800

$tn = 'UFL-{0}-{1}' -f $WorkerType, $WorkerName
try { Stop-ScheduledTask -TaskName $tn -ErrorAction SilentlyContinue } catch {}
try { Unregister-ScheduledTask -TaskName $tn -Confirm:$false -ErrorAction SilentlyContinue } catch {}
cmd /c ("schtasks /End /TN `"{0}`" >nul 2>&1" -f $tn) | Out-Null
cmd /c ("schtasks /Delete /TN `"{0}`" /F >nul 2>&1" -f $tn) | Out-Null

if ($workerPid) { Stop-Tree $workerPid }
if ($controllerPid) { Stop-Tree $controllerPid }

# Last resort only: same as a stuck process after tab close fails.
Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | ForEach-Object {
    Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
    Write-Output ("Force-killed leftover flamenco-worker PID {0}" -f $_.Id)
}

$markers = @(
    ('\UnifiedWorkers\{0}\{1}\' -f $WorkerType, $WorkerName),
    ('-WorkerName ''{0}''' -f $WorkerName),
    ('-WorkerName "{0}"' -f $WorkerName),
    'start-controller.ps1',
    'start-controller.vbs',
    $payloadPath,
    $launcherPath
)
Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
    Where-Object {
        $cl = $_.CommandLine
        ($_.Name -eq 'pwsh.exe' -or $_.Name -eq 'powershell.exe' -or $_.Name -eq 'cmd.exe' -or $_.Name -eq 'wscript.exe') -and
        $cl -and
        ($markers | Where-Object { $cl -like ('*{0}*' -f $_) } | Select-Object -First 1)
    } |
    ForEach-Object { Stop-Tree ([int]$_.ProcessId) }

[IO.File]::WriteAllText($commandPath, '', [Text.Encoding]::UTF8)

$stopped = [ordered]@{
    WorkerName    = $WorkerName
    WorkerType    = $WorkerType
    Status        = 'stopped'
    WorkerPid     = $null
    ControllerPid = $null
    Restarts      = 0
    LastExitCode  = 0
    LogPath       = (Join-Path (Join-Path $instanceRoot 'logs') 'worker.log')
    CommandPath   = $commandPath
    PayloadPath   = $payloadPath
    UpdatedAtUtc  = (Get-Date).ToUniversalTime().ToString('o')
}
($stopped | ConvertTo-Json -Depth 5) | Set-Content -LiteralPath $metaPath -Encoding UTF8
Write-Output ("Stop complete for worker {0}." -f $WorkerName)
# Native schtasks/taskkill "not found" must not make the SSH wrapper see $? = false.
exit 0
