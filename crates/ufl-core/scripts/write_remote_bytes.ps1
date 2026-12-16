# Write a Base64 payload to an absolute remote path (creates parent dirs).
# Rust replaces @@REMOTE_PATH@@ and @@FILE_BASE64@@ before piping over SSH stdin.
# Keep this for small files only (YAML); large binaries should use SCP.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$RemotePath = '@@REMOTE_PATH@@'
$FileBase64 = '@@FILE_BASE64@@'
$parent = Split-Path -Parent $RemotePath
if ($parent) {
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
}
[IO.File]::WriteAllBytes($RemotePath, [Convert]::FromBase64String($FileBase64))
$len = (Get-Item -LiteralPath $RemotePath).Length
Write-Output "Wrote $RemotePath ($len bytes)"

