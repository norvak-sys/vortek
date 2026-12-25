<#
.SYNOPSIS
    OPERATION EVOLUTION – E06A Unified Platform Foundation Starter (Windows PowerShell 5.1 & 7+).

.DESCRIPTION
    Startet, prueft, stoppt oder startet neu eine vollstaendig isolierte E06A-Entwicklungsinstanz:
      - Platform Runtime & Resource Coordinator + Multi-Device Client (Default: 127.0.0.1:19890)
      - Isoliertes E05/E06A Gateway + JARVIS Cognitive Brain (Default: 127.0.0.1:19887)
      - Optionale Voice Engine Bridge (Default: 127.0.0.1:9888, deaktivierbar via -NoVoice)

    Sicherheit & Isolation:
      - Speichert PIDs & StartTime-Ticks in %USERPROFILE%\.ferrum\e06a-session.json.
      - -Stop beendet ausschliesslich die eigene E06A-Sitzung; V05A (8790), Ferrum Core, Ollama
        und E04 bleiben unberuehrt.
      - Uebergibt Tokens ausschliesslich per Prozess-Umgebungsvariablen (nie auf der Kommandozeile,
        nie im Terminal-Log, nie im Git-Repository).
#>
[CmdletBinding()]
param(
    [string]$JarvisRoot = '',
    [ValidateSet('LOCAL','HYBRID','ECO','GAMING','OFFLINE')][string]$Mode = 'HYBRID',
    [ValidateSet('local','balanced','prefer-online')][string]$Policy = 'balanced',
    [string]$GpuModel = 'qwen3:8b',
    [switch]$CpuOnly,
    [ValidateRange(1024, 65535)][int]$GatewayPort = 19987,
    [ValidateRange(1024, 65535)][int]$VoicePort = 9988,
    [ValidateRange(1024, 65535)][int]$PlatformPort = 19890,
    [ValidateSet('2','3','4','5')][string]$BrainLabId = '4',
    [switch]$NoPersonal,
    [switch]$NoVoice,
    [switch]$NoGateway,
    [switch]$NoBrowser,
    [switch]$Build,
    [switch]$Status,
    [switch]$Stop,
    [switch]$Restart
)

$ErrorActionPreference = 'Stop'

$Root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Core = Join-Path $Root 'ferrum-core'
$VoiceDir = Join-Path $Root 'voice-engine'
$Runtime = if ($env:FERRUM_RUNTIME_DIR) { $env:FERRUM_RUNTIME_DIR } else { Join-Path $env:USERPROFILE '.ferrum' }
$LogDir = Join-Path $Runtime 'logs'
New-Item -ItemType Directory -Force -Path $Runtime, $LogDir | Out-Null

$SessionFile = Join-Path $Runtime 'e06a-session.json'
$TokenDir = Join-Path $Runtime 'e06a-tokens'
New-Item -ItemType Directory -Force -Path $TokenDir | Out-Null

$PyVenv = Join-Path $Runtime 'voice-venv\Scripts\python.exe'
if (-not (Test-Path -LiteralPath $PyVenv)) {
    $PyVenv = Join-Path $env:USERPROFILE '.ferrum\voice-venv\Scripts\python.exe'
}

function New-HexSecret {
    $bytes = New-Object byte[] 32
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
    return ([BitConverter]::ToString($bytes) -replace '-', '').ToLowerInvariant()
}

function Test-PortListening([int]$Port) {
    $conn = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1
    return $null -ne $conn
}

function Get-PortOwnerText([int]$Port) {
    $conn = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $conn) { return $null }
    $proc = Get-Process -Id $conn.OwningProcess -ErrorAction SilentlyContinue
    if ($proc) { return "PID $($proc.Id) ($($proc.ProcessName))" }
    return "PID $($conn.OwningProcess)"
}

