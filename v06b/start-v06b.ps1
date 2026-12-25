# FERRUM V06B – Realtime Voice Integration Start (isoliert, Hintergrundbetrieb)
param(
    [ValidateSet('balanced','quality','gaming','eco')][string]$Mode = 'balanced',
    [string]$VoiceProfile = 'auto',
    [ValidateSet('ollama','jarvis','gateway','mock','cognitive')][string]$Brain = 'ollama',
    [string]$InputDevice = '',
    [string]$InputWav = '',
    [string]$OutputDevice = '',
    [int]$Port = 8788,
    [int]$ManagerPort = 8791,
    [string]$GatewayUrl = 'http://127.0.0.1:19887',
    [string]$PlatformUrl = 'http://127.0.0.1:19890',
    [string]$OllamaUrl = 'http://127.0.0.1:11434',
    [string]$TelemetryUrl = '',
    [string]$GpuModel = 'qwen3:8b',
    [string]$Config = '',
    [string]$GatewayExe = '',
    [string]$JarvisExe = '',
    [string]$GatewayConfig = '',
    [string]$GatewayWorkDir = '',
    [switch]$NoCompanionGateway,
    [switch]$Foreground,
    [switch]$NoTray,
    [switch]$NoBrowser,
    [switch]$NullOutput
)

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$WorktreesRoot = Split-Path -Parent $Root
$WorkspaceRoot = Split-Path -Parent $WorktreesRoot
$VoiceDir = Join-Path $Root 'voice-engine'
$Exe = Join-Path $VoiceDir 'target\release\ferrum-voice.exe'
$Runtime = if ($env:FERRUM_RUNTIME_DIR) { $env:FERRUM_RUNTIME_DIR } else { Join-Path $env:USERPROFILE '.ferrum' }
$V06bDir = Join-Path $Runtime 'v06b'
$LogDir = Join-Path $V06bDir 'logs'
$RuntimeConfig = Join-Path $V06bDir 'voice-v06b.runtime.toml'
$TokenFile = Join-Path $Runtime 'gateway-token'
$PidFile = Join-Path $V06bDir 'session.json'
$ManagerPy = Join-Path $Root 'v06b\manager.py'
New-Item -ItemType Directory -Force -Path $V06bDir, $LogDir | Out-Null

function Resolve-WorkspacePath([string]$Value) {
    if (-not $Value) { return '' }
    if ([System.IO.Path]::IsPathRooted($Value)) { return $Value }
    return (Join-Path $WorkspaceRoot $Value)
}

$SupportsNoProxy = (Get-Command Invoke-RestMethod).Parameters.ContainsKey('NoProxy')
function Invoke-LocalRest {
    param(
        [Parameter(Mandatory = $true)][string]$Uri,
        [string]$Method = 'GET',
        [hashtable]$Headers = @{},
        [string]$ContentType = '',
        [string]$Body = '',
        [int]$TimeoutSec = 2
    )
    $params = @{ Uri = $Uri; Method = $Method; Headers = $Headers; TimeoutSec = $TimeoutSec; ErrorAction = 'Stop' }
    if ($ContentType) { $params.ContentType = $ContentType }
    if ($Body) { $params.Body = $Body }
    if ($SupportsNoProxy) { $params.NoProxy = $true }
    return Invoke-RestMethod @params
}

function Get-ProcessStartUtc([int]$ProcessId) {
    try {
        return (Get-Process -Id $ProcessId -ErrorAction Stop).StartTime.ToUniversalTime().ToString('o')
    } catch { }
    try {
        $cim = Get-CimInstance Win32_Process -Filter "ProcessId=$ProcessId" -ErrorAction Stop
        if ($cim -and $cim.CreationDate) {
            return ([datetime]$cim.CreationDate).ToUniversalTime().ToString('o')
        }
    } catch { }
    return $null
}

. (Join-Path $PSScriptRoot 'process-tree.ps1')

