#requires -Version 7.0
# FERRUM E04 · CONVERGENCE – gemeinsamer Starter für Intelligenz, Stimme und Oberfläche.
# Führt Adaptive Intelligence Engine (E03A), JARVIS (E01-B/E02/E03A), Gateway/UI und
# Voice Engine V03 (sherpa-onnx STT, Piper TTS, openWakeWord-Wake-Worker, optionaler
# Voice-ID-Prototyp) in einem einzigen Kommando zusammen.
# Keine Tokens werden ausgegeben oder im Repository gespeichert.
[CmdletBinding()]
param(
    [string]$JarvisRoot = '',
    [ValidateSet('LOCAL','HYBRID','ECO','GAMING','OFFLINE')][string]$Mode='HYBRID',
    [ValidateSet('local','balanced','prefer-online')][string]$Policy='balanced',
    [string]$GpuModel = 'qwen3:8b',
    [switch]$CpuOnly,
    [ValidateRange(1024, 65535)][int]$GatewayPort = 18787,
    [ValidateRange(1024, 65535)][int]$VoicePort = 8788,
    [ValidateSet('quality','balanced','gaming','eco')][string]$PerformanceProfile = 'balanced',
    [string]$VoiceProfile = 'auto',
    [string]$InputDevice = '',
    [string]$OutputDevice = '',
    [switch]$NoPersonal,
    [switch]$NoVoice,
    [switch]$NoBrowser,
    [switch]$Build,
    [switch]$ListDevices,
    [switch]$Stop
)
$ErrorActionPreference = 'Stop'

$Root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Core = Join-Path $Root 'ferrum-core'
$VoiceDir = Join-Path $Root 'voice-engine'
$Runtime = if ($env:FERRUM_RUNTIME_DIR) { $env:FERRUM_RUNTIME_DIR } else { Join-Path $env:USERPROFILE '.ferrum' }
$LogDir = Join-Path $Runtime 'logs'
New-Item -ItemType Directory -Force -Path $Runtime, $LogDir | Out-Null
$PidFile = Join-Path $Runtime 'e05-session.json'
$LegacyPidFiles = @(
    (Join-Path $Runtime 'v03-session.json'),
    (Join-Path $Runtime 'v02-session.json'),
    (Join-Path $Runtime 'e03a-session.json')
)
$GatewayExe = Join-Path $Core 'target\brain\release\ferrum-gateway.exe'
$VoiceExe = Join-Path $VoiceDir 'target\release\ferrum-voice.exe'
$Gateway = $null
$Voice = $null
$Origin = "http://127.0.0.1:$GatewayPort"
$VoiceUrl = "http://127.0.0.1:$VoicePort"

function Fail([string]$Message, [string[]]$Logs = @()) {
    Write-Host ''
    Write-Host "FEHLER: $Message" -ForegroundColor Red
    foreach ($log in $Logs) {
        if ($log -and (Test-Path -LiteralPath $log)) {
            Write-Host ''
            Write-Host "--- letzte Zeilen aus $log ---" -ForegroundColor DarkYellow
            Get-Content -LiteralPath $log -Tail 25
        }
    }
    foreach ($proc in @($Voice, $Gateway)) {
        if ($proc -and -not $proc.HasExited) {
            try { $proc.Kill($true) } catch { }
        }
    }
    exit 1
}

function Stop-Tree($Process) {
    if ($Process -and -not $Process.HasExited) {
        try { $Process.Kill($true); $Process.WaitForExit(5000) | Out-Null } catch { }
    }
}