function Invoke-LoopbackRest {
    param(
        [string]$Uri,
        [string]$Method = 'GET',
        [hashtable]$Headers = @{},
        [string]$Body = $null,
        [int]$TimeoutSec = 5
    )
    $params = @{
        Uri = $Uri
        Method = $Method
        Headers = $Headers
        TimeoutSec = $TimeoutSec
        UseBasicParsing = $true
    }
    if (-not [string]::IsNullOrEmpty($Body)) {
        $params['ContentType'] = 'application/json; charset=utf-8'
        $params['Body'] = $Body
    }
    return Invoke-RestMethod @params
}

function Stop-ProcessWithChildren([int]$PidToStop) {
    try {
        $children = Get-CimInstance Win32_Process -Filter "ParentProcessId = $PidToStop" -ErrorAction SilentlyContinue
        foreach ($ch in $children) {
            Stop-ProcessWithChildren -PidToStop ([int]$ch.ProcessId)
        }
    } catch { }
    try {
        Stop-Process -Id $PidToStop -Force -ErrorAction SilentlyContinue
    } catch { }
}

function Stop-E06ASession {
    if (-not (Test-Path -LiteralPath $SessionFile)) {
        Write-Host '[E06A] Keine aktive e06a-session.json gefunden.'
        return $false
    }
    try {
        $session = Get-Content -LiteralPath $SessionFile -Raw | ConvertFrom-Json
    } catch {
        Remove-Item -LiteralPath $SessionFile -Force -ErrorAction SilentlyContinue
        return $false
    }

    $stoppedAny = $false
    $entries = @(
        @{ pid = $session.platformPid; ticks = $session.platformTicks; label = 'platform-runtime' },
        @{ pid = $session.voicePid; ticks = $session.voiceTicks; label = 'ferrum-voice' },
        @{ pid = $session.gatewayPid; ticks = $session.gatewayTicks; label = 'ferrum-gateway' }
    )
    foreach ($e in $entries) {
        if (-not $e.pid) { continue }
        try {
            $p = Get-Process -Id ([int]$e.pid) -ErrorAction Stop
            if ($e.ticks -and $p.StartTime.ToUniversalTime().Ticks -ne [long]$e.ticks) {
                Write-Host "[E06A] PID $($e.pid) ($($e.label)) hat andere Startzeit - uebersprungen." -ForegroundColor Yellow
                continue
            }
            Stop-ProcessWithChildren -PidToStop ([int]$e.pid)
            Write-Host "[E06A] Beendet: $($e.label) (PID $($e.pid))"
            $stoppedAny = $true
        } catch { }
    }

    # Bereinige temporaere Session-Token-Dateien
    foreach ($tf in @($session.platformTokenFile, $session.gatewayTokenFile, $session.voiceTokenFile)) {
        if ($tf -and (Test-Path -LiteralPath $tf)) {
            Remove-Item -LiteralPath $tf -Force -ErrorAction SilentlyContinue
        }
    }
    Remove-Item -LiteralPath $SessionFile -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 350
    return $stoppedAny
}

function Show-E06AStatus {
    if (-not (Test-Path -LiteralPath $PyVenv)) {
        Write-Host "FEHLER: Python-Venv nicht gefunden: $PyVenv" -ForegroundColor Red
        exit 1
    }
    $gwPort = $GatewayPort
    $vPort = $VoicePort
    $pPort = $PlatformPort
    $gwTok = $null
    $vTok = $null
    if (Test-Path -LiteralPath $SessionFile) {
        try {
            $s = Get-Content -LiteralPath $SessionFile -Raw | ConvertFrom-Json
            if ($s.gatewayPort) { $gwPort = [int]$s.gatewayPort }
            if ($s.voicePort) { $vPort = [int]$s.voicePort }
            if ($s.platformPort) { $pPort = [int]$s.platformPort }
            if ($s.gatewayTokenFile -and (Test-Path -LiteralPath $s.gatewayTokenFile)) {
                $gwTok = (Get-Content -LiteralPath $s.gatewayTokenFile -Raw).Trim()
            }
            if ($s.voiceTokenFile -and (Test-Path -LiteralPath $s.voiceTokenFile)) {
                $vTok = (Get-Content -LiteralPath $s.voiceTokenFile -Raw).Trim()
            }
        } catch { }
    }
    $oldPyPath = $env:PYTHONPATH
    $oldGwTok = $env:FERRUM_GATEWAY_TOKEN
    $oldVTok = $env:FERRUM_VOICE_TOKEN
    try {
        $env:PYTHONPATH = $Root
        if ($gwTok) { $env:FERRUM_GATEWAY_TOKEN = $gwTok }
        if ($vTok) { $env:FERRUM_VOICE_TOKEN = $vTok }
        & $PyVenv -m evolution_platform.cli status --gateway-port $gwPort --voice-port $vPort --port $pPort
    } finally {
        $env:PYTHONPATH = $oldPyPath
        $env:FERRUM_GATEWAY_TOKEN = $oldGwTok
        $env:FERRUM_VOICE_TOKEN = $oldVTok
    }
}

