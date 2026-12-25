#requires -Version 7.0
# FERRUM V04 · HUMAN VOICE – isolierte Testinstanz fuer die persoenliche Abnahme.
# Eigene Ports (Gateway 18790, Voice 8789), eigener Laufzeitpfad (~/.ferrum/v04),
# eigene Logs. Die laufende E04-Instanz (18787/8788) und Prozesse auf 8787/3000
# bleiben unberuehrt.
#
# Beispiele:
#   .\scripts\start-v04.ps1 -PerformanceProfile balanced -VoiceProfile auto
#   .\scripts\start-v04.ps1 -PerformanceProfile quality -VoiceProfile qwen_ryan
#   .\scripts\start-v04.ps1 -Stop
[CmdletBinding()]
param(
    [ValidateSet('quality','balanced','gaming','eco')][string]$PerformanceProfile = 'balanced',
    [string]$VoiceProfile = 'auto',
    [ValidateRange(1024, 65535)][int]$GatewayPort = 18790,
    [ValidateRange(1024, 65535)][int]$VoicePort = 8789,
    [string]$InputDevice = '',
    [string]$OutputDevice = '',
    [ValidateSet('LOCAL','HYBRID','ECO','GAMING','OFFLINE')][string]$Mode = 'HYBRID',
    [ValidateSet('local','balanced','prefer-online')][string]$Policy = 'balanced',
    [switch]$NoPersonal,
    [switch]$NoVoice,
    [switch]$NoBrowser,
    [switch]$Build,
    [switch]$Stop
)
$ErrorActionPreference = 'Stop'

# Isolierter Laufzeitpfad und gemeinsamer Modellordner (v04 liegt neben v01).
$env:FERRUM_RUNTIME_DIR = Join-Path $env:USERPROFILE '.ferrum\v04'
if (-not $env:FERRUM_MODELS_DIR) {
    $env:FERRUM_MODELS_DIR = Join-Path $env:USERPROFILE '.ferrum\models\v01'
}
$starter = Join-Path $PSScriptRoot 'start-ferrum.ps1'
$startArgs = @{
    GatewayPort = $GatewayPort
    VoicePort = $VoicePort
    Mode = $Mode
    Policy = $Policy
    PerformanceProfile = $PerformanceProfile
    VoiceProfile = $VoiceProfile
}
if ($InputDevice) { $startArgs.InputDevice = $InputDevice }
if ($OutputDevice) { $startArgs.OutputDevice = $OutputDevice }
if ($NoPersonal) { $startArgs.NoPersonal = $true }
if ($NoVoice) { $startArgs.NoVoice = $true }
if ($NoBrowser) { $startArgs.NoBrowser = $true }
if ($Build) { $startArgs.Build = $true }
if ($Stop) { $startArgs.Stop = $true }

if ($Stop) {
    Write-Host "Beende V04-Testinstanz (Runtime $($env:FERRUM_RUNTIME_DIR), Ports $GatewayPort/$VoicePort) ..."
} else {
    Write-Host "Starte V04-Testinstanz: Gateway http://127.0.0.1:$GatewayPort/ · Voice http://127.0.0.1:$VoicePort · Stimme $VoiceProfile · Performance $PerformanceProfile"
    Write-Host "Runtime: $($env:FERRUM_RUNTIME_DIR)"
}
& $starter @startArgs
exit $LASTEXITCODE