if (-not (Test-Path -LiteralPath $Exe)) {
    throw "Voice Engine fehlt: $Exe. Bitte zuerst bauen: cd voice-engine; cargo build --release"
}
$python = $null
foreach ($c in @(
    (Join-Path $Runtime 'voice-venv-v05\Scripts\python.exe'),
    (Join-Path $Runtime 'voice-venv\Scripts\python.exe')
)) { if (Test-Path -LiteralPath $c) { $python = $c; break } }
if (-not $python) { throw "Python-venv nicht gefunden (erwartet ~/.ferrum/voice-venv-v05)." }
$sidecarPy = Join-Path $Runtime 'voice-venv\Scripts\python.exe'
if (-not (Test-Path -LiteralPath $sidecarPy)) { $sidecarPy = $python }
$env:FERRUM_VOICE_PYTHON = $sidecarPy
$env:FERRUM_V06B_PYTHON = $python
$env:FERRUM_V06B_ROOT = $Root
$env:FERRUM_V06B_ENGINE_URL = "http://127.0.0.1:$Port"
$env:FERRUM_V06B_MANAGER_PORT = "$ManagerPort"

# Shared local token (never written into the repo or logs).
if (-not (Test-Path -LiteralPath $TokenFile)) {
    $bytes = New-Object byte[] 32
    [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $newToken = [Convert]::ToBase64String($bytes).TrimEnd('=').Replace('+', '-').Replace('/', '_')
    Set-Content -Path $TokenFile -Value $newToken -NoNewline -Encoding ascii
}
$token = (Get-Content -LiteralPath $TokenFile -Raw).Trim()
$env:FERRUM_VOICE_TOKEN = $token
if ($Brain -eq 'cognitive') {
    # CA07-D2: cognitive mode uses only the dedicated Voice-Channel-Token and
    # must not hold a gateway token (no direct Ollama/Gateway path).
    $vct = $env:NORVAK_VOICE_CHANNEL_TOKEN
    if (-not $vct -or $vct.Trim().Length -lt 24) {
        throw 'Cognitive-Modus braucht NORVAK_VOICE_CHANNEL_TOKEN (mindestens 24 Zeichen) im Environment; kein Gateway-Token-Fallback.'
    }
    Remove-Item Env:FERRUM_GATEWAY_TOKEN -ErrorAction SilentlyContinue
} else {
    $env:FERRUM_GATEWAY_TOKEN = $token
}

# Runtime TOML outside the repository.
$baseConfig = if ($Config) { $Config } else { Join-Path $VoiceDir 'config\voice-v06b.toml' }
if (-not [System.IO.Path]::IsPathRooted($baseConfig)) { $baseConfig = Join-Path $Root $baseConfig }
if (-not (Test-Path -LiteralPath $baseConfig)) { throw "Konfiguration fehlt: $baseConfig" }
$toml = Get-Content -LiteralPath $baseConfig -Raw
function Set-TomlValue([string]$text, [string]$key, [string]$value) {
    $escaped = $value.Replace('\', '\\').Replace('"', '\"')
    $pattern = '(?m)^' + [regex]::Escape($key) + '\s*=\s*"[^"]*"'
    return [regex]::Replace($text, $pattern, ($key + ' = "' + $escaped + '"'))
}
$voiceBase = $VoiceDir.Replace('\', '/')
$toml = $toml.Replace('"../sidecars/', "`"$voiceBase/sidecars/")
$toml = Set-TomlValue $toml 'dictionary_path' "$voiceBase/config/speech-dictionary.json"
$toml = Set-TomlValue $toml 'audio_cpp_script' "$voiceBase/sidecars/audio_cpp_worker.py"
$toml = Set-TomlValue $toml 'bind' "127.0.0.1:$Port"
$toml = Set-TomlValue $toml 'voice_profile' $VoiceProfile
$toml = [regex]::Replace($toml, '(?ms)(^\[performance\][^\[]*?^profile\s*=\s*)"[^"]*"', "`$1`"$Mode`"")
if (-not $TelemetryUrl) { $TelemetryUrl = "$($GatewayUrl.TrimEnd('/'))/v1/jarvis/telemetry" }
$detEnabled = if ($Brain -eq 'mock' -or $Brain -eq 'cognitive') { 'false' } else { 'true' }
$toml = [regex]::Replace($toml, '(?ms)(^\[deterministic\][^\[]*?^enabled\s*=\s*)(true|false)', "`$1$detEnabled")
if ($Brain -ne 'mock' -and $Brain -ne 'cognitive') {
    $toml = [regex]::Replace($toml, '(?ms)(^\[deterministic\][^\[]*?^telemetry_url\s*=\s*)"[^"]*"', "`$1`"$TelemetryUrl`"")
}
if ($InputDevice) { $toml = Set-TomlValue $toml 'input_device' $InputDevice }
if ($OutputDevice) { $toml = Set-TomlValue $toml 'output_device' $OutputDevice }
if ($Brain -eq 'ollama') {
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^provider\s*=\s*)"[^"]*"', "`$1`"ollama`"")
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^gateway_url\s*=\s*)"[^"]*"', "`$1`"$OllamaUrl`"")
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^model\s*=\s*)"[^"]*"', "`$1`"$GpuModel`"")
} elseif ($Brain -eq 'cognitive') {
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^provider\s*=\s*)"[^"]*"', "`$1`"cognitive`"")
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^gateway_url\s*=\s*)"[^"]*"', "`$1`"$PlatformUrl`"")
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^token_env\s*=\s*)"[^"]*"', "`$1`"NORVAK_VOICE_CHANNEL_TOKEN`"")
} elseif ($Brain -eq 'jarvis' -or $Brain -eq 'gateway') {
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^provider\s*=\s*)"[^"]*"', "`$1`"$Brain`"")
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^gateway_url\s*=\s*)"[^"]*"', "`$1`"$GatewayUrl`"")
} else {
    $toml = [regex]::Replace($toml, '(?ms)(^\[brain\][^\[]*?^provider\s*=\s*)"[^"]*"', "`$1`"mock`"")
}
$utf8 = [System.Text.UTF8Encoding]::new($false)
[System.IO.File]::WriteAllText($RuntimeConfig, $toml, $utf8)

$brainNote = if ($Brain -eq 'ollama') {
    try {
        $null = Invoke-RestMethod -Uri "$OllamaUrl/api/tags" -TimeoutSec 2
        "Ollama $OllamaUrl / $GpuModel"
    } catch {
        "Ollama $OllamaUrl / $GpuModel (WARNUNG: Ollama antwortet nicht; bitte 'ollama serve' starten)"
    }
} elseif ($Brain -eq 'cognitive') {
    "Cognitive Runtime $PlatformUrl (JarvisBrainAdapter, Voice-Channel-Token, kein Companion-Gateway)"
} elseif ($Brain -eq 'jarvis' -or $Brain -eq 'gateway') { "Evolution Gateway $GatewayUrl" } else { 'Mock' }

if ($InputWav) {
    if (-not [System.IO.Path]::IsPathRooted($InputWav)) { $InputWav = Join-Path $Root $InputWav }
    $InputWav = [System.IO.Path]::GetFullPath($InputWav)
    if (-not (Test-Path -LiteralPath $InputWav -PathType Leaf)) { throw "WAV-Eingabe fehlt: $InputWav" }
}
$engineArgs = @('--config', $RuntimeConfig)
if ($NullOutput) { $engineArgs += '--null-output' }
if ($InputWav) { $engineArgs += @('--input-wav', $InputWav) }
$engineArgLine = ($engineArgs | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } }) -join ' '
$outLog = Join-Path $LogDir 'engine.out.log'
$errLog = Join-Path $LogDir 'engine.err.log'
# Stop an old session first (controlled restart).
$stopScript = Join-Path $PSScriptRoot 'stop-v06b.ps1'
if (Test-Path -LiteralPath $PidFile) {
    & $stopScript -Quiet 2>$null
    if ($LASTEXITCODE -ne 0) {
        Write-Host "FEHLER: Alte V06B-Sitzung konnte nicht verifiziert beendet werden (Exit $LASTEXITCODE). Start abgebrochen; Sitzung und Diagnose bleiben erhalten." -ForegroundColor Red
        exit 1
    }
}

$engineProc = Start-Process -FilePath $Exe -ArgumentList $engineArgLine -WorkingDirectory $VoiceDir -PassThru -WindowStyle Hidden -RedirectStandardOutput $outLog -RedirectStandardError $errLog
$engineStartUtc = Get-ProcessStartUtc -ProcessId $engineProc.Id
$headers = @{ Authorization = "Bearer $token" }
$health = $null
for ($i = 0; $i -lt 100; $i++) {
    if ($engineProc.HasExited) { break }
    try {
        $health = Invoke-LocalRest -Uri "http://127.0.0.1:$Port/health" -Headers $headers -TimeoutSec 2
        break
    } catch { Start-Sleep -Milliseconds 250 }
}
if (-not $health) {
    Stop-OwnProcessTree $engineProc
    Write-Host "FEHLER: Voice Engine wurde nicht bereit. Logs unter $LogDir" -ForegroundColor Red
    if (Test-Path -LiteralPath $errLog) { Get-Content -LiteralPath $errLog -Tail 20 | Write-Host }
    exit 1
}

# V06B-HF01/B02.11: reuse the existing E05 companion gateway (read-only
# J04SIG2 telemetry plus Brain/E05 path). Paths are resolved inside the current
# workspace or supplied explicitly via parameters/environment; there is no
# implicit fallback to an old workspace layout. Never kill an existing gateway here.
$companionGatewayPid = $null
$companionGatewayStartUtc = $null
$startedGatewayProc = $null
$resolvedGatewayExe = ''
$resolvedJarvisExe = ''
$resolvedGatewayConfig = ''
$resolvedGatewayWorkDir = ''
$gwUrl = $GatewayUrl.TrimEnd('/')
if ($Brain -eq 'ollama' -and -not $NoCompanionGateway) {
    $gwHealthy = $false
    try {
        Invoke-LocalRest -Uri "$gwUrl/health" -Headers $headers -TimeoutSec 2 | Out-Null
        $gwHealthy = $true
    } catch { $gwHealthy = $false }
    if (-not $gwHealthy -and $gwUrl -match '^http://(127\.0\.0\.1|localhost):(\d+)$') {
        $gwPort = [int]$Matches[2]
        $gwExeRaw = if ($GatewayExe) { $GatewayExe } elseif ($env:FERRUM_V06B_GATEWAY_EXE) { $env:FERRUM_V06B_GATEWAY_EXE } else { 'Worktrees\e05-cognitive-evolution\ferrum-core\target\release\ferrum-gateway.exe' }
        $jarvisRaw = if ($JarvisExe) { $JarvisExe } elseif ($env:FERRUM_V06B_JARVIS_EXE) { $env:FERRUM_V06B_JARVIS_EXE } else { 'Worktrees\e05-vortek-brain\target\release\ferrum-jarvis.exe' }
        $gwCfgRaw = if ($GatewayConfig) { $GatewayConfig } elseif ($env:FERRUM_V06B_GATEWAY_CONFIG) { $env:FERRUM_V06B_GATEWAY_CONFIG } else { 'Worktrees\e05-cognitive-evolution\ferrum-core\config\ferrum-gateway.example.toml' }
        $gwWorkRaw = if ($GatewayWorkDir) { $GatewayWorkDir } elseif ($env:FERRUM_V06B_GATEWAY_WORKDIR) { $env:FERRUM_V06B_GATEWAY_WORKDIR } else { '' }
        $resolvedGatewayExe = Resolve-WorkspacePath $gwExeRaw
        $resolvedJarvisExe = Resolve-WorkspacePath $jarvisRaw
        $resolvedGatewayConfig = Resolve-WorkspacePath $gwCfgRaw
        if ($gwWorkRaw) {
            $resolvedGatewayWorkDir = Resolve-WorkspacePath $gwWorkRaw
        } elseif ($resolvedGatewayConfig) {
            $resolvedGatewayWorkDir = Split-Path -Parent (Split-Path -Parent $resolvedGatewayConfig)
        }
        $missing = @()
        if (-not $resolvedGatewayExe -or -not (Test-Path -LiteralPath $resolvedGatewayExe)) { $missing += "GatewayExe=$resolvedGatewayExe" }
        if (-not $resolvedJarvisExe -or -not (Test-Path -LiteralPath $resolvedJarvisExe)) { $missing += "JarvisExe=$resolvedJarvisExe" }
        if (-not $resolvedGatewayConfig -or -not (Test-Path -LiteralPath $resolvedGatewayConfig)) { $missing += "GatewayConfig=$resolvedGatewayConfig" }
        if (-not $resolvedGatewayWorkDir -or -not (Test-Path -LiteralPath $resolvedGatewayWorkDir)) { $missing += "GatewayWorkDir=$resolvedGatewayWorkDir" }
        if ($missing.Count -gt 0) {
            Write-Host "WARNUNG: Begleit-Gateway unvollstaendig (neue Workspace-Pfade oder -GatewayExe/-JarvisExe/-GatewayConfig/-GatewayWorkDir bzw. FERRUM_V06B_GATEWAY_*/FERRUM_V06B_JARVIS_EXE nutzen). Fehlt: $($missing -join '; ')" -ForegroundColor Yellow
        } else {
            $env:FERRUM_GATEWAY_PORT = "$gwPort"
            $env:FERRUM_GATEWAY_BIND = '127.0.0.1'
            $env:FERRUM_GATEWAY_ALLOWED_ORIGIN = $gwUrl
            $env:FERRUM_GATEWAY_USAGE_FILE = Join-Path $V06bDir 'gateway-usage.json'
            $env:FERRUM_GATEWAY_AUDIT_LOG = (Join-Path $V06bDir 'gateway-audit.jsonl').Replace('\', '/')
            $env:FERRUM_JARVIS_BIN = $resolvedJarvisExe
            $env:FERRUM_JARVIS_ENABLED = '1'
            $env:FERRUM_JARVIS_PERSONAL = '0'
            $env:FERRUM_JARVIS_ALLOW_FCC = '0'
            $env:FERRUM_BRAIN_ENTRY = -join ((1..32) | ForEach-Object { '{0:x2}' -f (Get-Random -Maximum 256) })
            $env:FERRUM_BRAIN_LAB = '5'
            $env:FERRUM_GPU_ENABLED = '1'
            $env:FERRUM_GPU_MODEL = $GpuModel
            if ($OllamaUrl -match '^http://(?:127\.0\.0\.1|localhost):(\d+)$') { $env:FERRUM_OLLAMA_PORT = $Matches[1] }
            $env:FERRUM_BRAIN_MEMORY_WRITE = '0'
            $gwProc = Start-Process -FilePath $resolvedGatewayExe -ArgumentList @('--config', "`"$resolvedGatewayConfig`"") -WorkingDirectory $resolvedGatewayWorkDir -PassThru -WindowStyle Hidden -RedirectStandardOutput (Join-Path $LogDir 'gateway.out.log') -RedirectStandardError (Join-Path $LogDir 'gateway.err.log')
            $startedGatewayProc = $gwProc
            for ($j = 0; $j -lt 40; $j++) {
                if ($gwProc.HasExited) { break }
                try {
                    Invoke-LocalRest -Uri "$gwUrl/health" -Headers $headers -TimeoutSec 2 | Out-Null
                    $companionGatewayPid = $gwProc.Id
                    $companionGatewayStartUtc = Get-ProcessStartUtc -ProcessId $gwProc.Id
                    break
                } catch { Start-Sleep -Milliseconds 250 }
            }
            if ($companionGatewayPid) {
                Write-Host "Begleit-Gateway fuer E05-Intelligenz und J04SIG2-Telemetrie gestartet (PID $companionGatewayPid, $gwUrl, Config $resolvedGatewayConfig)."
            } else {
                Stop-OwnProcessTree $startedGatewayProc
                $startedGatewayProc = $null
                Write-Host 'WARNUNG: Begleit-Gateway wurde nicht bereit; Hardwarefragen melden ehrlich fehlende Messwerte.' -ForegroundColor Yellow
            }
        }
    }
}
if ($Brain -eq 'ollama') {
    $e05Ready = $false
    try {
        Invoke-LocalRest -Uri "$gwUrl/health" -Headers $headers -TimeoutSec 2 | Out-Null
        $e05Ready = $true
    } catch { $e05Ready = $false }
    if ($e05Ready) {
        try {
            Invoke-LocalRest -Method POST -Uri "$gwUrl/v1/jarvis/mode" -Headers $headers -ContentType 'application/json' -Body '{"mode":"LOCAL"}' -TimeoutSec 4 | Out-Null
        } catch { Write-Host "WARNUNG: E05-Modus LOCAL nicht bestaetigt: $($_.Exception.Message)" -ForegroundColor Yellow }
    } else {
        Stop-OwnProcessTree $startedGatewayProc
        Write-Host "FEHLER: -Brain ollama braucht das E05-Gateway unter $gwUrl. Konfigurierte Pfade: GatewayExe=$resolvedGatewayExe; JarvisExe=$resolvedJarvisExe; GatewayConfig=$resolvedGatewayConfig; GatewayWorkDir=$resolvedGatewayWorkDir. Bitte Companion-Gateway aktivieren oder -Brain mock nutzen." -ForegroundColor Red
        Stop-OwnProcessTree $engineProc
        exit 1
    }
}

