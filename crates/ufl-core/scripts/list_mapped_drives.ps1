# Control-PC: list mapped letter drives as JSON array (DeviceID + ProviderName).
$ProgressPreference='SilentlyContinue'; $ErrorActionPreference='Stop'; $m=@(Get-CimInstance Win32_MappedLogicalDisk | Where-Object { $_.ProviderName }); ConvertTo-Json -Compress -InputObject @($m | Select-Object DeviceID, ProviderName)
