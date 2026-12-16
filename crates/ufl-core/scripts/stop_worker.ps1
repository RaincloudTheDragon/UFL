# Stop Flamenco/SheepIt worker: quit file + kill process tree (payload ignores stdin while -Wait).
$ProgressPreference = 'SilentlyContinue'
$WorkerType = '@@WORKER_TYPE@@'
$WorkerName = '@@WORKER_NAME@@'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $WorkerType) $WorkerName
$stateRoot = Join-Path $instanceRoot 'state'
$commandPath = Join-Path $stateRoot 'commands.txt'
$metaPath = Join-Path $stateRoot 'worker-info.json'
New-Item -ItemType Directory -Path $stateRoot -Force | Out-Null
[IO.File]::WriteAllText($commandPath, 'quit', [Text.Encoding]::UTF8)

function Stop-Tree([int]$procId) {
    if ($procId -le 0) { return }
    try {
        $proc = Get-Process -Id $procId -ErrorAction Stop
        # Kill children first, then the process (payload hosts flamenco-worker).
        Get-CimInstance Win32_Process -Filter "ParentProcessId=$procId" -ErrorAction SilentlyContinue |
            ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
        Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue
        Write-Output "Killed PID $procId ($($proc.ProcessName))"
    } catch {}
}

if (Test-Path -LiteralPath $metaPath) {
    try {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
        if ($meta.WorkerPid) { Stop-Tree ([int]$meta.WorkerPid) }
        if ($meta.ControllerPid) { Stop-Tree ([int]$meta.ControllerPid) }
    } catch {}
}

# Belt-and-suspenders for Flamenco exe left orphaned after payload exit.
Get-Process -Name 'flamenco-worker' -ErrorAction SilentlyContinue | ForEach-Object {
    Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
    Write-Output "Killed orphan flamenco-worker PID $($_.Id)"
}

if (Test-Path -LiteralPath $metaPath) {
    try {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
        $meta | Add-Member -NotePropertyName Status -NotePropertyValue 'stopped' -Force
        $meta | Add-Member -NotePropertyName WorkerPid -NotePropertyValue $null -Force
        $meta | Add-Member -NotePropertyName ControllerPid -NotePropertyValue $null -Force
        ($meta | ConvertTo-Json -Depth 5) | Set-Content -LiteralPath $metaPath -Encoding UTF8
    } catch {}
}

Write-Output "Quit/kill issued for worker $WorkerName."
