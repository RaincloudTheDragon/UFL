# SheepIt worker Start payload: ensure JAR, then run java client under ssh -tt.
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'

# Write startup message to stderr so a future controller can capture it
[Console]::Error.WriteLine('[SHEEPIT] Payload script starting...')
Write-Output 'UFL_PAYLOAD_READY'

try {
    $appData = [Environment]::GetFolderPath('ApplicationData')
    $sheepDir = Join-Path $appData 'sheepit'
    if (-not (Test-Path $sheepDir)) {
        New-Item -Path $sheepDir -ItemType Directory -Force | Out-Null
    }

    $jarPath = Join-Path $sheepDir 'sheepit-client.jar'
    $urls = @@JAR_URLS@@
    $headers = @{ 'User-Agent' = 'Mozilla/5.0' }

    if (Test-Path $jarPath) {
        Write-Host "SheepIt client already present at $jarPath. Skipping download." -ForegroundColor Green
    }
    else {
        $downloaded = $false

        foreach ($url in $urls) {
            Write-Host "Downloading SheepIt client from $url..." -ForegroundColor Cyan
            try {
                Invoke-WebRequest -Uri $url -OutFile $jarPath -UseBasicParsing -Headers $headers
                $downloaded = $true
                Write-Host "Download complete." -ForegroundColor Green
                break
            }
            catch {
                Write-Host ("Download failed from {0}: {1}" -f $url, $_.Exception.Message) -ForegroundColor Yellow
            }
        }

        if (-not $downloaded) {
            throw 'Unable to download SheepIt client from any known URL.'
        }
    }

    [Console]::Error.WriteLine('[SHEEPIT] Starting Java with SheepIt client...')
    Set-Location $sheepDir

    $javaArgs = @('-XX:+IgnoreUnrecognizedVMOptions', '-jar', $jarPath,
                   '-ui', 'text', '--log-stdout', '--verbose',
                   '-gpu', '@@GPU@@', '-login', '@@LOGIN@@', '-password', '@@PASSWORD@@')

    try {
        & java @javaArgs
    }
    catch {
        Write-Host ('Java execution error: {0}' -f $_.Exception.Message) -ForegroundColor Red
        Write-Host "If the error persists, try reinstalling Java (Temurin 21 recommended)." -ForegroundColor Yellow
        [Console]::Error.WriteLine("Java execution error: $($_.Exception.Message)")
        throw
    }
}
catch {
    $errorMsg = ('Error: {0}' -f $_.Exception.Message)
    $stackMsg = ('Stack trace: {0}' -f $_.ScriptStackTrace)
    Write-Host $errorMsg -ForegroundColor Red
    Write-Host $stackMsg -ForegroundColor DarkRed
    [Console]::Error.WriteLine($errorMsg)
    [Console]::Error.WriteLine($stackMsg)
    exit 1
}
