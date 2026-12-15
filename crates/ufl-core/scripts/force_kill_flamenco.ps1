# Force-stop Flamenco worker processes by image name (revive path).
# Rust replaces @@EXE_BASE_NAME@@ (no extension) before piping over SSH stdin.
param(
    [Parameter(Mandatory = $false)]
    [string]$ExeBaseName = '@@EXE_BASE_NAME@@'
)

$ProgressPreference = 'SilentlyContinue'
$names = @($ExeBaseName)
if ($ExeBaseName -notlike '*.exe') {
    $names += ($ExeBaseName + '.exe')
}
foreach ($n in $names) {
    Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($n)) -ErrorAction SilentlyContinue |
        Stop-Process -Force -ErrorAction SilentlyContinue
}
Write-Output "Force-kill attempted for $ExeBaseName"
