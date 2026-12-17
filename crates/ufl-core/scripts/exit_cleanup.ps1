# Detached exit helper. Force IPv4 for Manager. setstatus → wait offline → kill ssh PIDs.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'SilentlyContinue'
$ManagerUrl = '@@MANAGER_URL@@'.Trim().TrimEnd('/')
$NamesCsv = '@@WORKER_NAMES@@'
$PidsCsv = '@@SSH_PIDS@@'
$names = @($NamesCsv -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ })
$sshPids = @($PidsCsv -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ } | ForEach-Object { [int]$_ })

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

if (-not $ManagerUrl -or $names.Count -eq 0) {
    foreach ($p in $sshPids) { cmd /c ("taskkill /PID {0} /T /F >nul 2>&1" -f $p) | Out-Null }
    exit 0
}

function Get-WorkerEntries([string]$url) {
    try {
        $list = Invoke-RestMethod -Uri ($url + '/api/v3/worker-mgt/workers') -Method GET -TimeoutSec 5
    } catch { return @() }
    if ($null -ne $list.workers) { return @($list.workers) }
    if ($list -is [System.Array]) { return @($list) }
    if ($null -ne $list) { return @($list) }
    return @()
}

$entries = Get-WorkerEntries $ManagerUrl
$idByName = @{}
foreach ($e in $entries) {
    if ($e.name) { $idByName[[string]$e.name.ToLowerInvariant()] = [string]$e.id }
}
foreach ($n in $names) {
    $id = $idByName[$n.ToLowerInvariant()]
    if (-not $id) { continue }
    try {
        $body = '{"status":"offline","is_lazy":false}'
        Invoke-RestMethod -Uri ($ManagerUrl + '/api/v3/worker-mgt/workers/' + $id + '/setstatus') -Method POST -ContentType 'application/json' -Body $body -TimeoutSec 5 | Out-Null
    } catch {}
}

$deadline = [datetime]::UtcNow.AddSeconds(15)
while ([datetime]::UtcNow -lt $deadline) {
    $left = @()
    $now = Get-WorkerEntries $ManagerUrl
    foreach ($n in $names) {
        $w = $now | Where-Object { $_.name -ieq $n } | Select-Object -First 1
        if ($null -eq $w) { continue }
        if ([string]$w.status -ne 'offline') { $left += $n }
    }
    if ($left.Count -eq 0) { break }
    Start-Sleep -Milliseconds 400
}

foreach ($p in $sshPids) {
    cmd /c ("taskkill /PID {0} /T /F >nul 2>&1" -f $p) | Out-Null
}
exit 0
