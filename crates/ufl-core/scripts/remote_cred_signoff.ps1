# On the worker host: POST /api/v3/worker/sign-off with local credentials (clears Manager error → offline).
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'SilentlyContinue'
$ManagerUrl = '@@MANAGER_URL@@'.Trim().TrimEnd('/')
$WorkerPath = '@@WORKER_PATH@@'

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
function Get-YamlSimpleValue([string]$text, [string]$key) {
    foreach ($line in ($text -split "`r?`n")) {
        if ($line -match ("^\s*{0}\s*:\s*(.+)\s*$" -f [regex]::Escape($key))) {
            return $Matches[1].Trim().Trim('"').Trim("'")
        }
    }
    return $null
}

if ($WorkerPath -and (Test-Path -LiteralPath (Join-Path $WorkerPath 'flamenco-worker.yaml'))) {
    $yt = Get-Content -LiteralPath (Join-Path $WorkerPath 'flamenco-worker.yaml') -Raw
    $from = Get-YamlSimpleValue $yt 'manager_url'
    if ($from) { $ManagerUrl = $from.Trim().TrimEnd('/') }
}
$ManagerUrl = Resolve-ManagerIpv4 $ManagerUrl
if (-not $ManagerUrl) {
    Write-Output 'cred_signoff: no manager_url'
    exit 0
}

# Credentials live under the UFL worker install dir (@@WORKER_PATH@@), not Flamenco's stock appdata tree.
$credRoot = if ($WorkerPath) { $WorkerPath } else { Join-Path $env:LOCALAPPDATA 'UFL\Flamenco' }
$credPath = Join-Path $credRoot 'flamenco-worker-credentials.yaml'
if (-not (Test-Path -LiteralPath $credPath)) {
    Write-Output ("cred_signoff: no credentials at {0}" -f $credPath)
    exit 0
}
$ct = Get-Content -LiteralPath $credPath -Raw
$id = Get-YamlSimpleValue $ct 'worker_id'
$secret = Get-YamlSimpleValue $ct 'worker_secret'
if (-not ($id -and $secret)) {
    Write-Output 'cred_signoff: credentials file missing worker_id/worker_secret'
    exit 0
}
try {
    $pair = '{0}:{1}' -f $id, $secret
    $b64 = [Convert]::ToBase64String([Text.Encoding]::ASCII.GetBytes($pair))
    Invoke-WebRequest -Uri ($ManagerUrl + '/api/v3/worker/sign-off') -Method POST -Headers @{ Authorization = ('Basic {0}' -f $b64) } -UseBasicParsing -TimeoutSec 8 | Out-Null
    Write-Output 'cred_signoff: ok'
} catch {
    Write-Output ("cred_signoff: {0}" -f $_.Exception.Message)
}
exit 0