if ($Stop) {
    Stop-E06ASession | Out-Null
    exit 0
}

if ($Status) {
    Show-E06AStatus
    exit $LASTEXITCODE
}

if ($Restart) {
    Write-Host '[E06A] Starte isolierte Sitzung sauber neu ...'
    Stop-E06ASession | Out-Null
}

# --- Voraussetzungen & Binary-Aufloesung ---------------------------------------
if (-not (Test-Path -LiteralPath $PyVenv)) {
    throw "Python-Umgebung fehlt: $PyVenv"
}

if (-not $JarvisRoot) {
    $candidates = @(
        (Join-Path $Root '..\ferrum-jarvis'),
        'C:\Users\USERNAME\Projekte\Worktrees\ferrum-e05\ferrum-jarvis',
        'C:\Users\USERNAME\Projekte\ferrum-jarvis'
    )
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c) { $JarvisRoot = (Resolve-Path $c).Path; break }
    }
}

$GatewayExe = Join-Path $Core 'target\brain\release\ferrum-gateway.exe'
$E05GatewayExe = 'C:\Users\USERNAME\Projekte\Worktrees\ferrum-e05\ferrum-evolution\ferrum-core\target\brain\release\ferrum-gateway.exe'
if (-not (Test-Path -LiteralPath $GatewayExe) -and (Test-Path -LiteralPath $E05GatewayExe)) {
    $GatewayExe = $E05GatewayExe
}

$VoiceExe = Join-Path $VoiceDir 'target\release\ferrum-voice.exe'
$E05VoiceExe = 'C:\Users\USERNAME\Projekte\Worktrees\ferrum-e05\ferrum-evolution\voice-engine\target\release\ferrum-voice.exe'
if (-not (Test-Path -LiteralPath $VoiceExe) -and (Test-Path -LiteralPath $E05VoiceExe)) {
    $VoiceExe = $E05VoiceExe
}

$JarvisExe = if ($JarvisRoot) { Join-Path $JarvisRoot 'target\brain\release\ferrum-jarvis.exe' } else { '' }

if ($Build) {
    Write-Host '[E06A] Baue Rust-Komponenten (Release, offline) ...'
    $prevTarget = $env:CARGO_TARGET_DIR
    try {
        Push-Location $Core
        try {
            $env:CARGO_TARGET_DIR = Join-Path $Core 'target\brain'
            & cargo build --release --offline --locked
            if ($LASTEXITCODE -ne 0) { throw "Gateway-Build fehlgeschlagen ($LASTEXITCODE)" }
            $GatewayExe = Join-Path $Core 'target\brain\release\ferrum-gateway.exe'
        } finally { Pop-Location }
        if (-not $NoVoice) {
            Push-Location $VoiceDir
            try {
                $env:CARGO_TARGET_DIR = $null
                & cargo build --release --offline --locked
                if ($LASTEXITCODE -ne 0) { throw "Voice-Build fehlgeschlagen ($LASTEXITCODE)" }
                $VoiceExe = Join-Path $VoiceDir 'target\release\ferrum-voice.exe'
            } finally { Pop-Location }
        }
    } finally {
        $env:CARGO_TARGET_DIR = $prevTarget
    }
}

