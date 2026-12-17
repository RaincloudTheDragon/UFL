# Control-PC: fire setstatus offline for many workers ASAP. Prefer IPv4 (link-local AAAA can hang HTTP).
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'SilentlyContinue'
$ManagerUrl = '@@MANAGER_URL@@'.Trim().TrimEnd('/')
$NamesCsv = '@@WORKER_NAMES@@'
$names = @($NamesCsv -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ })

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
if (-not $ManagerUrl -or $names.Count -eq 0) { exit 0 }

try {
    $list = Invoke-RestMethod -Uri ($ManagerUrl + '/api/v3/worker-mgt/workers') -Method GET -TimeoutSec 5
} catch {
    Write-Output ("batch_setstatus: list failed at {0}: {1}" -f $ManagerUrl, $_.Exception.Message)
    exit 1
}

$entries = @()
if ($null -ne $list.workers) { $entries = @($list.workers) }
elseif ($list -is [System.Array]) { $entries = @($list) }
elseif ($null -ne $list) { $entries = @($list) }

# Case-insensitive name → id (Manager display names may differ only by case).
$idByName = @{}
foreach ($e in $entries) {
    if ($e.name) { $idByName[[string]$e.name.ToLowerInvariant()] = [string]$e.id }
}
$body = '{"status":"offline","is_lazy":false}'
$ok = 0
foreach ($n in $names) {
    $id = $idByName[$n.ToLowerInvariant()]
    if (-not $id) { Write-Output ("batch_setstatus: missing {0}" -f $n); continue }
    try {
        Invoke-RestMethod -Uri ($ManagerUrl + '/api/v3/worker-mgt/workers/' + $id + '/setstatus') -Method POST -ContentType 'application/json' -Body $body -TimeoutSec 5 | Out-Null
        Write-Output ("setstatus offline {0}" -f $n)
        $ok++
    } catch {
        Write-Output ("setstatus fail {0}: {1}" -f $n, $_.Exception.Message)
    }
}
Write-Output ("batch_setstatus: {0}/{1} via {2}" -f $ok, $names.Count, $ManagerUrl)
if ($ok -eq 0) { exit 1 }
exit 0
