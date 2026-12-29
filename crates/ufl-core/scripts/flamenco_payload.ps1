# Flamenco worker Start payload: map drives, then run flamenco-worker under ssh -t.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

# Log under LocalApplicationData\UFL\logs (session scripts live in /tmp; Parent of $PSScriptRoot is empty on Linux and Join-Path throws under ErrorAction Stop).
$uflLogDir = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'UFL\logs'
try { New-Item -ItemType Directory -Path $uflLogDir -Force | Out-Null } catch {}
$uflLog = Join-Path $uflLogDir 'worker.log'
function Write-UflLog([string]$Message) {
    $line = '[FLAMENCO {0}] {1}' -f (Get-Date).ToUniversalTime().ToString('u'), $Message
    try {
        $fs = [IO.FileStream]::new($uflLog, [IO.FileMode]::Append, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite)
        $sw = [IO.StreamWriter]::new($fs, [Text.UTF8Encoding]::new($false))
        $sw.WriteLine($line)
        $sw.Dispose()
    } catch {}
    Write-Host $line
}

Write-UflLog 'Payload script starting...'
Write-Output 'UFL_PAYLOAD_READY'
try {
    $driveMaps = @@DRIVE_MAPS@@
    $shareUser = @@SHARE_USER@@
    $sharePass = @@SHARE_PASS@@
    # Empty maps: leave the interactive session's letter drives alone (Flamenco jobs need them).
    if ($driveMaps.Count -eq 0) {
        Write-UflLog 'Leaving existing network drive maps intact (no global drive maps configured).'
    } else {
        # Soft-fail + 5s cap: bad creds otherwise block ~15s+ each and Start feels hung.
        function Invoke-NetUseTimed([string]$ArgsLine, [int]$TimeoutMs = 5000) {
            $outFile = Join-Path $env:TEMP ('ufl-netuse-' + [guid]::NewGuid().ToString() + '.txt')
            $errFile = Join-Path $env:TEMP ('ufl-netuse-err-' + [guid]::NewGuid().ToString() + '.txt')
            $p = Start-Process -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList @('/c', $ArgsLine) -NoNewWindow -PassThru -RedirectStandardOutput $outFile -RedirectStandardError $errFile
            if (-not $p.WaitForExit($TimeoutMs)) {
                try { $p.Kill() } catch {}
                Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
                return [pscustomobject]@{ Code = 1460; Output = 'net use timed out' }
            }
            $text = ((Get-Content -LiteralPath $outFile -Raw -EA SilentlyContinue) + (Get-Content -LiteralPath $errFile -Raw -EA SilentlyContinue)).Trim()
            Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
            return [pscustomobject]@{ Code = [int]$p.ExitCode; Output = $text }
        }
        Write-UflLog ('Applying {0} global drive map(s)...' -f $driveMaps.Count)
        foreach ($map in $driveMaps) {
            $drive = [string]$map.Drive
            $unc = [string]$map.Unc
            # Never delete-then-remap when the letter already works; that causes 1219 and can leave the letter dead.
            if (Test-Path -LiteralPath "$drive\") {
                Write-UflLog ("Drive $drive already available; leaving interactive/session map as-is.")
                continue
            }
            Write-UflLog ("Mapping $drive -> $unc")
            # Empty per-map User/Pass reuse the global share credentials.
            $mapUser = if ([string]::IsNullOrWhiteSpace([string]$map.User)) { $shareUser } else { [string]$map.User }
            $mapPass = if ([string]::IsNullOrWhiteSpace([string]$map.Pass)) { $sharePass } else { [string]$map.Pass }
            if ([string]::IsNullOrWhiteSpace($mapUser)) {
                $mapResult = Invoke-NetUseTimed ("net use `"$drive`" `"$unc`" /persistent:no")
            } else {
                $mapResult = Invoke-NetUseTimed ("net use `"$drive`" `"$unc`" /persistent:no /user:`"$mapUser`" `"$mapPass`"")
                # 1219 = same server already connected under another user; retry with session creds.
                if ($mapResult.Code -ne 0 -and ("$($mapResult.Output)" -match '1219')) {
                    Write-UflLog ("net use /user hit 1219 for $drive; retrying without explicit credentials.")
                    $mapResult = Invoke-NetUseTimed ("net use `"$drive`" `"$unc`" /persistent:no")
                }
            }
            if ($mapResult.Code -ne 0) {
                if (Test-Path -LiteralPath "$drive\") {
                    Write-UflLog ("Warn: net use failed for $drive ($($mapResult.Code)); letter still reachable, continuing. $($mapResult.Output)")
                } else {
                    Write-UflLog ("Warn: net use failed for $drive ($($mapResult.Code)); continuing without it. $($mapResult.Output)")
                }
                continue
            }
            Write-UflLog ("Mapped $drive -> $unc")
        }
    }

    $workerPath = @@WORKER_PATH_EXPR@@
    New-Item -ItemType Directory -Path $workerPath -Force | Out-Null
    Set-Location $workerPath
    $exePath = Join-Path $workerPath @@WORKER_EXE_LITERAL@@
    if (-not (Test-Path -LiteralPath $exePath)) {
        Write-UflLog ("Error: @@WORKER_EXE@@ not found in $workerPath")
        exit 1
    }
    # SCP deploy often leaves 0644; Linux Start-Process then fails with Permission denied.
    if ($IsLinux -or $IsMacOS) {
        & chmod +x -- $exePath 2>$null
    }
    Write-UflLog ("Starting @@WORKER_EXE@@ in $workerPath")
    # Start-Process -NoNewWindow -Wait: stable under ssh -t (plain `&` exited immediately on some hosts).
    # Orphans on hard ssh kill are handled by Stop: remote taskkill + cred sign-off before local ssh teardown.
    $workerProcess = Start-Process -FilePath $exePath -WorkingDirectory $workerPath -NoNewWindow -PassThru -Wait
    $exitCode = $workerProcess.ExitCode
    Write-UflLog ("Flamenco worker exited with code $exitCode")
    exit $exitCode
}
catch {
    Write-UflLog ('Error: {0}' -f $_.Exception.Message)
    Write-UflLog ('Stack: {0}' -f $_.ScriptStackTrace)
    exit 1
}
