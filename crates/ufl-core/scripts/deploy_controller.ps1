# Deploy controller.ps1 bytes to the remote UnifiedWorkers root.
# Rust replaces @@CONTROLLER_BASE64@@ before piping over SSH stdin.
param(
    [Parameter(Mandatory = $false)]
    [string]$ControllerBase64 = '@@CONTROLLER_BASE64@@'
)

$ProgressPreference = 'SilentlyContinue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
New-Item -ItemType Directory -Path $dataRoot -Force | Out-Null
$controllerPath = Join-Path $dataRoot 'controller.ps1'
[IO.File]::WriteAllBytes($controllerPath, [Convert]::FromBase64String($ControllerBase64))
