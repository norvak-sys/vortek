# FERRUM gateway - isolated credential lifecycle self-test (Windows PowerShell).
#
# Uses ONLY clearly named, fake test credentials (name "ferrum-selftest-<guid>",
# never "nvidia-nim", never real NVIDIA credentials). Verifies creation,
# loading, update and removal against the configured credential backend
# (default on Windows: Windows Credential Manager) and a temporary gateway
# using GET /v1/models and GET /v1/status only (no inference, no NVIDIA call).
# Cleans up the test entry and temporary files in all cases and checks that no
# plaintext fake secret appears in files, logs or outputs.
#
# Usage (from ferrum-core):
#   powershell -ExecutionPolicy Bypass -File .\scripts\credential-selftest.ps1
#   powershell -ExecutionPolicy Bypass -File .\scripts\credential-selftest.ps1 `
#     -GatewayExe "C:\Users\USERNAME\Projekte\NORVAK\target-nvidia-provider\release\ferrum-gateway.exe"
param(
    [string]$GatewayExe = ""
)
$ErrorActionPreference = "Stop"

# Keep German messages UTF-8 in Windows PowerShell 5.1 and PowerShell 7.
try {
    $script:Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [Console]::OutputEncoding = $script:Utf8NoBom
    [Console]::InputEncoding = $script:Utf8NoBom
    $OutputEncoding = $script:Utf8NoBom
} catch { }

function Resolve-GatewayExe {
    param([string]$Explicit)
    $exe = $Explicit
    if ([string]::IsNullOrWhiteSpace($exe) -and -not [string]::IsNullOrWhiteSpace($env:FERRUM_GATEWAY_EXE)) {
        $exe = $env:FERRUM_GATEWAY_EXE
    }
    if ([string]::IsNullOrWhiteSpace($exe)) {
        $coreRoot = Split-Path -Parent $PSScriptRoot
        $candidates = @(
            (Join-Path $coreRoot "target\release\ferrum-gateway.exe"),
            (Join-Path $coreRoot "target\debug\ferrum-gateway.exe"),
            "C:\Users\USERNAME\Projekte\NORVAK\target-nvidia-provider\release\ferrum-gateway.exe",
            "C:\Users\USERNAME\Projekte\NORVAK\target-nvidia-provider\debug\ferrum-gateway.exe"
        )
        foreach ($candidate in $candidates) {
            if (Test-Path $candidate) { $exe = $candidate; break }
        }
    }
    if ([string]::IsNullOrWhiteSpace($exe) -or -not (Test-Path $exe)) {
        Write-Host "Gateway-Binary nicht gefunden: $exe"
        return $null
    }
    return (Resolve-Path $exe).Path
}

function Get-FreePort {
    $listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $port = $listener.LocalEndpoint.Port
    $listener.Stop()
    return $port
}

$exe = Resolve-GatewayExe -Explicit $GatewayExe
if ($null -eq $exe) { exit 1 }

$guid = [guid]::NewGuid().ToString("N")
$name = "ferrum-selftest-$guid"
$secretA = "nvapi-selftest-FAKE-$guid-A111"
$secretB = "nvapi-selftest-FAKE-$guid-B222"
$lastFourA = $secretA.Substring($secretA.Length - 4)
$lastFourB = $secretB.Substring($secretB.Length - 4)
$token = "selftest-token-$guid"
$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("ferrum-credential-selftest-" + $guid)
New-Item -ItemType Directory -Path $tempRoot -Force | Out-Null
$auditPath = Join-Path $tempRoot "audit.jsonl"
$outputs = New-Object System.Collections.Generic.List[string]
$process = $null
$failures = New-Object System.Collections.Generic.List[string]
$oldEnv = @{}
foreach ($keyName in @("FERRUM_KEY_STORE", "FERRUM_RUNTIME_DIR", "FERRUM_GATEWAY_TOKEN", "FERRUM_GATEWAY_PORT", "FERRUM_GATEWAY_USAGE_FILE", "NVIDIA_API_KEY", "FERRUM_SELFTEST_UNUSED_KEY_ENV")) {
    $oldEnv[$keyName] = [Environment]::GetEnvironmentVariable($keyName, "Process")
}
$savedKeyStore = [Environment]::GetEnvironmentVariable("FERRUM_KEY_STORE", "Process")

