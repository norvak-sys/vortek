# FERRUM V01 - start the local Voice Engine on Windows PowerShell.
# Uses the same local token file as start-demo.ps1 (%USERPROFILE%\.ferrum\gateway-token).
# Optional: -Mock (all providers mocked), -NoBuild, -Config <toml>, -EngineArgs "<extra args>".
param(
    [string]$Config = "",
    [string]$EngineArgs = "",
    [string]$InputDevice = "",
    [string]$OutputDevice = "",
    [switch]$Mock,
    [switch]$NoBuild,
    [switch]$ListDevices
)
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$VoiceDir = Join-Path $Root "voice-engine"
$Runtime = if ($env:FERRUM_RUNTIME_DIR) { $env:FERRUM_RUNTIME_DIR } else { Join-Path $env:USERPROFILE ".ferrum" }
$TokenFile = Join-Path $Runtime "gateway-token"
$LogDir = Join-Path $Runtime "logs"
$VoiceUrl = "http://127.0.0.1:8788"
$Voice = $null

function Fail([string]$Message, [string]$LogPath = "") {
    Write-Host ""
    Write-Host "FEHLER: $Message" -ForegroundColor Red
    if ($LogPath -and (Test-Path $LogPath)) {
        Write-Host ""
        Write-Host "--- letzte Zeilen aus $LogPath ---" -ForegroundColor DarkYellow
        Get-Content $LogPath -Tail 20
    }
    if ($Voice -and -not $Voice.HasExited) { Stop-Process -Id $Voice.Id -Force -ErrorAction SilentlyContinue }
    exit 1
}

