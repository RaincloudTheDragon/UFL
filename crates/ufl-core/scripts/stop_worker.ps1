# Stop Flamenco/SheepIt worker: quit file, end scheduled task, kill leftovers.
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
        cmd /c "taskkill /PID $procId /T /F" | Out-Null
        Write-Output "Killed PID $procId"
    } catch {}
}

# Give the controller a moment to honor quit without restarting.
Start-Sleep -Milliseconds 800

# schtasks /IT start leaves UFL-<type>-<name> registered; /End stops that process tree.
$tn = "UFL-$WorkerType-$WorkerName"
cmd /c "schtasks /End /TN `"$tn`"" | Out-Null
cmd /c "schtasks /Delete /TN `"$tn`" /F" | Out-Null

if (Test-Path -LiteralPath $metaPath) {
    try {
        $meta = Get-Content -LiteralPath $metaPath -Raw | ConvertFrom-Json
        if ($meta.WorkerPid) { Stop-Tree ([int]$meta.WorkerPid) }
        if ($meta.ControllerPid) { Stop-Tree ([int]$meta.ControllerPid) }
    } catch {}
}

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
