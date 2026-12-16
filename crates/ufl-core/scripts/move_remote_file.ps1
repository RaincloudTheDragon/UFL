# Move/overwrite a remote file into place (creates parent dirs).
# Rust replaces @@SRC@@ and @@DST@@ before piping over SSH stdin.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$Src = '@@SRC@@'
$Dst = '@@DST@@'
if (-not (Test-Path -LiteralPath $Src)) {
    throw "Source missing: $Src"
}
$parent = Split-Path -Parent $Dst
if ($parent) {
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
}
Move-Item -LiteralPath $Src -Destination $Dst -Force
$len = (Get-Item -LiteralPath $Dst).Length
Write-Output "Moved $Src -> $Dst ($len bytes)"
