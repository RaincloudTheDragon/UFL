//! SheepIt worker payload generation (local only; SSH deploy comes later).
//!
//! Builds a Windows PowerShell script that ensures the SheepIt JAR is present,
//! then runs `java -jar` with text UI and configured login/GPU.

use crate::prefs::{GlobalSettings, SheepItConfig, WorkerConfig};

/// Why a SheepIt payload cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SheepItError {
    NotConfigured,
    MissingWorkerName,
    NoJarUrls,
}

impl std::fmt::Display for SheepItError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => write!(f, "worker has no SheepIt configuration"),
            Self::MissingWorkerName => write!(f, "worker name is empty"),
            Self::NoJarUrls => write!(f, "global sheepitJarUrls is empty"),
        }
    }
}

impl std::error::Error for SheepItError {}

/// Resolved SheepIt settings used for payload generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheepItResolved {
    pub username: String,
    pub render_key: String,
    pub gpu: String,
    pub jar_urls: Vec<String>,
}

impl SheepItResolved {
    /// Resolve credentials/GPU/URLs from prefs; errors if SheepIt block is missing.
    pub fn from_prefs(
        worker: &WorkerConfig,
        global: &GlobalSettings,
    ) -> Result<Self, SheepItError> {
        let Some(sheepit) = worker.worker_types.sheepit.as_ref() else {
            return Err(SheepItError::NotConfigured);
        };
        if worker.name.trim().is_empty() {
            return Err(SheepItError::MissingWorkerName);
        }
        let jar_urls: Vec<String> = global
            .sheepit_jar_urls
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if jar_urls.is_empty() {
            return Err(SheepItError::NoJarUrls);
        }
        Ok(Self {
            username: global.sheep_it_username.clone(),
            render_key: global.sheep_it_render_key.clone(),
            gpu: sheepit.gpu.trim().to_string(),
            jar_urls,
        })
    }
}

/// Escape a value for embedding inside a PowerShell single-quoted string.
fn ps_single_quoted(value: &str) -> String {
    let escaped = value.replace('\'', "''");
    format!("'{escaped}'")
}

