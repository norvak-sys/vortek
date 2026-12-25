# FERRUM U04 · one-command offline demo for Windows PowerShell.
# Builds the gateway, creates a local token outside the repo, serves the UI,
# checks both health points and opens the browser.
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$Ferrum = Join-Path $Root "ferrum-core"
$Prototype = Join-Path $Root "prototype"
$Runtime = if ($env:FERRUM_RUNTIME_DIR) { $env:FERRUM_RUNTIME_DIR } else { Join-Path $env:USERPROFILE ".ferrum" }
$TokenFile = Join-Path $Runtime "gateway-token"
$UiDir = Join-Path $Runtime "demo-web"
$ConfigFile = Join-Path $UiDir "ui-config.js"
$LogDir = Join-Path $Runtime "logs"
$GatewayUrl = "http://127.0.0.1:8787"
$UiUrl = "http://127.0.0.1:3000"
$Gateway = $null
$Web = $null

function Find-Python {
    # Get-Command also finds the Microsoft Store alias, which only prints an
    # error and exits. Run each candidate and resolve its real interpreter.
    $candidates = @()
    if ($env:FERRUM_PYTHON) { $candidates += ,@($env:FERRUM_PYTHON) }
    foreach ($name in @("python", "python3")) {
        $cmd = Get-Command $name -ErrorAction SilentlyContinue
        if ($cmd) { $candidates += ,@($cmd.Source) }
    }
    $py = Get-Command py -ErrorAction SilentlyContinue
    if ($py) { $candidates += ,@($py.Source, "-3") }
    $patterns = @(
        (Join-Path $env:LOCALAPPDATA "Programs\Python\Python*\python.exe"),
        (Join-Path $env:APPDATA "uv\python\*\python.exe"),
        (Join-Path $env:USERPROFILE ".local\bin\python.exe"),
        "C:\Python*\python.exe"
    )
    foreach ($pattern in $patterns) {
        foreach ($item in (Get-ChildItem -Path $pattern -ErrorAction SilentlyContinue | Sort-Object FullName -Descending)) {
            $candidates += ,@($item.FullName)
        }
    }
    foreach ($candidate in $candidates) {
        $exe = $candidate[0]
        $pre = @($candidate | Select-Object -Skip 1)
        try {
            $resolved = & $exe @pre -c "import sys; print(sys.executable)" 2>$null
            if ($LASTEXITCODE -eq 0 -and $resolved) {
                $path = ($resolved | Select-Object -First 1).ToString().Trim()
                if ($path -and (Test-Path $path)) { return $path }
            }
        } catch { }
    }
    return $null
}

function Fail([string]$Message, [string]$LogPath = "") {
    Write-Host ""
    Write-Host "FEHLER: $Message" -ForegroundColor Red
    if ($LogPath -and (Test-Path $LogPath)) {
        Write-Host ""
        Write-Host "--- letzte Zeilen aus $LogPath ---" -ForegroundColor DarkYellow
        Get-Content $LogPath -Tail 20
    }
    if ($Web -and -not $Web.HasExited) { Stop-Process -Id $Web.Id -Force -ErrorAction SilentlyContinue }
    if ($Gateway -and -not $Gateway.HasExited) { Stop-Process -Id $Gateway.Id -Force -ErrorAction SilentlyContinue }
    exit 1
}

