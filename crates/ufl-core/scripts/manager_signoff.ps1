# Control-PC: setstatus offline, poll until status is explicitly offline (never treat empty list as success).
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'SilentlyContinue'
$WorkerName = '@@WORKER_NAME@@'
$ManagerUrl = '@@MANAGER_URL@@'.Trim().TrimEnd('/')

function Resolve-ManagerIpv4([string]$url) {
    if (-not $url) { return $url }
    try {
        $u = [Uri]$url
        $v4 = [System.Net.Dns]::GetHostAddresses($u.Host) | Where-Object { $_.AddressFamily -eq 'InterNetwork' } | Select-Object -First 1
        if (-not $v4) { return $url.TrimEnd('/') }
        $b = New-Object System.UriBuilder($u)
        $b.Host = $v4.IPAddressToString
        return $b.Uri.AbsoluteUri.TrimEnd('/')
    } catch { return $url.TrimEnd('/') }
}
$ManagerUrl = Resolve-ManagerIpv4 $ManagerUrl
if (-not $ManagerUrl) {
    Write-Output 'manager_signoff: empty manager_url'
    exit 1
}

function Get-WorkerEntries([string]$url) {
    try {
        $list = Invoke-RestMethod -Uri ($url + '/api/v3/worker-mgt/workers') -Method GET -TimeoutSec 5
    } catch {
        Write-Output ("manager_signoff: list error: {0}" -f $_.Exception.Message)
        return $null
    }
    if ($null -ne $list.workers) { return @($list.workers) }
    if ($list -is [System.Array]) { return @($list) }
    if ($null -ne $list) { return @($list) }
    return @()
}

$entries = Get-WorkerEntries $ManagerUrl
if ($null -eq $entries -or $entries.Count -eq 0) {
    Write-Output ("manager_signoff: list failed or empty at {0}" -f $ManagerUrl)
    exit 1
}
$match = $entries | Where-Object { $_.name -ieq $WorkerName } | Select-Object -First 1
if (-not $match) {
    Write-Output ("manager_signoff: '{0}' not on Manager (already gone)" -f $WorkerName)
    exit 0
}

$id = [string]$match.id
try {
    $body = '{"status":"offline","is_lazy":false}'
    Invoke-RestMethod -Uri ($ManagerUrl + '/api/v3/worker-mgt/workers/' + $id + '/setstatus') -Method POST -ContentType 'application/json' -Body $body -TimeoutSec 5 | Out-Null
    Write-Output ("manager_signoff: setstatus offline {0} ({1}) via {2}" -f $WorkerName, $id, $ManagerUrl)
} catch {
    Write-Output ("manager_signoff: setstatus failed: {0}" -f $_.Exception.Message)
    exit 1
}

$deadline = [datetime]::UtcNow.AddSeconds(15)
while ([datetime]::UtcNow -lt $deadline) {
    $now = Get-WorkerEntries $ManagerUrl
    if ($null -eq $now) {
        # Transient list failure — keep waiting; do NOT treat as offline.
        Start-Sleep -Milliseconds 400
        continue
    }
    $w = $now | Where-Object { $_.name -ieq $WorkerName } | Select-Object -First 1
    if ($null -ne $w -and [string]$w.status -eq 'offline') {
        Write-Output ("manager_signoff: {0} is offline" -f $WorkerName)
        exit 0
    }
    Start-Sleep -Milliseconds 400
}

$final = Get-WorkerEntries $ManagerUrl
$fw = if ($null -ne $final) { $final | Where-Object { $_.name -ieq $WorkerName } | Select-Object -First 1 } else { $null }
$st = if ($fw) { [string]$fw.status } else { 'missing' }
Write-Output ("manager_signoff: {0} still {1} after wait" -f $WorkerName, $st)
exit 1
