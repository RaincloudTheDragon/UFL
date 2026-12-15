# Ensure a remote directory exists.
# Rust replaces @@REMOTE_DIR@@ before piping over SSH stdin.
param(
    [Parameter(Mandatory = $false)]
    [string]$RemoteDir = '@@REMOTE_DIR@@'
)

$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Path $RemoteDir -Force | Out-Null
Write-Output "Ensured $RemoteDir"
