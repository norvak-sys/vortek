# FERRUM gateway - secure interactive NVIDIA key setup for the owner.
#
# The key is NEVER accepted as a script/CLI argument and is never printed,
# logged or written to shell history by this script. By default the binary
# asks twice on the console with hidden input (no echo), compares both entries
# and prints only a length/prefix summary. On Windows the key is stored in the
# Windows Credential Manager (user-bound, DPAPI-protected).
#
# Usage (from anywhere):
#   powershell -ExecutionPolicy Bypass -File .\scripts\setup-nvidia-key.ps1
#   powershell -ExecutionPolicy Bypass -File .\scripts\setup-nvidia-key.ps1 -List
#   powershell -ExecutionPolicy Bypass -File .\scripts\setup-nvidia-key.ps1 -Remove
#   powershell -ExecutionPolicy Bypass -File .\scripts\setup-nvidia-key.ps1 -FromClipboard
#   powershell -ExecutionPolicy Bypass -File .\scripts\setup-nvidia-key.ps1 -Name my-provider
#   ... -GatewayExe "C:\path\to\ferrum-gateway.exe"
param(
    [string]$GatewayExe = "",
    [string]$Name = "nvidia-nim",
    [switch]$List,
    [switch]$Remove,
    [switch]$FromClipboard
)
$ErrorActionPreference = "Stop"

# German messages must display correctly in Windows PowerShell 5.1 and PowerShell 7.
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
        $scriptRoot = $PSScriptRoot
        $coreRoot = Split-Path -Parent $scriptRoot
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
        Write-Host "Bitte in ferrum-core offline/locked bauen:"
        Write-Host "  `$env:CARGO_TARGET_DIR='C:\Users\USERNAME\Projekte\NORVAK\target-nvidia-provider'; cargo build --offline --locked --release -p ferrum-gateway --bin ferrum-gateway"
        return $null
    }
    return (Resolve-Path $exe).Path
}

$exe = Resolve-GatewayExe -Explicit $GatewayExe
if ($null -eq $exe) { exit 1 }
Write-Host "Gateway-Binary: $exe"
if (-not ($Name -match '^[a-z0-9][a-z0-9._-]{0,63}$')) {
    Write-Host "Ungültiger Provider-Name '$Name' (erlaubt: Kleinbuchstaben, Ziffern, . _ -, max. 64 Zeichen)."
    exit 2
}

if ($List) {
    & $exe key list
    exit $LASTEXITCODE
}
if ($Remove) {
    & $exe key remove $Name
    exit $LASTEXITCODE
}

if ($FromClipboard) {
    $secret = ""
    try { $secret = [string](Get-Clipboard -Raw) } catch { }
    if ([string]::IsNullOrWhiteSpace($secret)) {
        Write-Host "Zwischenablage ist leer; nichts gespeichert."
        exit 2
    }
    $secret = $secret.Trim()
    if ($secret -match '[\s\x00-\x1f]') {
        Write-Host "Zwischenablage enthält Leer- oder Steuerzeichen; nichts gespeichert."
        exit 2
    }
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $exe
    $psi.Arguments = "key set $Name"
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = $script:Utf8NoBom
    $psi.StandardErrorEncoding = $script:Utf8NoBom
    $proc = [System.Diagnostics.Process]::Start($psi)
    try {
        $outTask = $proc.StandardOutput.ReadToEndAsync()
        $errTask = $proc.StandardError.ReadToEndAsync()
        $proc.StandardInput.WriteLine($secret)
        $proc.StandardInput.Close()
        $proc.WaitForExit()
        $stdout = $outTask.Result
        $stderr = $errTask.Result
        if ($stdout) { Write-Host $stdout.TrimEnd() }
        if ($stderr) { Write-Host $stderr.TrimEnd() }
        $code = $proc.ExitCode
    } finally {
        # Best effort: clear the clipboard after the key was consumed.
        try { Set-Clipboard -Value " " } catch { }
        $secret = $null
    }
    exit $code
}

# Recommended path: hidden console input twice (binary validates, compares and
# stores the key). PowerShell only starts the process; the key never appears in
# arguments, variables, logs or history.
& $exe key set $Name
exit $LASTEXITCODE
