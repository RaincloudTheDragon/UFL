# Deploy attach-helper.ps1 bytes to the remote UnifiedWorkers root.
# Rust replaces @@ATTACH_HELPER_BASE64@@ before piping over SSH stdin.
param(
    [Parameter(Mandatory = $false)]
    [string]$AttachHelperBase64 = '@@ATTACH_HELPER_BASE64@@'
)

$ProgressPreference = 'SilentlyContinue'
$dataRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UnifiedWorkers'
New-Item -ItemType Directory -Path $dataRoot -Force | Out-Null
$attachPath = Join-Path $dataRoot 'attach-helper.ps1'
[IO.File]::WriteAllBytes($attachPath, [Convert]::FromBase64String($AttachHelperBase64))