function Add-Output {
    param([string]$Label, $Output)
    $text = ""
    if ($Output) {
        if ($Output.PSObject.Properties.Name -contains "Stdout") {
            $text = ([string]$Output.Stdout) + "`n" + ([string]$Output.Stderr)
        } else {
            $text = [string]$Output
        }
    }
    $script:outputs.Add("[$Label] $text")
    return $text
}

function Invoke-KeyCli {
    param([string[]]$KeyArgs, [string]$StdinText = "")
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $exe
    $psi.Arguments = ($KeyArgs -join " ")
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = $script:Utf8NoBom
    $psi.StandardErrorEncoding = $script:Utf8NoBom
    $proc = [System.Diagnostics.Process]::Start($psi)
    if ($StdinText) { $proc.StandardInput.WriteLine($StdinText) }
    $proc.StandardInput.Close()
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $proc.WaitForExit()
    return [pscustomobject]@{ ExitCode = $proc.ExitCode; Stdout = $outTask.Result; Stderr = $errTask.Result }
}

function Start-TestGateway {
    param([int]$Port)
    $stdout = Join-Path $tempRoot "gateway.out.log"
    $stderr = Join-Path $tempRoot "gateway.err.log"
    $proc = Start-Process -FilePath $exe -ArgumentList @("--config", (Join-Path $tempRoot "gateway.toml")) `
        -WorkingDirectory $tempRoot -PassThru -NoNewWindow `
        -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    $base = "http://127.0.0.1:$Port"
    $headers = @{ Authorization = "Bearer $token" }
    $ready = $false
    for ($i = 0; $i -lt 100; $i++) {
        if ($proc.HasExited) { break }
        try {
            Invoke-RestMethod -Method Get -Uri "$base/health" -Headers $headers -TimeoutSec 2 | Out-Null
            $ready = $true
            break
        } catch { Start-Sleep -Milliseconds 100 }
    }
    if (-not $ready) {
        $logText = ""
        if (Test-Path $stderr) { $logText = [string](Get-Content $stderr -Raw) }
        $script:outputs.Add("[gateway-start] $logText")
        throw "gateway did not become ready (exit $($proc.ExitCode))"
    }
    return [pscustomobject]@{ Process = $proc; Base = $base; Headers = $headers; Port = $Port }
}

function Stop-TestGateway {
    param($Gateway)
    if ($Gateway -and $Gateway.Process -and -not $Gateway.Process.HasExited) {
        Stop-Process -Id $Gateway.Process.Id -Force
        Start-Sleep -Milliseconds 150
    }
}

function Get-ProviderState {
    param($Gateway)
    $models = Invoke-RestMethod -Method Get -Uri "$($Gateway.Base)/v1/models" -Headers $Gateway.Headers -TimeoutSec 5
    $status = Invoke-RestMethod -Method Get -Uri "$($Gateway.Base)/v1/status" -Headers $Gateway.Headers -TimeoutSec 5
    $item = @($models.data) | Where-Object { $_.provider -eq $name } | Select-Object -First 1
    $statusItem = @($status.providers) | Where-Object { $_.name -eq $name } | Select-Object -First 1
    $script:outputs.Add("[models/status] " + (($models | ConvertTo-Json -Depth 6 -Compress)) + "`n" + ($status | ConvertTo-Json -Depth 6 -Compress))
    if ($null -eq $item -or $null -eq $statusItem) { throw "test provider '$name' missing in /v1/models or /v1/status" }
    return [pscustomobject]@{
        KeyPresentModels = [bool]$item.key_present
        AvailableModels = [bool]$item.available
        KeyPresentStatus = [bool]$statusItem.key_present
        AvailableStatus = [bool]$statusItem.available
        StatusReason = [string]$status.last_route.reason
    }
}