# Portkonflikt-Pruefung vor dem Start (schuetzt laufende Instanzen!)
if (Test-PortListening $PlatformPort) {
    throw "Platform-Port $PlatformPort ist bereits belegt von $(Get-PortOwnerText $PlatformPort). Mit -Stop beenden oder anderen -PlatformPort waehlen."
}
if (-not $NoGateway -and (Test-PortListening $GatewayPort)) {
    throw "Gateway-Port $GatewayPort ist bereits belegt von $(Get-PortOwnerText $GatewayPort). Mit -Stop beenden oder anderen -GatewayPort waehlen."
}
if (-not $NoVoice -and (Test-PortListening $VoicePort)) {
    throw "Voice-Port $VoicePort ist bereits belegt von $(Get-PortOwnerText $VoicePort). Mit -Stop beenden oder anderen -VoicePort waehlen."
}

$platformToken = New-HexSecret
$gatewayToken = New-HexSecret
$voiceToken = New-HexSecret
$entrySecret = New-HexSecret

$platformTokenFile = Join-Path $TokenDir 'platform.token'
$gatewayTokenFile = Join-Path $TokenDir 'gateway.token'
$voiceTokenFile = Join-Path $TokenDir 'voice.token'
Set-Content -LiteralPath $platformTokenFile -Value $platformToken -Encoding ASCII -NoNewline
Set-Content -LiteralPath $gatewayTokenFile -Value $gatewayToken -Encoding ASCII -NoNewline
Set-Content -LiteralPath $voiceTokenFile -Value $voiceToken -Encoding ASCII -NoNewline

$gwProc = $null
$voiceProc = $null
$platProc = $null

$origin = "http://127.0.0.1:$GatewayPort"
$voiceUrl = "http://127.0.0.1:$VoicePort"
$platformUrl = "http://127.0.0.1:$PlatformPort"