fn ps_string_array(items: &[String]) -> String {
    if items.is_empty() {
        return "@()".to_string();
    }
    let inner = items
        .iter()
        .map(|s| ps_single_quoted(s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("@({inner})")
}

/// Build the remote PowerShell payload for a SheepIt worker (no network I/O).
pub fn build_payload(
    worker: &WorkerConfig,
    global: &GlobalSettings,
) -> Result<String, SheepItError> {
    let resolved = SheepItResolved::from_prefs(worker, global)?;
    Ok(render_payload(&resolved))
}

fn render_payload(resolved: &SheepItResolved) -> String {
    let urls = ps_string_array(&resolved.jar_urls);
    // Avalonia embedded login/password/gpu inside single-quoted PS fragments via '' escape only.
    let safe_user = resolved.username.replace('\'', "''");
    let safe_key = resolved.render_key.replace('\'', "''");
    let safe_gpu = resolved.gpu.replace('\'', "''");

    format!(
        r#"
$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = 'Stop'

# Write startup message to stderr so a future controller can capture it
[Console]::Error.WriteLine('[SHEEPIT] Payload script starting...')

try {{
    $appData = [Environment]::GetFolderPath('ApplicationData')
    $sheepDir = Join-Path $appData 'sheepit'
    if (-not (Test-Path $sheepDir)) {{
        New-Item -Path $sheepDir -ItemType Directory -Force | Out-Null
    }}

    $jarPath = Join-Path $sheepDir 'sheepit-client.jar'
    $urls = {urls}
    $headers = @{{ 'User-Agent' = 'Mozilla/5.0' }}

    if (Test-Path $jarPath) {{
        Write-Host "SheepIt client already present at $jarPath. Skipping download." -ForegroundColor Green
    }}
    else {{
        $downloaded = $false

        foreach ($url in $urls) {{
            Write-Host "Downloading SheepIt client from $url..." -ForegroundColor Cyan
            try {{
                Invoke-WebRequest -Uri $url -OutFile $jarPath -UseBasicParsing -Headers $headers
                $downloaded = $true
                Write-Host "Download complete." -ForegroundColor Green
                break
            }}
            catch {{
                Write-Host ("Download failed from {{0}}: {{1}}" -f $url, $_.Exception.Message) -ForegroundColor Yellow
            }}
        }}

        if (-not $downloaded) {{
            throw 'Unable to download SheepIt client from any known URL.'
        }}
    }}

    [Console]::Error.WriteLine('[SHEEPIT] Starting Java with SheepIt client...')
    Set-Location $sheepDir

    $javaArgs = @('-XX:+IgnoreUnrecognizedVMOptions', '-jar', $jarPath,
                   '-ui', 'text', '--log-stdout', '--verbose',
                   '-gpu', '{safe_gpu}', '-login', '{safe_user}', '-password', '{safe_key}')

    try {{
        & java @javaArgs
    }}
    catch {{
        Write-Host ('Java execution error: {{0}}' -f $_.Exception.Message) -ForegroundColor Red
        Write-Host "If the error persists, try reinstalling Java (Temurin 21 recommended)." -ForegroundColor Yellow
        [Console]::Error.WriteLine("Java execution error: $($_.Exception.Message)")
        throw
    }}
}}
catch {{
    $errorMsg = ('Error: {{0}}' -f $_.Exception.Message)
    $stackMsg = ('Stack trace: {{0}}' -f $_.ScriptStackTrace)
    Write-Host $errorMsg -ForegroundColor Red
    Write-Host $stackMsg -ForegroundColor DarkRed
    [Console]::Error.WriteLine($errorMsg)
    [Console]::Error.WriteLine($stackMsg)
    exit 1
}}
"#
    )
}

/// True when the worker has a SheepIt type block.
pub fn is_sheepit_worker(worker: &WorkerConfig) -> bool {
    worker.worker_types.sheepit.is_some()
}

/// Workers that include SheepIt configuration.
pub fn sheepit_workers(workers: &[WorkerConfig]) -> Vec<&WorkerConfig> {
    workers.iter().filter(|w| is_sheepit_worker(w)).collect()
}

/// Attach an empty SheepIt block (GPU left for the user).
pub fn ensure_sheepit(worker: &mut WorkerConfig) -> &mut SheepItConfig {
    if worker.worker_types.sheepit.is_none() {
        worker.worker_types.sheepit = Some(SheepItConfig::default());
    }
    worker
        .worker_types
        .sheepit
        .as_mut()
        .expect("sheepit just inserted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::{SshConfig, WorkerTypeConfig};

    fn sample_worker() -> WorkerConfig {
        WorkerConfig {
            id: 1,
            name: "box-a".into(),
            enabled: true,
            ssh: SshConfig::default(),
            worker_types: WorkerTypeConfig {
                sheepit: Some(SheepItConfig {
                    gpu: "CPU".into(),
                }),
                flamenco: None,
            },
        }
    }

    fn sample_global() -> GlobalSettings {
        GlobalSettings {
            sheep_it_username: "user".into(),
            sheep_it_render_key: "key'quote".into(),
            ..GlobalSettings::default()
        }
    }

    #[test]
    fn payload_includes_login_gpu_and_urls() {
        let script = build_payload(&sample_worker(), &sample_global()).expect("payload");
        assert!(script.contains("[SHEEPIT] Payload script starting"));
        assert!(script.contains("-gpu', 'CPU'"));
        assert!(script.contains("-login', 'user'"));
        assert!(script.contains("key''quote"));
        assert!(script.contains("sheepit-renderfarm.com"));
    }

    #[test]
    fn not_sheepit_errors() {
        let mut worker = sample_worker();
        worker.worker_types.sheepit = None;
        assert_eq!(
            build_payload(&worker, &sample_global()),
            Err(SheepItError::NotConfigured)
        );
    }

    #[test]
    fn empty_jar_urls_error() {
        let mut global = sample_global();
        global.sheepit_jar_urls.clear();
        assert_eq!(
            build_payload(&sample_worker(), &global),
            Err(SheepItError::NoJarUrls)
        );
    }
}
