# Write a Base64 payload to an absolute remote path (creates parent dirs).
# Rust replaces @@REMOTE_PATH@@ and @@FILE_BASE64@@ before piping over SSH stdin.
param(
    [Parameter(Mandatory = $false)]
    [string]$RemotePath = '@@REMOTE_PATH@@',
    [Parameter(Mandatory = $false)]
    [string]$FileBase64 = '@@FILE_BASE64@@'
)

$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$parent = Split-Path -Parent $RemotePath
if ($parent) {
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
}
[IO.File]::WriteAllBytes($RemotePath, [Convert]::FromBase64String($FileBase64))
Write-Output "Wrote $RemotePath"
