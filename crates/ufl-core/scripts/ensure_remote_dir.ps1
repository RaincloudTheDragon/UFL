# Ensure a remote directory exists.
# Rust replaces @@REMOTE_DIR@@ before piping over SSH stdin (no param(); works with powershell -Command -).
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$RemoteDir = '@@REMOTE_DIR@@'
New-Item -ItemType Directory -Path $RemoteDir -Force | Out-Null
if (-not (Test-Path -LiteralPath $RemoteDir)) {
    throw "Failed to create remote directory: $RemoteDir"
}
Write-Output "Ensured $RemoteDir"