if ($Foreground) {
    Write-Host "FERRUM V06B im Vordergrund auf 127.0.0.1:$Port (Strg+C beendet) ..."
    & $Exe @engineArgs
    exit $LASTEXITCODE
}

# Manager (Voice Profile Manager + Kontroll-UI, stdlib only).
$mgrOut = Join-Path $LogDir 'manager.out.log'
$mgrErr = Join-Path $LogDir 'manager.err.log'
$mgrArgs = @("`"$ManagerPy`"", '--port', "$ManagerPort", '--engine-url', "http://127.0.0.1:$Port", '--root', "`"$Root`"")
$mgrProc = Start-Process -FilePath $python -ArgumentList $mgrArgs -WorkingDirectory $Root -PassThru -WindowStyle Hidden -RedirectStandardOutput $mgrOut -RedirectStandardError $mgrErr
$managerStartUtc = Get-ProcessStartUtc -ProcessId $mgrProc.Id
$mgrOk = $false
for ($i = 0; $i -lt 60; $i++) {
    if ($mgrProc.HasExited) { break }
    try {
        $st = Invoke-LocalRest -Uri "http://127.0.0.1:$ManagerPort/api/state" -Headers $headers -TimeoutSec 2
        if ($st) { $mgrOk = $true; break }
    } catch { Start-Sleep -Milliseconds 250 }
}
if (-not $mgrOk) {
    Write-Host "WARNUNG: Manager-UI nicht erreichbar (Log: $mgrErr). Engine laeuft weiter." -ForegroundColor Yellow
}

$trayPid = $null
$trayStartUtc = $null
if (-not $NoTray -and $mgrOk) {
    $trayScript = Join-Path $PSScriptRoot 'tray.ps1'
    $trayProc = Start-Process -FilePath 'powershell.exe' -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-WindowStyle','Hidden','-File',"`"$trayScript`"",'-ManagerUrl',"http://127.0.0.1:$ManagerPort",'-StopScript',"`"$stopScript`"") -PassThru -WindowStyle Hidden
    $trayPid = $trayProc.Id
    $trayStartUtc = Get-ProcessStartUtc -ProcessId $trayProc.Id
}

$sidecarSnapshot = @()
try {
    foreach ($d in @(Get-DescendantProcesses -RootProcessId $engineProc.Id -RootStartUtc $engineProc.StartTime)) {
        $started = $null
        if ($d.CreationDate) {
            try { $started = ([datetime]$d.CreationDate).ToUniversalTime().ToString('o') } catch { }
        }
        $sidecarSnapshot += @{ pid = [int]$d.ProcessId; startedUtc = $started; name = [string]$d.Name; parentPid = [int]$d.ParentProcessId; path = [string]$d.ExecutablePath; commandLine = [string]$d.CommandLine }
    }
} catch { }

$audioCppPort = 8801
if ($env:FERRUM_AUDIO_PORTS) {
    try {
        $audioPortsParsed = $env:FERRUM_AUDIO_PORTS | ConvertFrom-Json
        if ($audioPortsParsed.cuda) { $audioCppPort = [int]$audioPortsParsed.cuda }
        else {
            $firstAudioPort = @($audioPortsParsed.PSObject.Properties)[0]
            if ($firstAudioPort -and $firstAudioPort.Value) { $audioCppPort = [int]$firstAudioPort.Value }
        }
    } catch { }
}
$gatewayPort = $null
if ($gwUrl -match '^http://(?:127\.0\.0\.1|localhost):(\d+)$' -and ($companionGatewayPid -or $startedGatewayProc)) { $gatewayPort = [int]$Matches[1] }
$trayScriptRecorded = if ($trayPid) { Join-Path $PSScriptRoot 'tray.ps1' } else { '' }

$session = @{
    version = 'v06b'
    sessionId = [guid]::NewGuid().ToString()
    workRoot = $Root
    runtimeDir = $Runtime
    enginePid = $engineProc.Id
    engineStartUtc = $engineStartUtc
    managerPid = $mgrProc.Id
    managerStartUtc = $managerStartUtc
    trayPid = $trayPid
    trayStartUtc = $trayStartUtc
    gatewayPid = $companionGatewayPid
    gatewayStartUtc = $companionGatewayStartUtc
    gatewayConfig = $resolvedGatewayConfig
    gatewayUrl = $gwUrl
    gatewayPort = $gatewayPort
    gatewayOwned = [bool]$companionGatewayPid
    audioCppPort = $audioCppPort
    enginePath = $Exe
    gatewayPath = $resolvedGatewayExe
    managerScript = $ManagerPy
    trayScript = $trayScriptRecorded
    port = $Port
    managerPort = $ManagerPort
    inputWav = $InputWav
    mode = $Mode
    brain = $Brain
    config = $RuntimeConfig
    sidecars = $sidecarSnapshot
    startedAt = (Get-Date).ToString('o')
}
[System.IO.File]::WriteAllText($PidFile, ($session | ConvertTo-Json -Depth 5), $utf8)

Write-Host ''
Write-Host 'FERRUM V06B laeuft (Hintergrund, unabhaengig vom Browser).' -ForegroundColor Green
Write-Host "  Engine:   PID $($engineProc.Id) auf http://127.0.0.1:$Port"
Write-Host "  UI:       http://127.0.0.1:$ManagerPort/"
Write-Host "  Brain:    $brainNote"
Write-Host "  Modus:    $Mode / Stimmprofil $VoiceProfile"
$dir = if ($OutputDevice) { $OutputDevice } else { 'Standard/Lautsprecher' }
$mic = if ($InputWav) { "WAV-Datei '$([System.IO.Path]::GetFileName($InputWav))' (kein Mikrofon)" } elseif ($InputDevice) { $InputDevice } else { 'Standard' }
Write-Host "  Audio:    Mikrofon '$mic' -> Ausgabe '$dir'$(if ($NullOutput) { ' [NULL-OUTPUT]' })"
Write-Host "  Logs:     $LogDir"
Write-Host "  Beenden:  $stopScript"
if (-not $NoBrowser -and $mgrOk) { Start-Process "http://127.0.0.1:$ManagerPort/" | Out-Null }
