# Read remote worker-info.json and emit compressed JSON on stdout.
param(
    [Parameter(Mandatory = $false)]
    [string]$WorkerType = '@@WORKER_TYPE@@',

    [Parameter(Mandatory = $false)]
    [string]$WorkerName = '@@WORKER_NAME@@'
)

$ProgressPreference = 'SilentlyContinue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
$instanceRoot = Join-Path (Join-Path $dataRoot $WorkerType) $WorkerName
$metaPath = Join-Path $instanceRoot 'state\worker-info.json'
if (Test-Path $metaPath) {
    try {
        $meta = Get-Content $metaPath -Raw | ConvertFrom-Json
        $meta | ConvertTo-Json -Depth 5 -Compress
    }
    catch {
        Write-Error "Error reading metadata: $($_.Exception.Message)"
    }
}
else {
    Write-Error "Metadata file not found at $metaPath"
}