try {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        Fail "cargo fehlt. Installiere Rust von https://rustup.rs und öffne PowerShell neu."
    }
    $pythonExe = Find-Python
    if (-not $pythonExe) {
        Fail "Python 3 fehlt. Installiere Python 3 von https://python.org, setze FERRUM_PYTHON auf python.exe oder starte erneut."
    }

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

    if (Test-Path $UiDir) { Remove-Item $UiDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $UiDir | Out-Null
    Copy-Item -Path (Join-Path $Prototype "*") -Destination $UiDir -Recurse -Force

    $configJson = [ordered]@{
        gatewayUrl = $GatewayUrl
        token = $token
        model = "ferrum-mock-1"
        requestTimeoutMs = 30000
        configPath = $ConfigFile
    } | ConvertTo-Json -Compress
    Set-Content -Path $ConfigFile -Value "window.__FERRUM_CONFIG__ = $configJson;" -Encoding UTF8

    Write-Host "Baue Gateway (Release) ..."
    Push-Location $Ferrum
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release ist fehlgeschlagen (Exit $LASTEXITCODE)." }
    } finally {
        Pop-Location
    }

    $exe = Join-Path $Ferrum "target\release\ferrum-gateway.exe"
    if (-not (Test-Path $exe)) { Fail "Gateway-Binary fehlt: $exe" }

    $port8787 = Get-NetTCPConnection -LocalPort 8787 -State Listen -ErrorAction SilentlyContinue
    if ($port8787) { Fail "Port 8787 ist bereits belegt. Beende den laufenden Gateway-Prozess und starte erneut." }
    $port3000 = Get-NetTCPConnection -LocalPort 3000 -State Listen -ErrorAction SilentlyContinue
    if ($port3000) { Fail "Port 3000 ist bereits belegt. Beende den laufenden Dateiserver und starte erneut." }

    Write-Host "Starte Gateway auf $GatewayUrl ..."
    $env:FERRUM_GATEWAY_TOKEN = $token
    $Gateway = Start-Process -FilePath $exe `
        -ArgumentList "--config", "config\ferrum-gateway.example.toml" `
        -WorkingDirectory $Ferrum -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $LogDir "gateway.out.log") `
        -RedirectStandardError (Join-Path $LogDir "gateway.err.log")

    $ready = $false
    for ($i = 0; $i -lt 100; $i++) {
        if ($Gateway.HasExited) { break }
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$GatewayUrl/health" `
                -Headers @{ Authorization = "Bearer $token" } -TimeoutSec 2 | Out-Null
            $ready = $true
            break
        } catch {
            Start-Sleep -Milliseconds 100
        }
    }
    if (-not $ready) {
        Fail "Gateway wurde nicht bereit. Port 8787 belegt oder Konfiguration fehlerhaft?" (Join-Path $LogDir "gateway.err.log")
    }

    Write-Host "Starte Oberfläche auf $UiUrl ..."
    $Web = Start-Process -FilePath $pythonExe `
        -ArgumentList "-m", "http.server", "3000", "--bind", "127.0.0.1", "--directory", $UiDir `
        -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $LogDir "web.out.log") `
        -RedirectStandardError (Join-Path $LogDir "web.err.log")

    $webReady = $false
    for ($i = 0; $i -lt 50; $i++) {
        if ($Web.HasExited) { break }
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$UiUrl/" -TimeoutSec 2 | Out-Null
            $webReady = $true
            break
        } catch {
            Start-Sleep -Milliseconds 100
        }
    }
    if (-not $webReady) {
        Fail "Oberfläche wurde nicht bereit. Port 3000 belegt?" (Join-Path $LogDir "web.err.log")
    }

    if ($env:FERRUM_NO_BROWSER -ne "1") {
        Start-Process $UiUrl
    }

    Write-Host ""
    Write-Host "FERRUM-Demo läuft." -ForegroundColor Green
    Write-Host "  Oberfläche:   $UiUrl"
    Write-Host "  Gateway:      $GatewayUrl"
    Write-Host "  Token-Datei:  $TokenFile  (außerhalb des Repos, nicht ausgeben)"
    Write-Host "  UI-Konfig:    $ConfigFile"
    Write-Host "  Logs:         $LogDir"
    Write-Host ""
    Write-Host "Beenden: Ctrl+C in diesem Fenster."

    while (-not $Gateway.HasExited -and -not $Web.HasExited) {
        Start-Sleep -Milliseconds 500
    }
    if ($Gateway.HasExited) { throw "Gateway wurde beendet. Siehe Logs in $LogDir." }
} catch {
    Fail $_.Exception.Message
} finally {
    if ($Web -and -not $Web.HasExited) { Stop-Process -Id $Web.Id -Force -ErrorAction SilentlyContinue }
    if ($Gateway -and -not $Gateway.HasExited) { Stop-Process -Id $Gateway.Id -Force -ErrorAction SilentlyContinue }
    Write-Host ""
    Write-Host "FERRUM-Demo beendet."
}