function Stop-SessionFile([string]$File) {
    if (-not (Test-Path -LiteralPath $File)) { return $false }
    try {
        $session = Get-Content -LiteralPath $File -Raw | ConvertFrom-Json
    } catch {
        Remove-Item -LiteralPath $File -ErrorAction SilentlyContinue
        return $false
    }
    $stoppedAny = $false
    foreach ($entry in @(
            @{ id = $session.voicePid; name = 'ferrum-voice'; ticks = $session.voiceTicks },
            @{ id = $session.gatewayPid; name = 'ferrum-gateway'; ticks = $session.ticks }
        )) {
        if (-not $entry.id) { continue }
        try {
            $proc = Get-Process -Id ([int]$entry.id) -ErrorAction Stop
            if ($proc.ProcessName -ne $entry.name) { continue }
            if ($entry.ticks -and $proc.StartTime.ToUniversalTime().Ticks -ne [long]$entry.ticks) { continue }
            $proc.Kill($true)
            $stoppedAny = $true
        } catch { }
    }
    Remove-Item -LiteralPath $File -ErrorAction SilentlyContinue
    if ($stoppedAny) { Write-Host "Sitzung aus $([System.IO.Path]::GetFileName($File)) beendet." }
    return $stoppedAny
}

function New-Secret {
    $bytes = New-Object byte[] 32
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
    [Convert]::ToHexString($bytes).ToLowerInvariant()
}

function Get-PortOwner([int]$Port) {
    try {
        $conn = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction Stop | Select-Object -First 1
        if (-not $conn) { return $null }
        $proc = Get-Process -Id $conn.OwningProcess -ErrorAction SilentlyContinue
        if ($proc) { return "PID $($proc.Id) ($($proc.ProcessName))" }
        return "PID $($conn.OwningProcess)"
    } catch { return $null }
}

function Stop-E04Listener([int]$Port, [string]$ProcessName) {
    $stopped = $false
    try {
        foreach ($conn in @(Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue)) {
            try {
                $proc = Get-Process -Id $conn.OwningProcess -ErrorAction Stop
                if ($proc.ProcessName -ne $ProcessName) { continue }
                $proc.Kill($true)
                $proc.WaitForExit(5000) | Out-Null
                $stopped = $true
            } catch { }
        }
    } catch { }
    return $stopped
}

if ($Stop) {
    $stopped = Stop-SessionFile $PidFile
    foreach ($legacy in $LegacyPidFiles) {
        if (Stop-SessionFile $legacy) { $stopped = $true }
    }
    foreach ($target in @(
            @{ port = $GatewayPort; name = 'ferrum-gateway' },
            @{ port = $VoicePort; name = 'ferrum-voice' }
        )) {
        if (Stop-E04Listener $target.port $target.name) {
            Write-Host "E04-Prozess auf Port $($target.port) beendet."
            $stopped = $true
        }
    }
    if (-not $stopped) {
        Write-Host 'Keine laufende FERRUM-Sitzung (E04/V03/V02/E03A) gefunden.'
    }
    exit 0
}

if (-not $JarvisRoot) {
    $candidates = @(
        (Join-Path $PSScriptRoot '..\..\..\Worktrees\ferrum-e05\ferrum-jarvis'),
        (Join-Path $PSScriptRoot '..\..\ferrum-jarvis'),
        (Join-Path $PSScriptRoot '..\..\..\Worktrees\ferrum-e04\ferrum-jarvis'),
        (Join-Path $PSScriptRoot '..\..\..\..\Worktrees\ferrum-e04\ferrum-jarvis'),
        (Join-Path $PSScriptRoot '..\..\..\..\ferrum-jarvis'),
        (Join-Path $PSScriptRoot '..\..\..\ferrum-jarvis')
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) { $JarvisRoot = $candidate; break }
    }
}
try {
    if (-not $JarvisRoot) { throw 'nicht gefunden' }
    $JarvisRoot = (Resolve-Path $JarvisRoot).Path
} catch { Fail "JARVIS-Projekt nicht gefunden: $JarvisRoot" }
$JarvisExe = Join-Path $JarvisRoot 'target\brain\release\ferrum-jarvis.exe'

