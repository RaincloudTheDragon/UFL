# Print remote file length, or MISSING if absent.
# Rust replaces @@REMOTE_PATH@@ before piping over SSH stdin.
$ProgressPreference = 'SilentlyContinue'
$RemotePath = '@@REMOTE_PATH@@'
if (Test-Path -LiteralPath $RemotePath) {
    Write-Output ((Get-Item -LiteralPath $RemotePath).Length)
} else {
    Write-Output 'MISSING'
}