try {
    # --- 1. Isoliertes Gateway + E05 JARVIS ------------------------------------
    if (-not $NoGateway) {
        if (-not (Test-Path -LiteralPath $GatewayExe)) { throw "Gateway-Binary fehlt: $GatewayExe" }
        if (-not (Test-Path -LiteralPath $JarvisExe)) { throw "JARVIS-Binary fehlt: $JarvisExe" }

        $brainDir = Join-Path $Core 'target\brain'
        New-Item -ItemType Directory -Force -Path $brainDir | Out-Null

        $env:FERRUM_GATEWAY_BIND = '127.0.0.1'
        $env:FERRUM_GATEWAY_PORT = "$GatewayPort"
        $env:FERRUM_GATEWAY_ALLOWED_ORIGIN = $origin
        $env:FERRUM_GATEWAY_TOKEN = $gatewayToken
        $env:FERRUM_GATEWAY_USAGE_FILE = Join-Path $brainDir 'usage.json'
        $env:FERRUM_GATEWAY_AUDIT_LOG = 'target/brain/audit.jsonl'
        $env:FERRUM_BRAIN_ENTRY = $entrySecret
        $env:FERRUM_BRAIN_LAB = $BrainLabId
        $env:FERRUM_GPU_ENABLED = if ($CpuOnly) { '0' } else { '1' }
        $env:FERRUM_GPU_MODEL = $GpuModel
        $env:FERRUM_JARVIS_BIN = $JarvisExe
        $env:FERRUM_JARVIS_ENABLED = '1'
        $env:FERRUM_JARVIS_PERSONAL = if ($NoPersonal) { '0' } else { '1' }
        $env:FERRUM_BRAIN_MEMORY_WRITE = '0'
        $env:FERRUM_JARVIS_ALLOW_FCC = '0'
        $env:FERRUM_VOICE_URL = $voiceUrl
        $env:FERRUM_VOICE_TOKEN = $voiceToken
        $env:E05_POLICY = $Policy

        $gwOut = Join-Path $LogDir 'e06a-gateway.out.log'
        $gwErr = Join-Path $LogDir 'e06a-gateway.err.log'
        $gwCfg = Join-Path $Core 'config\ferrum-gateway.example.toml'

        Write-Host "[E06A] Starte isoliertes Gateway + JARVIS auf $origin ..."
        $gwProc = Start-Process -FilePath $GatewayExe -ArgumentList @('--config', $gwCfg) `
            -WorkingDirectory $Core -PassThru -WindowStyle Hidden `
            -RedirectStandardOutput $gwOut -RedirectStandardError $gwErr

        $gwReady = $false
        $gwHeaders = @{ Authorization = "Bearer $gatewayToken" }
        for ($i = 0; $i -lt 80; $i++) {
            if ($gwProc.HasExited) { break }
            try {
                Invoke-LoopbackRest -Uri "$origin/health" -Headers $gwHeaders -TimeoutSec 2 | Out-Null
                $gwReady = $true
                break
            } catch { Start-Sleep -Milliseconds 150 }
        }
        if (-not $gwReady) { throw "Gateway auf $origin wurde nicht bereit. Siehe $gwErr" }

        # Zielmodus in JARVIS setzen
        $modeBody = (@{ mode = $Mode } | ConvertTo-Json -Compress)
        Invoke-LoopbackRest -Uri "$origin/v1/jarvis/mode" -Method POST -Headers $gwHeaders -Body $modeBody -TimeoutSec 20 | Out-Null
    }

    # --- 2. Optionale Voice Engine ---------------------------------------------
    if (-not $NoVoice) {
        if (-not (Test-Path -LiteralPath $VoiceExe)) { throw "Voice-Binary fehlt: $VoiceExe" }
        $workerScript = (Join-Path $VoiceDir 'sidecars\local_voice.py').Replace('\', '\\').Replace('"', '\"')
        $wakeWorkerScript = (Join-Path $VoiceDir 'sidecars\wake_worker.py').Replace('\', '\\').Replace('"', '\"')
        $voiceCfgPath = Join-Path $Runtime 'e06a-voice.toml'
        $voiceCfg = Get-Content -LiteralPath (Join-Path $VoiceDir 'config\voice-engine.example.toml') -Raw
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^bind\s*=\s*".*"\s*$', "bind = `"127.0.0.1:$VoicePort`"")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^allowed_origins\s*=\s*\[.*\]\s*$', "allowed_origins = [`"$origin`"]")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^gateway_url\s*=\s*".*"\s*$', "gateway_url = `"$origin`"")
        $voiceCfg = [regex]::Replace($voiceCfg, '(?m)^timeout_ms\s*=\s*\d+\s*$', 'timeout_ms = 90000')
        $voiceCfg = $voiceCfg.Replace('worker_script = "../sidecars/local_voice.py"', "worker_script = `"$workerScript`"")
        $voiceCfg = $voiceCfg.Replace('worker_script = "../sidecars/wake_worker.py"', "worker_script = `"$wakeWorkerScript`"")
        Set-Content -LiteralPath $voiceCfgPath -Value $voiceCfg -Encoding UTF8

        $env:FERRUM_VOICE_TOKEN = $voiceToken
        $env:FERRUM_GATEWAY_TOKEN = $gatewayToken
        $vOut = Join-Path $LogDir 'e06a-voice.out.log'
        $vErr = Join-Path $LogDir 'e06a-voice.err.log'
        Write-Host "[E06A] Starte isolierte Voice Engine auf $voiceUrl ..."
        $voiceProc = Start-Process -FilePath $VoiceExe -ArgumentList @('--config', $voiceCfgPath) `
            -WorkingDirectory $VoiceDir -PassThru -WindowStyle Hidden `
            -RedirectStandardOutput $vOut -RedirectStandardError $vErr

        $vReady = $false
        $vHeaders = @{ Authorization = "Bearer $voiceToken" }
        for ($i = 0; $i -lt 80; $i++) {
            if ($voiceProc.HasExited) { break }
            try {
                Invoke-LoopbackRest -Uri "$voiceUrl/health" -Headers $vHeaders -TimeoutSec 2 | Out-Null
                $vReady = $true
                break
            } catch { Start-Sleep -Milliseconds 200 }
        }
        if (-not $vReady) { throw "Voice Engine auf $voiceUrl wurde nicht bereit. Siehe $vErr" }
    }

    # --- 3. Platform Foundation Runtime & Multi-Device Client ------------------
    $env:PYTHONPATH = $Root
    $env:EVOLUTION_PLATFORM_TOKEN = $platformToken
    $env:FERRUM_GATEWAY_TOKEN = $gatewayToken
    $env:FERRUM_VOICE_TOKEN = $voiceToken

    $pOut = Join-Path $LogDir 'e06a-platform.out.log'
    $pErr = Join-Path $LogDir 'e06a-platform.err.log'
    Write-Host "[E06A] Starte Platform Foundation Server auf $platformUrl ..."
    $platArgs = @(
        '-m', 'evolution_platform.cli', 'serve',
        '--port', "$PlatformPort",
        '--gateway-port', "$GatewayPort",
        '--voice-port', "$VoicePort"
    )
    $platProc = Start-Process -FilePath $PyVenv -ArgumentList $platArgs `
        -WorkingDirectory $Root -PassThru -WindowStyle Hidden `
        -RedirectStandardOutput $pOut -RedirectStandardError $pErr

    $pReady = $false
    for ($i = 0; $i -lt 60; $i++) {
        if ($platProc.HasExited) { break }
        try {
            Invoke-LoopbackRest -Uri "$platformUrl/health" -TimeoutSec 2 | Out-Null
            $pReady = $true
            break
        } catch { Start-Sleep -Milliseconds 150 }
    }
    if (-not $pReady) { throw "Platform Runtime auf $platformUrl wurde nicht bereit. Siehe $pErr" }

    # Sitzungsdatei fuer sauberes -Stop / -Restart / -Status schreiben
    $sessionObj = [ordered]@{
        startedAtUtc = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
        worktree = $Root
        gatewayPort = $GatewayPort
        gatewayPid = if ($gwProc) { $gwProc.Id } else { $null }
        gatewayTicks = if ($gwProc) { $gwProc.StartTime.ToUniversalTime().Ticks } else { $null }
        voicePort = $VoicePort
        voicePid = if ($voiceProc) { $voiceProc.Id } else { $null }
        voiceTicks = if ($voiceProc) { $voiceProc.StartTime.ToUniversalTime().Ticks } else { $null }
        platformPort = $PlatformPort
        platformPid = $platProc.Id
        platformTicks = $platProc.StartTime.ToUniversalTime().Ticks
        platformTokenFile = $platformTokenFile
        gatewayTokenFile = $gatewayTokenFile
        voiceTokenFile = $voiceTokenFile
    }
    $sessionObj | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $SessionFile -Encoding UTF8

    Write-Host ''
    Write-Host '=== E06A PLATFORM FOUNDATION BEREIT ===' -ForegroundColor Green
    Write-Host "  Multi-Device Client : $platformUrl/client/"
    if (-not $NoGateway) {
        Write-Host "  Desktop HUD (E05)   : $origin/"
    }
    Write-Host "  Status pruefen      : .\scripts\start-platform.ps1 -Status"
    Write-Host "  Sauber beenden      : .\scripts\start-platform.ps1 -Stop"
    Write-Host ''

    if (-not $NoBrowser) {
        Start-Process "$platformUrl/client/"
    }
    exit 0
} catch {
    Write-Host "FEHLER beim Start von E06A: $($_.Exception.Message)" -ForegroundColor Red
    foreach ($pr in @($platProc, $voiceProc, $gwProc)) {
        if ($pr -and -not $pr.HasExited) {
            Stop-ProcessWithChildren -PidToStop $pr.Id
        }
    }
    exit 1
}