try {
    # Isolate from user environment: use the real default backend (Windows
    # Credential Manager on Windows), a temporary runtime dir, no process key
    # fallback and no FERRUM_KEY_STORE override.
    Remove-Item Env:FERRUM_KEY_STORE -ErrorAction SilentlyContinue
    Remove-Item Env:NVIDIA_API_KEY -ErrorAction SilentlyContinue
    Remove-Item Env:FERRUM_SELFTEST_UNUSED_KEY_ENV -ErrorAction SilentlyContinue
    $env:FERRUM_RUNTIME_DIR = $tempRoot
    $env:FERRUM_GATEWAY_TOKEN = $token
    $env:FERRUM_GATEWAY_USAGE_FILE = Join-Path $tempRoot "usage.json"
    $port = Get-FreePort
    $env:FERRUM_GATEWAY_PORT = [string]$port

    $configText = @"
[server]
bind = "127.0.0.1"

[auth]
token_env = "FERRUM_GATEWAY_TOKEN"

[[providers]]
name = "$name"
kind = "nvidia_nim"
base_url = "http://127.0.0.1:9/v1"
model = "nvidia/selftest-model"
api_key_env = "FERRUM_SELFTEST_UNUSED_KEY_ENV"
timeout_ms = 1000

[routing]
mode = "cloud"
cloud_opt_in = true
"@
    Set-Content -Path (Join-Path $tempRoot "gateway.toml") -Value $configText -Encoding ASCII
    Write-Host "Credential-Selftest: Testname=$name (isoliert, kein echter Schlüssel)"

    # 0. Ensure the test name is not present before starting.
    $before = Invoke-KeyCli -KeyArgs @("key", "list")
    Add-Output "initial-list" $before | Out-Null
    if ($before.ExitCode -ne 0) { $failures.Add("initial key list failed") }
    if ($before.Stdout -match [regex]::Escape($name)) { $failures.Add("test entry already existed before test") }

    # 1. Create via piped stdin (never as argument).
    $create = Invoke-KeyCli -KeyArgs @("key", "set", $name) -StdinText $secretA
    $createText = Add-Output "create" $create
    if ($create.ExitCode -ne 0) { $failures.Add("create failed (exit $($create.ExitCode))") }
    if ($createText -match [regex]::Escape($secretA)) { $failures.Add("create leaked secret A in output") }

    # 2. List shows only name + last 4, never the secret.
    $listA = Invoke-KeyCli -KeyArgs @("key", "list")
    $listAText = Add-Output "list-after-create" $listA
    if ($listA.ExitCode -ne 0) { $failures.Add("list after create failed") }
    if ($listAText -notmatch ([regex]::Escape($name) + "\s+\*{4}" + [regex]::Escape($lastFourA))) { $failures.Add("list after create missing name/last4 A") }
    if ($listAText -match [regex]::Escape($secretA)) { $failures.Add("list leaked secret A") }

    # 3. Load via gateway: /v1/models and /v1/status must report key present/available.
    $gateway = Start-TestGateway -Port $port
    $stateA = Get-ProviderState -Gateway $gateway
    if (-not ($stateA.KeyPresentModels -and $stateA.AvailableModels -and $stateA.KeyPresentStatus -and $stateA.AvailableStatus)) {
        $failures.Add("gateway did not load created test key (models key_present=$($stateA.KeyPresentModels) available=$($stateA.AvailableModels), status key_present=$($stateA.KeyPresentStatus) available=$($stateA.AvailableStatus))")
    }
    Stop-TestGateway -Gateway $gateway

    # 4. Update with a second fake secret; list reflects new last 4 only.
    $update = Invoke-KeyCli -KeyArgs @("key", "set", $name) -StdinText $secretB
    $updateText = Add-Output "update" $update
    if ($update.ExitCode -ne 0) { $failures.Add("update failed (exit $($update.ExitCode))") }
    if ($updateText -match [regex]::Escape($secretB)) { $failures.Add("update leaked secret B in output") }
    $listB = Invoke-KeyCli -KeyArgs @("key", "list")
    $listBText = Add-Output "list-after-update" $listB
    if ($listBText -notmatch ([regex]::Escape($name) + "\s+\*{4}" + [regex]::Escape($lastFourB))) { $failures.Add("list after update missing name/last4 B") }
    if ($listBText -match [regex]::Escape($lastFourA)) { $failures.Add("list after update still shows old last4 A") }
    if ($listBText -match [regex]::Escape($secretA) -or $listBText -match [regex]::Escape($secretB)) { $failures.Add("list leaked secret A/B") }

    # 5. Updated key loads via gateway as well.
    $gateway = Start-TestGateway -Port $port
    $stateB = Get-ProviderState -Gateway $gateway
    if (-not ($stateB.KeyPresentModels -and $stateB.AvailableModels -and $stateB.KeyPresentStatus -and $stateB.AvailableStatus)) {
        $failures.Add("gateway did not load updated test key")
    }
    Stop-TestGateway -Gateway $gateway

    # 6. Remove; list and gateway must report no key.
    $remove = Invoke-KeyCli -KeyArgs @("key", "remove", $name)
    Add-Output "remove" $remove | Out-Null
    if ($remove.ExitCode -ne 0) { $failures.Add("remove failed (exit $($remove.ExitCode))") }
    $listRemoved = Invoke-KeyCli -KeyArgs @("key", "list")
    $listRemovedText = Add-Output "list-after-remove" $listRemoved
    if ($listRemovedText -match [regex]::Escape($name)) { $failures.Add("test entry still listed after remove") }

    $gateway = Start-TestGateway -Port $port
    $stateRemoved = Get-ProviderState -Gateway $gateway
    if ($stateRemoved.KeyPresentModels -or $stateRemoved.AvailableModels -or $stateRemoved.KeyPresentStatus -or $stateRemoved.AvailableStatus) {
        $failures.Add("gateway still reports test key present/available after remove")
    }
    Stop-TestGateway -Gateway $gateway

    # 7. No plaintext fake secret in any file/log/output.
    $scanFiles = @(Get-ChildItem -Path $tempRoot -File -Recurse -ErrorAction SilentlyContinue)
    $scanText = ($outputs -join "`n")
    foreach ($file in $scanFiles) {
        $scanText += "`n" + [string](Get-Content -Path $file.FullName -Raw -ErrorAction SilentlyContinue)
    }
    if ($scanText -match [regex]::Escape($secretA) -or $scanText -match [regex]::Escape($secretB)) {
        $failures.Add("plaintext fake secret found in outputs/logs/temp files")
    }
    if ($scanText -match "nvapi-selftest-FAKE") {
        $failures.Add("fake secret pattern found in outputs/logs/temp files")
    }
} catch {
    $failures.Add("exception: " + $_.Exception.Message)
} finally {
    if ($gateway) { Stop-TestGateway -Gateway $gateway }
    try {
        $cleanup = Invoke-KeyCli -KeyArgs @("key", "remove", $name)
        Add-Output "cleanup-remove" $cleanup | Out-Null
    } catch { }
    try {
        $finalList = Invoke-KeyCli -KeyArgs @("key", "list")
        $finalListText = Add-Output "final-list" $finalList
        if ($finalListText -match [regex]::Escape($name)) { $failures.Add("cleanup failed: test entry still present") }
    } catch {
        $failures.Add("cleanup list failed: " + $_.Exception.Message)
    }
    foreach ($keyName in $oldEnv.Keys) {
        if ($null -eq $oldEnv[$keyName]) {
            Remove-Item "Env:$keyName" -ErrorAction SilentlyContinue
        } else {
            Set-Item "Env:$keyName" $oldEnv[$keyName]
        }
    }
    if (Test-Path $tempRoot) {
        Remove-Item -Recurse -Force $tempRoot -ErrorAction SilentlyContinue
    }
}

if ($failures.Count -gt 0) {
    Write-Host "Credential-Selftest FEHLGESCHLAGEN:"
    foreach ($failure in $failures) { Write-Host "  - $failure" }
    Write-Host "Hinweis: Testeintrag '$name' wurde im finally entfernt; bitte mit 'key list' pruefen."
    exit 1
}
Write-Host "Credential-Selftest OK: Erstellung, Laden, Aktualisierung, Entfernung fuer Testeintrag '$name'."
Write-Host "Kein Klartext in Ausgaben/Logs/Temp-Dateien; Testeintrag entfernt; kein NVIDIA-Aufruf."
exit 0
