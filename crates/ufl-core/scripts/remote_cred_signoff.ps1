# On the worker host: POST /api/v3/worker/sign-off with local credentials (clears Manager error → offline).
# 403 Forbidden = wrong identity: move the stale creds aside and exit 2 (Rust re-runs once so Start can re-register).
# Other POST failures (connection refused, timeouts, 5xx) retry with backoff, then exit 1 so Start can abort.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'SilentlyContinue'
$ManagerUrl = '@@MANAGER_URL@@'.Trim().TrimEnd('/')
$WorkerPath = '@@WORKER_PATH@@'
# Print immediately so the control-side SSH setup watchdog sees a live session before DNS/HTTP.
Write-Output 'cred_signoff: start'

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
function Get-HttpStatusCode($err) {
    try {
        if ($null -ne $err.Exception.Response -and $null -ne $err.Exception.Response.StatusCode) {
            return [int]$err.Exception.Response.StatusCode
        }
    } catch {}
    # Fallback: parse "(403) Forbidden" style messages from Invoke-WebRequest.
    if ($err.Exception.Message -match '\(403\)') { return 403 }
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

# Stock Flamenco credential trees first (where workers actually register), then UFL install dir.
# Linux: ~/.local/share/flamenco/
# Windows: %LocalAppData%\Blender Foundation\Flamenco\
# GetFolderPath works on Linux pwsh; $env:LOCALAPPDATA is empty there.
$localApp = [Environment]::GetFolderPath('LocalApplicationData')
$homeShare = if ($env:HOME) { Join-Path $env:HOME '.local/share' } else { $null }
$uflRoot = if ($WorkerPath) { $WorkerPath } else { Join-Path $localApp 'UFL\Flamenco' }
$credCandidates = @(
    $(if ($homeShare) { Join-Path $homeShare 'flamenco\flamenco-worker-credentials.yaml' }),
    $(if ($localApp) { Join-Path $localApp 'flamenco\flamenco-worker-credentials.yaml' }),
    $(if ($localApp) { Join-Path $localApp 'Blender Foundation\Flamenco\flamenco-worker-credentials.yaml' }),
    $(Join-Path $uflRoot 'flamenco-worker-credentials.yaml')
) | Where-Object { $_ }
$credPath = $credCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $credPath) {
    Write-Output ("cred_signoff: no credentials (tried: {0})" -f ($credCandidates -join '; '))
    exit 0
}
Write-Output ("cred_signoff: using {0}" -f $credPath)
$ct = Get-Content -LiteralPath $credPath -Raw
$id = Get-YamlSimpleValue $ct 'worker_id'
$secret = Get-YamlSimpleValue $ct 'worker_secret'
if (-not ($id -and $secret)) {
    Write-Output 'cred_signoff: credentials file missing worker_id/worker_secret'
    exit 0
}

$pair = '{0}:{1}' -f $id, $secret
$b64 = [Convert]::ToBase64String([Text.Encoding]::ASCII.GetBytes($pair))
$uri = $ManagerUrl + '/api/v3/worker/sign-off'
$headers = @{ Authorization = ('Basic {0}' -f $b64) }
$maxAttempts = 4
$delaySec = 1
$lastErr = $null
for ($i = 1; $i -le $maxAttempts; $i++) {
    try {
        Invoke-WebRequest -Uri $uri -Method POST -Headers $headers -UseBasicParsing -TimeoutSec 8 | Out-Null
        Write-Output 'cred_signoff: ok'
        exit 0
    } catch {
        $code = Get-HttpStatusCode $_
        $lastErr = $_.Exception.Message
        if ($code -eq 403) {
            # Wrong identity for this Manager worker - clear so flamenco-worker can re-register on Start.
            $aside = "{0}.stale-403-{1}" -f $credPath, (Get-Date -Format 'yyyyMMddHHmmss')
            try {
                Move-Item -LiteralPath $credPath -Destination $aside -Force
                Write-Output ("cred_signoff: 403 forbidden - moved stale creds aside to {0}" -f $aside)
            } catch {
                Write-Output ("cred_signoff: 403 forbidden - failed to move aside {0}: {1}" -f $credPath, $_.Exception.Message)
            }
            Write-Output 'cred_signoff: stale creds cleared, retry sign-off'
            exit 2
        }
        Write-Output ("cred_signoff: attempt {0}/{1} failed: {2}" -f $i, $maxAttempts, $lastErr)
        if ($i -lt $maxAttempts) {
            Start-Sleep -Seconds $delaySec
            $delaySec = [Math]::Min(($delaySec * 2), 8)
        }
    }
}
Write-Output ("cred_signoff: failed after retries: {0}" -f $lastErr)
exit 1