try {
    New-Item -ItemType Directory -Force -Path $Runtime, $LogDir | Out-Null
    if (-not (Test-Path $TokenFile) -or (Get-Item $TokenFile).Length -lt 16) {
        $bytes = New-Object byte[] 32
        $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
        try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
        $token = [Convert]::ToBase64String($bytes).TrimEnd("=").Replace("+", "-").Replace("/", "_")
        Set-Content -Path $TokenFile -Value $token -NoNewline -Encoding ascii
    }
    $token = (Get-Content $TokenFile -Raw).Trim()
    if ($token.Length -lt 16) { Fail "Token-Datei ist leer oder zu kurz: $TokenFile" }

    # Same local token for Voice Engine and Gateway; never printed or stored in the repo.
    $env:FERRUM_VOICE_TOKEN = $token
    $env:FERRUM_GATEWAY_TOKEN = $token

    if (-not $env:FERRUM_VOICE_PYTHON) {
        $pyCandidates = @(
            (Join-Path $Runtime "voice-venv\Scripts\python.exe"),
            (Join-Path $env:USERPROFILE ".ferrum\voice-venv\Scripts\python.exe")
        )
        foreach ($cand in $pyCandidates) {
            if (Test-Path $cand) { $env:FERRUM_VOICE_PYTHON = $cand; break }
        }
    }
    if (-not $env:FERRUM_VOICE_PYTHON -and -not $Mock) {
        Write-Host "Hinweis: keine voice-venv gefunden. Setze FERRUM_VOICE_PYTHON auf python.exe mit sherpa-onnx und piper-tts." -ForegroundColor Yellow
    }

    if (-not $Config) { $Config = Join-Path $VoiceDir "config\voice-engine.example.toml" }
    elseif (-not [System.IO.Path]::IsPathRooted($Config)) { $Config = Join-Path $Root $Config }
    if (-not (Test-Path $Config)) { Fail "Konfiguration fehlt: $Config" }

    if (-not $Mock) {
        $modelsDir = if ($env:FERRUM_MODELS_DIR) { $env:FERRUM_MODELS_DIR } else { Join-Path $Runtime "models\v01" }
        $sttDir = Join-Path $modelsDir "stt-de"
        $ttsDir = Join-Path $modelsDir "tts-de"
        if (-not (Test-Path $sttDir) -or -not (Test-Path $ttsDir)) {
            Write-Host "Hinweis: Modelle fehlen unter $modelsDir. Einmalig holen:" -ForegroundColor Yellow
            Write-Host "  python voice-engine\scripts\fetch-models.py --dir `"$modelsDir`"" -ForegroundColor Yellow
            Write-Host "  (oder diesen Start mit -Mock ausfuehren)" -ForegroundColor Yellow
        }
    }

    if (-not (Get-Command cargo -ErrorAction SilentlyContinue) -and -not (Test-Path (Join-Path $VoiceDir "target\release\ferrum-voice.exe"))) {
        Fail "cargo fehlt. Installiere Rust von https://rustup.rs und oeffne PowerShell neu."
    }
    $exe = Join-Path $VoiceDir "target\release\ferrum-voice.exe"
    if (-not $NoBuild -or -not (Test-Path $exe)) {
        Write-Host "Baue Voice Engine (Release) ..."
        Push-Location $VoiceDir
        try {
            cargo build --release
            if ($LASTEXITCODE -ne 0) { throw "cargo build --release ist fehlgeschlagen (Exit $LASTEXITCODE)." }
        } finally { Pop-Location }
    }
    if (-not (Test-Path $exe)) { Fail "Binary fehlt: $exe" }

    if ($ListDevices) {
        & $exe --list-devices
        exit $LASTEXITCODE
    }

    # Optional: write a runtime config outside the repo with the chosen devices.
    # Worker path is made absolute so the config can live in %USERPROFILE%\.ferrum.
    if ($InputDevice -or $OutputDevice) {
        if (-not $Config) { $Config = Join-Path $VoiceDir "config\voice-engine.example.toml" }
        if (-not (Test-Path $Config)) { Fail "Konfiguration fehlt: $Config" }
        $toml = Get-Content $Config -Raw
        if ($InputDevice) {
            $esc = $InputDevice.Replace('\', '\\').Replace('"', '\"')
            $toml = [regex]::Replace($toml, '(?m)^input_device\s*=\s*".*"\s*$', "input_device = `"$esc`"")
        }
        if ($OutputDevice) {
            $esc = $OutputDevice.Replace('\', '\\').Replace('"', '\"')
            $toml = [regex]::Replace($toml, '(?m)^output_device\s*=\s*".*"\s*$', "output_device = `"$esc`"")
        }
        $workerAbs = (Join-Path $VoiceDir "sidecars\local_voice.py").Replace('\', '\\')
        $toml = $toml.Replace('worker_script = "../sidecars/local_voice.py"', "worker_script = `"$workerAbs`"")
        $Config = Join-Path $Runtime "voice-engine.local.toml"
        Set-Content -Path $Config -Value $toml -Encoding UTF8
        Write-Host "Konfiguration mit Geraetewahl geschrieben: $Config"
    }

    try {
        $busy = Get-NetTCPConnection -LocalPort 8788 -State Listen -ErrorAction SilentlyContinue
        if ($busy) { Fail "Port 8788 ist bereits belegt. Beende den laufenden Voice-Engine-Prozess und starte erneut." }
    } catch { }

    $argList = @("--config", $Config)
    if ($Mock) { $argList += "--mock" }
    if ($EngineArgs) { $argList += ($EngineArgs -split "\s+") }

    $outLog = Join-Path $LogDir "voice.out.log"
    $errLog = Join-Path $LogDir "voice.err.log"
    Write-Host "Starte Voice Engine auf $VoiceUrl ..."
    $Voice = Start-Process -FilePath $exe -ArgumentList $argList `
        -WorkingDirectory $VoiceDir -PassThru -NoNewWindow `
        -RedirectStandardOutput $outLog -RedirectStandardError $errLog

    $ready = $false
    for ($i = 0; $i -lt 200; $i++) {
        if ($Voice.HasExited) { break }
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$VoiceUrl/health" `
                -Headers @{ Authorization = "Bearer $token" } -TimeoutSec 2 | Out-Null
            $ready = $true
            break
        } catch {
            Start-Sleep -Milliseconds 150
        }
    }
    if (-not $ready) {
        Fail "Voice Engine wurde nicht bereit. Modellordner oder Python-Venv pruefen. Siehe $errLog" $errLog
    }

    Write-Host ""
    Write-Host "FERRUM Voice Engine laeuft." -ForegroundColor Green
    Write-Host "  Health:      $VoiceUrl/health"
    Write-Host "  UI:          http://127.0.0.1:3000  (start-demo.ps1 im zweiten Fenster starten)"
    Write-Host "  Konfig:      $Config"
    Write-Host "  Logs:        $outLog / $errLog"
    Write-Host "  Hinweis:     Token bleibt in $TokenFile (ausserhalb des Repos, nicht ausgeben)."
    Write-Host ""
    Write-Host "Beenden: Ctrl+C in diesem Fenster."

    while (-not $Voice.HasExited) { Start-Sleep -Milliseconds 500 }
    if ($Voice.HasExited) { throw "Voice Engine wurde beendet. Siehe Logs in $LogDir." }
} catch {
    Fail $_.Exception.Message
} finally {
    if ($Voice -and -not $Voice.HasExited) { Stop-Process -Id $Voice.Id -Force -ErrorAction SilentlyContinue }
    Write-Host ""
    Write-Host "FERRUM Voice Engine beendet."
}
