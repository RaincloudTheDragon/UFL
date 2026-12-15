# Write quit to the remote worker command file.
param(
    [Parameter(Mandatory = $false)]
    [string]$WorkerType = '@@WORKER_TYPE@@',

    [Parameter(Mandatory = $false)]
    [string]$WorkerName = '@@WORKER_NAME@@'
)

$ProgressPreference = 'SilentlyContinue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $WorkerType) $WorkerName
$commandPath = Join-Path $instanceRoot 'state\commands.txt'
[IO.File]::WriteAllText($commandPath, 'quit', [System.Text.Encoding]::UTF8)
Write-Host "Quit command sent to worker $WorkerName."
