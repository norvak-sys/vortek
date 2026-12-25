# FERRUM V06B – Windows Tray (NotifyIcon, PowerShell/WinForms, no installation)
param(
    [string]$ManagerUrl = 'http://127.0.0.1:8791',
    [string]$StopScript = ''
)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

$notify = New-Object System.Windows.Forms.NotifyIcon
$notify.Icon = [System.Drawing.SystemIcons]::Information
$notify.Text = 'FERRUM V06B – Realtime Voice'
$notify.Visible = $true

function Invoke-Manager([string]$path, [hashtable]$body) {
    try {
        $json = if ($body) { $body | ConvertTo-Json -Compress } else { '{}' }
        return Invoke-RestMethod -Uri ($ManagerUrl + $path) -Method Post -ContentType 'application/json' -Body $json -TimeoutSec 8
    } catch { return $null }
}
function Get-State {
    try { return Invoke-RestMethod -Uri ($ManagerUrl + '/api/state') -TimeoutSec 4 } catch { return $null }
}
function Show-Balloon([string]$text) {
    try { $notify.ShowBalloonTip(2500, 'FERRUM V06B', $text, [System.Windows.Forms.ToolTipIcon]::Info) } catch { }
}

$menu = New-Object System.Windows.Forms.ContextMenuStrip
$miStatus = $menu.Items.Add('Status: …')
$miStatus.Enabled = $false
[void]$menu.Items.Add('-')
$miOpen = $menu.Items.Add('FERRUM UI öffnen')
$miMute = $menu.Items.Add('Mikrofon stumm / aktiv')
$miStopTalk = $menu.Items.Add('Ausgabe stoppen (Barge-in)')
[void]$menu.Items.Add('-')
$miQuality = $menu.Items.Add('Modus: QUALITY')
$miBalanced = $menu.Items.Add('Modus: BALANCED')
$miGaming = $menu.Items.Add('Modus: GAMING')
$miEco = $menu.Items.Add('Modus: ECO')
[void]$menu.Items.Add('-')
$miWake = $menu.Items.Add('Wake Word an/aus')
$miHands = $menu.Items.Add('Freihändig an/aus')
[void]$menu.Items.Add('-')
$miExit = $menu.Items.Add('FERRUM V06B beenden')

$miOpen.Add_Click({ try { Start-Process $ManagerUrl } catch { } })
$miStopTalk.Add_Click({ $null = Invoke-Manager '/api/control' @{ action = 'interrupt' }; Show-Balloon 'Ausgabe gestoppt.' })
$miMute.Add_Click({
    $st = Get-State
    $muted = [bool]($st.engine.status.muted)
    $r = Invoke-Manager '/api/control' @{ action = 'mute'; muted = (-not $muted) }
    Show-Balloon $(if (-not $muted) { 'Mikrofon stumm.' } else { 'Mikrofon aktiv.' })
})
$miQuality.Add_Click({ $null = Invoke-Manager '/api/mode' @{ mode = 'quality' }; Show-Balloon 'Modus QUALITY (Qwen3-TTS 1.7B).' })
$miBalanced.Add_Click({ $null = Invoke-Manager '/api/mode' @{ mode = 'balanced' }; Show-Balloon 'Modus BALANCED (Qwen3-TTS 0.6B).' })
$miGaming.Add_Click({ $null = Invoke-Manager '/api/mode' @{ mode = 'gaming' }; Show-Balloon 'Modus GAMING (PocketTTS CPU, GPU-Modelle entladen).' })
$miEco.Add_Click({ $null = Invoke-Manager '/api/mode' @{ mode = 'eco' }; Show-Balloon 'Modus ECO (CPU, sparsam).' })
$miWake.Add_Click({
    $st = Get-State; if (-not $st) { return }
    $now = [bool]($st.manager.wake_enabled)
    $null = Invoke-Manager '/api/control' @{ action = 'wake'; enabled = (-not $now) }
    Show-Balloon $(if (-not $now) { 'Wake Word aktiv.' } else { 'Wake Word aus.' })
})
$miHands.Add_Click({
    $st = Get-State; if (-not $st) { return }
    $now = [bool]($st.manager.hands_free)
    $null = Invoke-Manager '/api/control' @{ action = 'hands_free'; enabled = (-not $now) }
    Show-Balloon $(if (-not $now) { 'Freihändig aktiv.' } else { 'Freihändig aus.' })
})
$miExit.Add_Click({
    $notify.Visible = $false
    $notify.Dispose()
    [System.Windows.Forms.Application]::Exit()
    if ($StopScript -and (Test-Path -LiteralPath $StopScript)) { & $StopScript }
})
$notify.ContextMenuStrip = $menu
$notify.Add_DoubleClick({ try { Start-Process $ManagerUrl } catch { } })

$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 3000
$timer.Add_Tick({
    $st = Get-State
    if (-not $st) { $notify.Text = 'FERRUM V06B – Engine getrennt'; $miStatus.Text = 'Status: getrennt'; return }
    $voiceState = if ($st.engine.status) { $st.engine.status.state } else { '?' }
    $mode = $st.manager.active_mode
    $profile = $st.manager.active_profile_id
    $notify.Text = "FERRUM V06B – $voiceState / $mode"
    $miStatus.Text = "Status: $voiceState · $mode · $profile"
    $miWake.Checked = [bool]($st.manager.wake_enabled)
    $miHands.Checked = [bool]($st.manager.hands_free)
    $miQuality.Checked = ($mode -eq 'quality')
    $miBalanced.Checked = ($mode -eq 'balanced')
    $miGaming.Checked = ($mode -eq 'gaming')
    $miEco.Checked = ($mode -eq 'eco')
    $miMute.Checked = [bool]($st.engine.status.muted)
})
$timer.Start()
Show-Balloon 'FERRUM V06B läuft. Doppelklick öffnet die Steuerung.'
[System.Windows.Forms.Application]::Run()