if ($Build) {
    Write-Host 'Baue FERRUM-Komponenten (Release, offline) ...'
    $previousTarget = $env:CARGO_TARGET_DIR
    try {
        Push-Location $Core
        try {
            $env:CARGO_TARGET_DIR = Join-Path $Core 'target\brain'
            & cargo build --release --offline --locked
            if ($LASTEXITCODE) { throw "Gateway-Build fehlgeschlagen (Exit $LASTEXITCODE)." }
        } finally { Pop-Location }
        Push-Location $VoiceDir
        try {
            $env:CARGO_TARGET_DIR = $null
            & cargo build --release --offline --locked
            if ($LASTEXITCODE) { throw "Voice-Engine-Build fehlgeschlagen (Exit $LASTEXITCODE)." }
        } finally { Pop-Location }
        if (Test-Path -LiteralPath (Join-Path $JarvisRoot 'dev.cmd')) {
            Push-Location $JarvisRoot
            try {
                $env:CARGO_TARGET_DIR = Join-Path $JarvisRoot 'target\brain'
                & (Join-Path $JarvisRoot 'dev.cmd') build --release --locked --offline
                if ($LASTEXITCODE) { throw "JARVIS-Build fehlgeschlagen (Exit $LASTEXITCODE)." }
            } finally { Pop-Location }
        }
    } finally {
        $env:CARGO_TARGET_DIR = $previousTarget
    }
}

if ($ListDevices) {
    if (-not (Test-Path -LiteralPath $VoiceExe)) { Fail 'Voice-Engine-Binary fehlt. Einmalig mit -Build starten.' }
    & $VoiceExe --list-devices
    exit $LASTEXITCODE
}

if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Gateway-Binary fehlt: $GatewayExe (mit -Build starten)." }
if (-not (Test-Path -LiteralPath $JarvisExe)) { Fail "JARVIS-Binary fehlt: $JarvisExe (mit -Build starten oder -JarvisRoot setzen)." }
if (-not $NoVoice -and -not (Test-Path -LiteralPath $VoiceExe)) { Fail "Voice-Engine-Binary fehlt: $VoiceExe (mit -Build starten)." }

$Personal = -not $NoPersonal
$gatewayToken = New-Secret
$voiceToken = New-Secret
$entry = New-Secret

# --- Gateway + eingebettete UI + JARVIS-Adapter ---------------------------------
$gwOwner = Get-PortOwner $GatewayPort
if (Get-NetTCPConnection -LocalPort $GatewayPort -State Listen -ErrorAction SilentlyContinue) { Fail "Port $GatewayPort ist belegt$(if ($gwOwner) { " von $gwOwner" }). Laufende Sitzung beenden (.\scripts\start-ferrum.ps1 -Stop) oder anderen Port waehlen (-GatewayPort)." }
$voiceOwner = Get-PortOwner $VoicePort
if (-not $NoVoice -and (Get-NetTCPConnection -LocalPort $VoicePort -State Listen -ErrorAction SilentlyContinue)) { Fail "Port $VoicePort ist belegt$(if ($voiceOwner) { " von $voiceOwner" }). Laufende Voice Engine beenden (.\scripts\start-ferrum.ps1 -Stop) oder anderen Port waehlen (-VoicePort)." }

$PyVenv = Join-Path $Runtime 'voice-venv\Scripts\python.exe'
if (-not (Test-Path -LiteralPath $PyVenv)) { $PyVenv = Join-Path $env:USERPROFILE '.ferrum\voice-venv\Scripts\python.exe' }
$ModelsDir = if ($env:FERRUM_MODELS_DIR) { $env:FERRUM_MODELS_DIR } else { Join-Path $Runtime 'models\v01' }
$V03ModelsDir = Join-Path (Split-Path -Parent $ModelsDir) 'v03'
$sttDir = Join-Path $ModelsDir 'stt-de'
$ttsDir = Join-Path $ModelsDir 'tts-de'
if (-not $NoVoice) {
    if (-not (Test-Path -LiteralPath $PyVenv)) { Fail "Python-Umgebung fehlt: $PyVenv. Siehe docs/v01/WINDOWS_VALIDIERUNG.md." }
    if (-not (Test-Path -LiteralPath $sttDir) -or -not (Test-Path -LiteralPath $ttsDir)) {
        Fail "Sprachmodelle fehlen unter $ModelsDir. Laden mit: `"$PyVenv`" voice-engine\scripts\fetch-models.py --dir `"$ModelsDir`""
    }
}

$proxy = $null
$restore = @{}
foreach ($item in Get-ChildItem Env: | Where-Object Name -Match '^(FERRUM_|E02_|E03A_|E04_|E05_)') { $restore[$item.Name] = $item.Value }
try {
    $env:E05_POLICY = $Policy
    $env:E04_POLICY = $Policy
    $env:E03A_POLICY = $Policy
    $env:E02_POLICY = $Policy
    $revHead = git -C $Root rev-parse --short=10 HEAD
    $env:E05_REVISION = $revHead
    $env:E04_REVISION = $revHead
    $env:E03A_REVISION = $revHead
    $env:E02_REVISION = $revHead
    # Only reviewed, explicitly marked facts from the latest report. Never send report contents to a model.
    $env:E05_KNOWLEDGE = $null
    $env:E04_KNOWLEDGE = $null
    $env:E03A_KNOWLEDGE = $null
    $env:E02_KNOWLEDGE = $null
    $report = Join-Path $Root 'E05_COGNITIVE_EVOLUTION_REPORT.md'
    if (!(Test-Path $report)) { $report = Join-Path $Root 'E04_BERICHT.md' }
    if (!(Test-Path $report)) { $report = Join-Path $Root 'E03A_BERICHT.md' }
    if (!(Test-Path $report)) { $report = Join-Path $Root 'E02_BERICHT.md' }
    if ((Test-Path $report) -and (Test-Path (Join-Path $Root 'V02_BERICHT.md')) -and (Test-Path (Join-Path $Root 'contracts/ferrum.integration.v1.json'))) {
        $facts = @{}
        foreach ($line in Get-Content -LiteralPath $report) {
            if ($line -cmatch '^[-] [*][*](project|history|architecture|tasks|airflow|reviewed)[*][*] (.{1,350})$') {
                $facts[$Matches[1]] = $Matches[2]
            }
        }
        if ($facts.reviewed -match '^\d{4}-\d{2}-\d{2}$') {
            $age = ((Get-Date).Date - [datetime]::ParseExact($facts.reviewed, 'yyyy-MM-dd', [CultureInfo]::InvariantCulture)).Days
            $facts.stale = ($age -lt 0 -or $age -gt 30)
            $jsonFacts = ($facts | ConvertTo-Json -Compress)
            $env:E05_KNOWLEDGE = $jsonFacts
            $env:E04_KNOWLEDGE = $jsonFacts
            $env:E03A_KNOWLEDGE = $jsonFacts
            $env:E02_KNOWLEDGE = $jsonFacts
        }
    }
    $env:FERRUM_GATEWAY_BIND = '127.0.0.1'
    $env:FERRUM_GATEWAY_PORT = "$GatewayPort"
    $env:FERRUM_GATEWAY_ALLOWED_ORIGIN = $Origin
    $env:FERRUM_GATEWAY_TOKEN = $gatewayToken
    $env:FERRUM_GATEWAY_USAGE_FILE = Join-Path $Core 'target\brain\usage.json'
    $env:FERRUM_GATEWAY_AUDIT_LOG = 'target/brain/audit.jsonl'
    $env:FERRUM_BRAIN_ENTRY = $entry
    $env:FERRUM_BRAIN_LAB = '5'
    $env:FERRUM_GPU_ENABLED = if ($CpuOnly) { '0' } else { '1' }
    $env:FERRUM_GPU_MODEL = $GpuModel
    $env:FERRUM_JARVIS_BIN = $JarvisExe
    $env:FERRUM_JARVIS_ENABLED = '1'
    $env:FERRUM_JARVIS_PERSONAL = [string][int]$Personal
    $env:FERRUM_BRAIN_MEMORY_WRITE = '0'
    $env:FERRUM_JARVIS_ALLOW_FCC = '0'
    $env:FERRUM_VOICE_URL = $VoiceUrl
    $env:FERRUM_VOICE_TOKEN = $voiceToken

    $gwOut = Join-Path $LogDir 'e05-gateway.out.log'
    $gwErr = Join-Path $LogDir 'e05-gateway.err.log'
    Write-Host "Starte Gateway mit JARVIS-Adapter auf $Origin ..."
    $gatewayConfigPath = Join-Path $Core 'config\ferrum-gateway.example.toml'
    $Gateway = Start-Process -FilePath $GatewayExe -ArgumentList @('--config', $gatewayConfigPath) `
        -WorkingDirectory $Core -PassThru -WindowStyle Hidden -RedirectStandardOutput $gwOut -RedirectStandardError $gwErr

    $ready = $false
    $headers = @{ Authorization = "Bearer $gatewayToken" }
    for ($i = 0; $i -lt 80; $i++) {
        if ($Gateway.HasExited) { break }
        try {
            Invoke-RestMethod -Uri "$Origin/health" -Headers $headers -TimeoutSec 2 -NoProxy | Out-Null
            $ready = $true
            break
        } catch { Start-Sleep -Milliseconds 150 }
    }
    if (-not $ready) { Fail "Gateway wurde nicht bereit. Siehe $gwErr" @($gwErr) }

    $modeResult = Invoke-RestMethod -Uri "$Origin/v1/jarvis/mode" -Method Post -Headers $headers -ContentType 'application/json' -Body (@{mode=$Mode}|ConvertTo-Json -Compress) -TimeoutSec 20 -NoProxy
    if ($modeResult.data.fields.mode -ne $Mode) { Fail 'JARVIS antwortet nicht im gewaehlten Modus.' }
    if ($Personal -and -not $modeResult.data.fields.personalReady) {
        Write-Host 'Hinweis: Persoenliches Gedaechtnis ist nicht verfuegbar (JARVIS meldet personalReady=false).' -ForegroundColor Yellow
    }

    # --- Voice Engine ----------------------------------------------------------------
    $wakeMode = 'STT-Fallback'
    $voiceIdMode = 'nicht verfuegbar'
    $status = $null
    $health = $null
    $inName = 'Standard'
    $outName = 'Standard'
    if (-not $NoVoice) {
        $workerScript = (Join-Path $VoiceDir 'sidecars\local_voice.py').Replace('\', '\\').Replace('"', '\"')
        $wakeWorkerScript = (Join-Path $VoiceDir 'sidecars\wake_worker.py').Replace('\', '\\').Replace('"', '\"')
        $baseCfg = Get-Content -LiteralPath (Join-Path $VoiceDir 'config\voice-engine.example.toml') -Raw
        $voiceCfg = $baseCfg
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^bind\s*=\s*".*"\s*$', "bind = `"127.0.0.1:$VoicePort`"")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^allowed_origins\s*=\s*\[.*\]\s*$', "allowed_origins = [`"$Origin`"]")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^gateway_url\s*=\s*".*"\s*$', "gateway_url = `"$Origin`"")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^timeout_ms\s*=\s*\d+\s*$', 'timeout_ms = 90000')
        $voiceCfg = $voiceCfg.Replace('worker_script = "../sidecars/local_voice.py"', "worker_script = `"$workerScript`"")
        $voiceCfg = $voiceCfg.Replace('worker_script = "../sidecars/wake_worker.py"', "worker_script = `"$wakeWorkerScript`"")
        $qwenWorkerScript = (Join-Path $VoiceDir 'sidecars\qwen_tts_worker.py').Replace('\', '\\').Replace('"', '\"')
        $voiceCfg = $voiceCfg.Replace('qwen_script = "../sidecars/qwen_tts_worker.py"', "qwen_script = `"$qwenWorkerScript`"")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^voice_profile\s*=\s*".*"\s*$', "voice_profile = `"$VoiceProfile`"")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^profile\s*=\s*".*"\s*$', "profile = `"$PerformanceProfile`"")
        if ($InputDevice) {
            $esc = $InputDevice.Replace('\', '\\').Replace('"', '\"')
            $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^input_device\s*=\s*".*"\s*$', "input_device = `"$esc`"")
        }
        if ($OutputDevice) {
            $esc = $OutputDevice.Replace('\', '\\').Replace('"', '\"')
            $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^output_device\s*=\s*".*"\s*$', "output_device = `"$esc`"")
        }
        $voiceConfigPath = Join-Path $Runtime 'voice-engine.e05.toml'
        [System.IO.File]::WriteAllText($voiceConfigPath, $voiceCfg, [System.Text.UTF8Encoding]::new($false))

        $wakeModel = Join-Path $V03ModelsDir 'wake\hey_jarvis_v0.1.onnx'
        if (-not (Test-Path -LiteralPath $wakeModel)) {
            Write-Host "Hinweis: Wake-Word-Modelle fehlen unter $V03ModelsDir\wake (Laden: `"$PyVenv`" voice-engine\scripts\fetch-models.py --manifest voice-engine\models\manifest-v03.json). Hybrid faellt auf das STT-Gate zurueck." -ForegroundColor Yellow
        }
        $voiceIdModel = Join-Path $V03ModelsDir 'voiceid\3dspeaker_speech_eres2net_sv_en_voxceleb_16k.onnx'
        if (-not (Test-Path -LiteralPath $voiceIdModel)) {
            Write-Host "Hinweis: Voice-ID-Modell fehlt unter $V03ModelsDir\voiceid; Voice-ID bleibt deaktiviert." -ForegroundColor Yellow
        }

        $env:FERRUM_VOICE_PYTHON = $PyVenv
        $env:FERRUM_MODELS_DIR = $ModelsDir
        $QwenVenv = Join-Path $env:USERPROFILE '.ferrum\voice-venv-v04\Scripts\python.exe'
        if (Test-Path -LiteralPath $QwenVenv) { $env:FERRUM_QWEN_PYTHON = $QwenVenv }
        $env:FERRUM_GATEWAY_TOKEN = $gatewayToken
        $env:FERRUM_VOICE_TOKEN = $voiceToken

        $vOut = Join-Path $LogDir 'e05-voice.out.log'
        $vErr = Join-Path $LogDir 'e05-voice.err.log'
        Write-Host "Starte Voice Engine (STT sherpa-onnx, TTS Piper, Wake openWakeWord, Brain JARVIS) auf $VoiceUrl ..."
        # Rust writes JSON Lines as UTF-8. Scope the encoding to this child and its Python sidecar.
        $Voice = Start-Process -FilePath $VoiceExe -Environment @{PYTHONUTF8='1';PYTHONIOENCODING='utf-8'} -ArgumentList @('--config', $voiceConfigPath) `
            -WorkingDirectory $VoiceDir -PassThru -WindowStyle Hidden -RedirectStandardOutput $vOut -RedirectStandardError $vErr

        $voiceReady = $false
        $vHeaders = @{ Authorization = "Bearer $voiceToken" }
        for ($i = 0; $i -lt 240; $i++) {
            if ($Voice.HasExited) { break }
            try {
                $health = Invoke-RestMethod -Uri "$VoiceUrl/health" -Headers $vHeaders -TimeoutSec 2 -NoProxy
                if ($health.ok -and $health.service -eq 'ferrum-voice') { $voiceReady = $true; break }
            } catch { Start-Sleep -Milliseconds 150 }
        }
        if (-not $voiceReady) { Fail "Voice Engine wurde nicht bereit. Mikrofon-/Lautsprechergeraete und Logs pruefen." @($vErr, $gwErr) }
        if ($health.providers.brain.mock -or $health.providers.brain.provider -ne 'ferrum-jarvis') {
            Fail "Voice Engine nutzt nicht den echten JARVIS-Brain (Provider: $($health.providers.brain.provider), mock=$($health.providers.brain.mock))." @($vErr)
        }
        if ($health.providers.stt.mock -or $health.providers.tts.mock) {
            Fail 'Voice Engine meldet MOCK-Provider fuer STT/TTS. Bitte Konfiguration und Logs pruefen.' @($vErr)
        }
        $status = Invoke-RestMethod -Uri "$VoiceUrl/v1/voice/status" -Headers $vHeaders -TimeoutSec 5 -NoProxy
        $devicesText = Invoke-RestMethod -Uri "$VoiceUrl/v1/voice/devices" -Headers $vHeaders -TimeoutSec 5 -NoProxy
        $inName = if ($status.input.device) { $status.input.device } else { 'Standard' }
        $outName = if ($status.output.device) { $status.output.device } else { 'Standard' }
        if ($status.wake) {
            $wakePhrase = 'hey jarvis'
            if ($status.settings -and $status.settings.wake_phrases -and $status.settings.wake_phrases.Count -gt 0) { $wakePhrase = $status.settings.wake_phrases[0] }
            $wakeThreshold = '{0:N2}' -f [double]$status.wake.threshold
            if ($status.wake.available) {
                $wakeMode = "aktiv ($($status.wake.active), Schwellwert $wakeThreshold, '$wakePhrase')"
            } else {
                $wakeMode = "STT-Gate (openWakeWord nicht verfuegbar, Schwelle $wakeThreshold)"
            }
        }
        if ($status.voice_id) {
            $enrolledText = if ($status.voice_id.enrolled) { 'eingerichtet' } else { 'nicht eingerichtet' }
            $enabledText = if ($status.voice_id.enabled) { 'aktiv' } else { 'aus' }
            if ($status.voice_id.available) {
                $voiceIdMode = "verfuegbar, $enrolledText, $enabledText"
            } else {
                $voiceIdMode = 'Modell fehlt'
            }
        }
    }

    $session = @{
        version = 'e05'
        gatewayPid = $Gateway.Id
        ticks = $Gateway.StartTime.ToUniversalTime().Ticks
        voicePid = if ($Voice) { $Voice.Id } else { $null }
        voiceTicks = if ($Voice) { $Voice.StartTime.ToUniversalTime().Ticks } else { $null }
        origin = $Origin
        voiceUrl = $VoiceUrl
        mode = $Mode
        policy = $Policy
        gpuModel = if ($CpuOnly) { 'cpu' } else { $GpuModel }
        fcc = $false
        startedAt = (Get-Date).ToString('o')
    }
    [System.IO.File]::WriteAllText($PidFile, ($session | ConvertTo-Json), [System.Text.UTF8Encoding]::new($false))

    $url = "$Origin/"
    if (-not $NoBrowser) { Start-Process $url }
    $voicePidText = if ($Voice) { " · Voice PID $($Voice.Id)" } else { '' }

    Write-Host ''
    Write-Host "FERRUM E05 · COGNITIVE EVOLUTION · $Mode · $Policy laeuft." -ForegroundColor Green
    Write-Host "  Oberflaeche:   $url"
    Write-Host "  Betrieb:      Live-Konfiguration ueber /ui-config.js (Entry bleibt intern)"
    Write-Host "  Prozesse:     Gateway PID $($Gateway.Id)$voicePidText"
    Write-Host "  Voice Engine: $VoiceUrl (lokal, Bearer-Token nur im Speicher)"
    if (-not $NoVoice) {
        Write-Host "  Audio:        Eingang '$inName' · Ausgang '$outName'"
        Write-Host "  Provider:     STT $($health.providers.stt.provider) · TTS $($health.providers.tts.provider) · Brain $($health.providers.brain.provider)"
        Write-Host "  Freihaendig:  $(if ($status.hands_free) { 'an' } else { 'aus' }) · Wake Word: $(if ($status.wake_word) { 'an' } else { 'aus' }) · $wakeMode"
        Write-Host "  Gespraechsfenster: $([math]::Round($status.followup_ms / 1000, 1)) s · Echo-Modus: $($status.echo.mode) (Guard $($status.echo.guard_db) dBFS)"
        if ($status.performance) {
            $resolvedLabel = if ($status.performance.resolvedVoice -and $status.performance.resolvedVoice.label) { $status.performance.resolvedVoice.label } else { $status.performance.voiceProfile }
            Write-Host "  Stimme:       $resolvedLabel · Performance-Profil $($status.performance.profile) (erlaubt: $($status.performance.allowedEngines -join ', ')) · VRAM-Schutz ab $($status.performance.minFreeVramMb) MB frei"
        }
        Write-Host "  Voice-ID:     $voiceIdMode (Prototyp, optional in den Einstellungen)"
        Write-Host '  Aktivieren:   "Hey Jarvis" sagen und warten, oder unten "PTT halten" druecken.'
        Write-Host '  Unterbrechen: "Stopp." / "Warte mal." waehrend der Antwort; Mute-Knopf schaltet das Mikrofon komplett stumm.'
        Write-Host '  Einstellungen: Knopf "Einstellungen" oben rechts (Sprache, Geraete, Wake, Voice-ID, Renderprofil).'
        Write-Host '  Renderprofil: oben rechts "Profil" (Standard: Performance 60 FPS, unabhaengig vom Fensterfokus).'
    }
    Write-Host "  Gedaechtnis:  $(if ($Personal) { 'persoenliches Gedaechtnis lesen aktiv' } else { 'aus' }) · keine Schreibbefehle"
    Write-Host "  JARVIS:       $JarvisExe (E05 Cognitive Evolution · GPU=$(if ($CpuOnly) { 'CPU-Fallback' } else { $GpuModel }))"
    Write-Host "  Logs:         $LogDir"
    Write-Host ''
    Write-Host 'Beenden: Strg+C in diesem Fenster (oder in anderem Fenster: .\scripts\start-ferrum.ps1 -Stop).'
    Write-Host ''

    while (-not $Gateway.HasExited -and (-not $Voice -or -not $Voice.HasExited)) {
        Start-Sleep -Milliseconds 500
    }
    if ($Gateway.HasExited) { throw "Gateway wurde beendet. Siehe $gwErr" }
    if ($Voice -and $Voice.HasExited) { throw "Voice Engine wurde beendet. Siehe $vErr" }
} finally {
    Stop-Tree $Voice
    Stop-Tree $Gateway
    if ($proxy) {
        if (!$proxy.HasExited) { $proxy.StandardInput.Close(); if (!$proxy.WaitForExit(7000)) { Stop-Tree $proxy } }
        $proxy.Dispose()
    }
    if ($Gateway -and (Test-Path -LiteralPath $PidFile) -and (Get-Content -LiteralPath $PidFile -Raw | ConvertFrom-Json).gatewayPid -eq $Gateway.Id) {
        Remove-Item -LiteralPath $PidFile -ErrorAction SilentlyContinue
    }
    foreach ($item in Get-ChildItem Env: | Where-Object Name -Match '^(FERRUM_|E02_|E03A_|E04_|E05_)') {
        if (!$restore.ContainsKey($item.Name)) { [Environment]::SetEnvironmentVariable($item.Name, $null, 'Process') }
    }
    foreach ($key in $restore.Keys) { [Environment]::SetEnvironmentVariable($key, $restore[$key], 'Process') }
}
