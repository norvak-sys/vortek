# FERRUM V06B - kontrolliertes Beenden (Engine, Sidecars, Manager, Tray, optional Gateway)
# B02.11: Every process is verified by recorded PID + start time + command line
# marker before it is stopped. No name-only or command-line-only sweep exists.
# HF04 shutdown fix: accept DateTime objects from ConvertFrom-Json (PowerShell 7),
# preserve session.json and write failure evidence when shutdown is incomplete,
# and require all recorded session ports to be free before reporting success.
param([switch]$Quiet, [switch]$SelfTest)
$ErrorActionPreference = 'Stop'

function ConvertTo-UtcDateTime {
    param($Value)
    if ($null -eq $Value) { throw 'Startzeit fehlt' }
    if ($Value -is [datetimeoffset]) { return $Value.UtcDateTime }
    if ($Value -is [datetime]) {
        $dt = [datetime]$Value
        if ($dt.Kind -eq [DateTimeKind]::Unspecified) { throw 'Startzeit ohne Zeitzone' }
        return $dt.ToUniversalTime()
    }
    $text = ([string]$Value).Trim()
    if (-not $text) { throw 'Startzeit fehlt' }
    if ($text -notmatch '(Z|[+-]\d{2}:\d{2})$') { throw "Startzeit ohne Zeitzone: $text" }
    $parsed = [datetime]::Parse($text, [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::RoundtripKind)
    return $parsed.ToUniversalTime()
}

function Format-UtcDateTime {
    param($Value)
    if ($null -eq $Value) { return $null }
    try { return (ConvertTo-UtcDateTime $Value).ToString('o') } catch { return [string]$Value }
}

function Test-IsConhostName {
    param([string]$Name)
    return ($Name.Trim().ToLowerInvariant() -eq 'conhost.exe')
}

# The identity carries an open process handle. While it is open Windows cannot give this PID to
# another process, so what is checked here is exactly what a later stop through the same handle hits.
# $null: no such process. Pinned = $null: it exists but cannot be opened, so it is never stopped.
function Get-ProcessIdentity([int]$ProcessId) {
    $pin = Open-PinnedProcess $ProcessId
    if (-not $pin) { return $null }
    $proc = $pin.Process
    $cim = Get-CimInstance Win32_Process -Filter "ProcessId=$ProcessId" -ErrorAction SilentlyContinue
    $startUtc = $null
    $name = ''
    $path = ''
    try { $startUtc = $proc.StartTime.ToUniversalTime() } catch { }
    try { $name = [string]$proc.ProcessName } catch { }
    try { $path = [string]$proc.Path } catch { }
    if (-not $path -and $cim) { $path = [string]$cim.ExecutablePath }
    return [pscustomobject]@{
        ProcessId = $ProcessId
        StartUtc = if ($pin.Pinned) { $startUtc } else { $null }
        CommandLine = if ($cim) { [string]$cim.CommandLine } else { '' }
        Name = $name
        Path = $path
        ParentProcessId = if ($cim) { [int]$cim.ParentProcessId } else { $null }
        Pinned = if ($pin.Pinned) { $proc } else { $null }
    }
}

function Get-IdentityEvaluation {
    param($Info, $ExpectedStartUtc, [string[]]$Markers, [int]$ExpectedPid = 0)
    $reasons = New-Object System.Collections.ArrayList
    $missingMarkers = New-Object System.Collections.ArrayList
    $expectedDt = $null
    $actualUtc = $null
    $deltaSeconds = $null
    if (-not $Info) {
        [void]$reasons.Add('Prozess nicht gefunden')
        return [pscustomobject]@{
            Matches = $false
            Reasons = @($reasons)
            ExpectedStartUtc = $null
            ActualStartUtc = $null
            DeltaSeconds = $null
            MissingMarkers = @()
        }
    }
    if ($ExpectedPid -and [int]$Info.ProcessId -ne [int]$ExpectedPid) {
        [void]$reasons.Add("PID weicht ab: erwartet $ExpectedPid, tatsaechlich $($Info.ProcessId)")
    }
    if ($Info.StartUtc -is [datetime]) {
        $actualUtc = ([datetime]$Info.StartUtc).ToUniversalTime()
    } elseif ($Info.StartUtc) {
        try { $actualUtc = ConvertTo-UtcDateTime $Info.StartUtc } catch { }
    }
    try {
        $expectedDt = ConvertTo-UtcDateTime $ExpectedStartUtc
    } catch {
        [void]$reasons.Add("Startzeit ungueltig: $($_.Exception.Message)")
    }
    if ($expectedDt) {
        if (-not $actualUtc) {
            [void]$reasons.Add('Startzeit des Prozesses nicht lesbar')
        } else {
            $deltaSeconds = [Math]::Round(($actualUtc - $expectedDt).TotalSeconds, 3)
            if ([Math]::Abs($deltaSeconds) -gt 2) {
                [void]$reasons.Add("Startzeit weicht ab: erwartet $($expectedDt.ToString('o')), tatsaechlich $($actualUtc.ToString('o')), Delta $deltaSeconds s (> 2 s)")
            }
        }
    }
    $commandLine = ([string]$Info.CommandLine).Replace('/', '\')
    foreach ($marker in @($Markers)) {
        if ($null -ne $marker -and [string]$marker -ne '') {
            $needle = ([string]$marker).Replace('/', '\')
            if ($commandLine.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase) -lt 0) {
                [void]$reasons.Add("Commandline-Marker fehlt: $marker")
                [void]$missingMarkers.Add([string]$marker)
            }
        }
    }
    $expectedText = $null
    if ($expectedDt) { $expectedText = $expectedDt.ToString('o') } elseif ($null -ne $ExpectedStartUtc) { $expectedText = [string]$ExpectedStartUtc }
    $actualText = $null
    if ($actualUtc) { $actualText = $actualUtc.ToString('o') }
    return [pscustomobject]@{
        Matches = ($reasons.Count -eq 0)
        Reasons = @($reasons)
        ExpectedStartUtc = $expectedText
        ActualStartUtc = $actualText
        DeltaSeconds = $deltaSeconds
        MissingMarkers = @($missingMarkers)
    }
}

function Test-ProcessIdentity {
    param($Info, $ExpectedStartUtc, [string[]]$Markers)
    return (Get-IdentityEvaluation -Info $Info -ExpectedStartUtc $ExpectedStartUtc -Markers $Markers).Matches
}

. (Join-Path $PSScriptRoot 'process-tree.ps1')

# A recorded sidecar entry that cannot be our process any more is not a shutdown failure.
# Sessions written before the tree fix may list unrelated processes.
function Get-SidecarDisposition {
    param($Info, $RecordedStartUtc, $EngineStartUtc)
    if (-not $Info) { return 'absent' }
    try {
        $recorded = ConvertTo-UtcDateTime $RecordedStartUtc
        if ($EngineStartUtc -and $recorded -lt (ConvertTo-UtcDateTime $EngineStartUtc).AddSeconds(-1)) { return 'not-a-descendant' }
        if ($Info.StartUtc -and [Math]::Abs((([datetime]$Info.StartUtc).ToUniversalTime() - $recorded).TotalSeconds) -gt 2) { return 'pid-reused' }
    } catch { }
    return 'check'
}

function Get-TreeSnapshot {
    param($RootInfo, $Descendants)
    $nodes = New-Object System.Collections.ArrayList
    if ($RootInfo) {
        [void]$nodes.Add([pscustomobject]@{
            role = 'root'
            processId = [int]$RootInfo.ProcessId
            parentProcessId = $RootInfo.ParentProcessId
            depth = 0
            name = [string]$RootInfo.Name
            path = [string]$RootInfo.Path
            commandLine = [string]$RootInfo.CommandLine
            startUtc = Format-UtcDateTime $RootInfo.StartUtc
        })
    }
    foreach ($d in @($Descendants | Sort-Object Depth, ProcessId)) {
        $created = $null
        if ($d.CreationDate) {
            try { $created = ([datetime]$d.CreationDate).ToUniversalTime().ToString('o') } catch { $created = [string]$d.CreationDate }
        }
        [void]$nodes.Add([pscustomobject]@{
            role = 'descendant'
            processId = [int]$d.ProcessId
            parentProcessId = [int]$d.ParentProcessId
            depth = [int]$d.Depth
            name = [string]$d.Name
            path = [string]$d.ExecutablePath
            commandLine = [string]$d.CommandLine
            startUtc = $created
        })
    }
    return $nodes
}

function Get-AudioCppPort {
    param($Session)
    if ($Session.audioCppPort) {
        try {
            $explicit = [int]$Session.audioCppPort
            if ($explicit -gt 0 -and $explicit -le 65535) { return $explicit }
        } catch { }
    }
    if ($env:FERRUM_AUDIO_PORTS) {
        try {
            $parsed = $env:FERRUM_AUDIO_PORTS | ConvertFrom-Json
            if ($parsed.cuda) { return [int]$parsed.cuda }
            $first = @($parsed.PSObject.Properties)[0]
            if ($first -and $first.Value) { return [int]$first.Value }
        } catch { }
    }
    return 8801
}

function Get-SessionPorts {
    param($Session)
    $ports = New-Object System.Collections.ArrayList
    if ($Session.port) { [void]$ports.Add([int]$Session.port) }
    if ($Session.managerPort) { [void]$ports.Add([int]$Session.managerPort) }
    $gatewayPort = 0
    if ($Session.gatewayPort) {
        try { $gatewayPort = [int]$Session.gatewayPort } catch { }
    }
    if (-not $gatewayPort -and $Session.gatewayUrl) {
        if ([string]$Session.gatewayUrl -match '^http://(?:127\.0\.0\.1|localhost):(\d+)') { $gatewayPort = [int]$Matches[1] }
    }
    if (-not $gatewayPort -and $Session.gatewayPid) { $gatewayPort = 19887 }
    if ($gatewayPort -gt 0 -and ($Session.gatewayPid -or $Session.gatewayPort -or $Session.gatewayOwned)) {
        [void]$ports.Add($gatewayPort)
    }
    if ($Session.enginePid -or $Session.workRoot -or $Session.version -eq 'v06b') {
        [void]$ports.Add((Get-AudioCppPort -Session $Session))
    }
    $out = @($ports | Where-Object { $_ -gt 0 -and $_ -le 65535 } | Select-Object -Unique)
    return $out
}

function Get-PortStates {
    param([int[]]$Ports)
    $out = New-Object System.Collections.ArrayList
    try {
        # Query all listening TCP sockets once. Get-NetTCPConnection -LocalPort
        # raises a terminating error when a port has no listener, which must
        # mean "free", not "check failed".
        $all = @(Get-NetTCPConnection -State Listen -ErrorAction Stop)
        foreach ($port in @($Ports)) {
            $listeners = New-Object System.Collections.ArrayList
            foreach ($c in @($all | Where-Object { [int]$_.LocalPort -eq [int]$port })) {
                $ownerName = $null
                $ownerPath = ''
                try {
                    $proc = Get-Process -Id ([int]$c.OwningProcess) -ErrorAction Stop
                    $ownerName = $proc.ProcessName
                    try { $ownerPath = [string]$proc.Path } catch { }
                } catch { }
                [void]$listeners.Add([pscustomobject]@{
                    port = [int]$port
                    localAddress = [string]$c.LocalAddress
                    localPort = [int]$c.LocalPort
                    state = [string]$c.State
                    owningProcess = [int]$c.OwningProcess
                    processName = $ownerName
                    path = $ownerPath
                })
            }
            [void]$out.Add([pscustomobject]@{ port = [int]$port; checkError = $null; listeners = @($listeners) })
        }
    } catch {
        $out = New-Object System.Collections.ArrayList
        foreach ($port in @($Ports)) {
            [void]$out.Add([pscustomobject]@{ port = [int]$port; checkError = $_.Exception.Message; listeners = @() })
        }
    }
    return $out
}

function Test-PortStateSatisfied {
    param($PortStates)
    $list = @($PortStates)
    if ($list.Count -eq 0) { return $false }
    foreach ($state in $list) {
        if (-not $state) { return $false }
        if ($state.checkError) { return $false }
        if (@($state.listeners).Count -gt 0) { return $false }
    }
    return $true
}

# Stops the process behind the verified handle. The PID is only used to name it in messages.
function Stop-VerifiedProcess($Info, [string]$Label) {
    $id = [int]$Info.ProcessId
    $result = Stop-PinnedProcess $Info.Pinned
    if ($result -eq 'exited') { return $true }   # ended on its own after the check
    if ($result -eq 'stopped') {
        $script:killed += "$Label=$id"
        return $true
    }
    $script:warnings += "$Label=$id konnte nicht beendet werden: $result"
    $script:shutdownFailed = $true
    return $false
}

function Test-NewDescendantIdentity {
    param($Info, $Observed, [string[]]$Markers, [string[]]$AlternateMarkers = @())
    if (-not $Info -or -not $Observed) { return $false }
    if ($null -ne $Info.ParentProcessId -and [int]$Info.ParentProcessId -ne [int]$Observed.ParentProcessId) { return $false }
    $created = $null
    if ($Observed.CreationDate) {
        try { $created = ([datetime]$Observed.CreationDate).ToUniversalTime() } catch { $created = $null }
    }
    if (-not $created) { return $false }
    if (Test-ProcessIdentity $Info $created $Markers) { return $true }
    if (@($AlternateMarkers).Count -gt 0 -and (Test-ProcessIdentity $Info $created $AlternateMarkers)) { return $true }
    return $false
}

function Stop-RecoveredDescendants {
    param([int]$RootProcessId, [string[]]$Markers, [string[]]$AlternateMarkers = @(), [string]$RootLabel, $RootStartUtc = $null)
    $actions = New-Object System.Collections.ArrayList
    try {
        $remaining = @(Get-DescendantProcesses -RootProcessId $RootProcessId -RootStartUtc $RootStartUtc)
    } catch {
        return [pscustomobject]@{ Ok = $false; Error = "descendant recheck after root stop failed: $($_.Exception.Message)"; Actions = @() }
    }
    $ok = $true
    foreach ($d in ($remaining | Sort-Object Depth -Descending)) {
        if (Test-IsConhostName ([string]$d.Name)) {
            [void]$actions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; action = 'skipped-conhost' })
            continue
        }
        $info = Get-ProcessIdentity -ProcessId ([int]$d.ProcessId)
        if (-not $info) {
            [void]$actions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; action = 'absent' })
            continue
        }
        if (-not (Test-NewDescendantIdentity -Info $info -Observed $d -Markers $Markers -AlternateMarkers $AlternateMarkers)) {
            # A short-lived helper may be exiting on its own. Only one that stays is a failure; it is never stopped.
            $exited = $false
            for ($i = 0; $i -lt 10 -and -not $exited; $i++) {
                Start-Sleep -Milliseconds 200
                $exited = -not (Get-ProcessIdentity -ProcessId ([int]$d.ProcessId))
            }
            if ($exited) {
                [void]$actions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; action = 'absent' })
                continue
            }
            $ok = $false
            $script:warnings += "$RootLabel-Nachfahre $($d.ProcessId) nach Root-Stop nicht verifiziert; nicht beendet"
            [void]$actions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; action = 'identity-mismatch'; commandLine = [string]$info.CommandLine; path = [string]$info.Path })
            continue
        }
        $label = if ($d.CommandLine -match 'audiocpp_server(\.exe)?') { 'recovered-audiocpp-server' }
                 elseif ($d.CommandLine -match 'audio_cpp_worker\.py') { 'recovered-audiocpp-sidecar' }
                 elseif ($d.CommandLine -match 'wake_worker\.py') { 'recovered-wake-worker' }
                 elseif ($d.CommandLine -match 'local_voice\.py') { 'recovered-local-voice' }
                 else { "recovered-$RootLabel-child" }
        $stopped = Stop-VerifiedProcess $info $label
        if (-not $stopped) { $ok = $false }
        [void]$actions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; label = $label; action = if ($stopped) { 'stopped' } else { 'stop-failed' } })
    }
    return [pscustomobject]@{
        Ok = $ok
        Error = if ($ok) { $null } else { 'recovered descendants not fully stopped or verified' }
        Actions = @($actions)
    }
}

function Test-TreeReadyForRootStop {
    param($ChildActions)
    # New descendants are not killed by Stop-Process on the root; they are
    # verified and stopped after the root has exited. Only a failed or
    # identity-mismatched original child blocks the root stop.
    foreach ($child in @($ChildActions)) {
        if ($child -and ($child.action -eq 'identity-mismatch' -or $child.action -eq 'stop-failed')) { return $false }
    }
    return $true
}

function Stop-ProcessTree {
    param([int]$RootProcessId, $ExpectedStartUtc, [string[]]$Markers, [string]$RootLabel, [string]$ExpectedPath = '', [string[]]$PostStopMarkers = @(), [string[]]$PostStopAlternateMarkers = @())
    $rootInfo = Get-ProcessIdentity -ProcessId $RootProcessId
    $descendants = @()
    if ($rootInfo) { $descendants = @(Get-DescendantProcesses -RootProcessId $RootProcessId) }
    $report = [ordered]@{
        label = $RootLabel
        kind = 'process-tree'
        pid = $RootProcessId
        expectedStartUtc = Format-UtcDateTime $ExpectedStartUtc
        expectedMarkers = @($Markers)
        expectedPath = $ExpectedPath
        existed = [bool]$rootInfo
        identity = $null
        actual = $null
        hierarchy = @(Get-TreeSnapshot -RootInfo $rootInfo -Descendants $descendants)
        childActions = @()
        postRootActions = @()
        postRootError = $null
        action = 'pending'
        stopError = $null
    }
    if (-not $rootInfo) {
        $report.action = 'absent'
        [void]$script:targetReports.Add([pscustomobject]$report)
        return
    }
    $eval = Get-IdentityEvaluation -Info $rootInfo -ExpectedStartUtc $ExpectedStartUtc -Markers $Markers -ExpectedPid $RootProcessId
    $report.identity = [pscustomobject]@{
        matches = $eval.Matches
        reasons = @($eval.Reasons)
        expectedStartUtc = $eval.ExpectedStartUtc
        actualStartUtc = $eval.ActualStartUtc
        deltaSeconds = $eval.DeltaSeconds
        missingMarkers = @($eval.MissingMarkers)
    }
    $report.actual = [pscustomobject]@{
        processId = [int]$rootInfo.ProcessId
        parentProcessId = $rootInfo.ParentProcessId
        name = [string]$rootInfo.Name
        path = [string]$rootInfo.Path
        commandLine = [string]$rootInfo.CommandLine
        startUtc = Format-UtcDateTime $rootInfo.StartUtc
    }
    if (-not $eval.Matches) {
        $script:warnings += "$RootLabel=$RootProcessId Identitaet passt nicht; nicht beendet"
        $script:shutdownFailed = $true
        $report.action = 'identity-mismatch'
        [void]$script:targetReports.Add([pscustomobject]$report)
        return
    }
    $report.action = 'verified-stopping'
    $childActions = New-Object System.Collections.ArrayList
    foreach ($d in ($descendants | Sort-Object Depth -Descending)) {
        if (Test-IsConhostName ([string]$d.Name)) {
            [void]$childActions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; action = 'skipped-conhost' })
            continue
        }
        $info = Get-ProcessIdentity -ProcessId ([int]$d.ProcessId)
        if (-not $info) {
            [void]$childActions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; action = 'absent' })
            continue
        }
        $startUtc = $null
        if ($d.CreationDate) {
            try { $startUtc = ([datetime]$d.CreationDate).ToUniversalTime() } catch { }
        }
        $problem = $null
        if (-not $info.Pinned) {
            $problem = 'Prozess nicht zu oeffnen, Identitaet ungeklaert'
        } elseif (-not $startUtc -or [Math]::Abs(($info.StartUtc - $startUtc).TotalSeconds) -gt 2) {
            $problem = 'Erstellungszeit weicht ab'
        } elseif ($null -ne $info.ParentProcessId -and [int]$info.ParentProcessId -ne [int]$d.ParentProcessId) {
            $problem = "Eltern-PID weicht ab: erwartet $($d.ParentProcessId), tatsaechlich $($info.ParentProcessId)"
        }
        if ($problem) {
            $script:warnings += "$RootLabel-Kindprozess $($d.ProcessId) Identitaet geaendert; nicht beendet ($problem)"
            $script:shutdownFailed = $true
            [void]$childActions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; action = 'identity-mismatch'; reason = $problem; commandLine = [string]$info.CommandLine; path = [string]$info.Path })
            continue
        }
        $label = if ($d.CommandLine -match 'audiocpp_server\.exe') { 'audiocpp-server' }
                 elseif ($d.CommandLine -match 'audio_cpp_worker\.py') { 'audiocpp-sidecar' }
                 elseif ($d.CommandLine -match 'wake_worker\.py') { 'wake-worker' }
                 elseif ($d.CommandLine -match 'local_voice\.py') { 'local-voice' }
                 else { "$RootLabel-child" }
        $stopped = Stop-VerifiedProcess $info $label
        [void]$childActions.Add([pscustomobject]@{ pid = [int]$d.ProcessId; depth = [int]$d.Depth; label = $label; action = if ($stopped) { 'stopped' } else { 'stop-failed' } })
    }
    $report.childActions = @($childActions)
    $remainingDescendants = @()
    try {
        $remainingDescendants = @(Get-DescendantProcesses -RootProcessId $RootProcessId -RootStartUtc $rootInfo.StartUtc)
    } catch {
        $script:shutdownFailed = $true
        $script:warnings += "$RootLabel=$RootProcessId Nachfahren vor Root-Stop nicht pruefbar; Root nicht beendet: $($_.Exception.Message)"
        $report.action = 'children-not-verified'
        $report.stopError = "descendant recheck failed: $($_.Exception.Message)"
        [void]$script:targetReports.Add([pscustomobject]$report)
        return
    }
    if (-not (Test-TreeReadyForRootStop -ChildActions @($childActions))) {
        $script:shutdownFailed = $true
        $script:warnings += "$RootLabel=$RootProcessId nicht beendet: Nachfahren nicht vollstaendig verifiziert/beendet"
        $report.action = 'children-not-verified'
        $report.stopError = "remaining or unverified descendants: $((@($remainingDescendants | ForEach-Object { $_.ProcessId }) -join ', '))"
        [void]$script:targetReports.Add([pscustomobject]$report)
        return
    }
    $rootAgain = $null
    $rootMatches = $false
    for ($attempt = 0; $attempt -lt 6; $attempt++) {
        $rootAgain = Get-ProcessIdentity -ProcessId $RootProcessId
        if (-not $rootAgain) { break }
        if (Test-ProcessIdentity $rootAgain $ExpectedStartUtc $Markers) { $rootMatches = $true; break }
        Start-Sleep -Milliseconds 200
    }
    $rootGone = $false
    if (-not $rootAgain) {
        # Launcher wrapper exited after its verified child tree ended.
        $script:killed += "$RootLabel=$RootProcessId"
        $report.action = 'stopped'
        $rootGone = $true
    } elseif ($rootMatches) {
        # Stop only the re-verified root process; no taskkill /T, so no
        # unverified or newly spawned descendant can be terminated.
        $rootResult = Stop-PinnedProcess $rootAgain.Pinned
        if ($rootResult -ne 'stopped' -and $rootResult -ne 'exited') {
            $script:warnings += "$RootLabel=$RootProcessId konnte nicht beendet werden: $rootResult"
            $script:shutdownFailed = $true
            $report.action = 'stop-failed'
            $report.stopError = $rootResult
        } else {
            $script:killed += "$RootLabel=$RootProcessId"
            $report.action = 'stopped'
            $rootGone = $true
        }
    } else {
        $script:warnings += "$RootLabel=$RootProcessId Identitaet vor dem Beenden geaendert; nicht beendet"
        $script:shutdownFailed = $true
        $report.action = 'identity-mismatch-before-stop'
    }
    if ($rootGone) {
        $effectivePostMarkers = if (@($PostStopMarkers).Count -gt 0) { @($PostStopMarkers) } else { @($Markers) }
        $postResult = Stop-RecoveredDescendants -RootProcessId $RootProcessId -Markers $effectivePostMarkers -AlternateMarkers $PostStopAlternateMarkers -RootLabel $RootLabel -RootStartUtc $rootInfo.StartUtc
        $report.postRootActions = @($postResult.Actions)
        $report.postRootError = $postResult.Error
        if (-not $postResult.Ok) {
            $script:shutdownFailed = $true
            $script:warnings += "$RootLabel=$RootProcessId Nachfahren nach Root-Stop nicht vollstaendig bereinigt"
            $report.action = 'stopped-descendant-issues'
        }
    }
    [void]$script:targetReports.Add([pscustomobject]$report)
}

function Convert-SessionForReport {
    param($Session)
    $out = [ordered]@{}
    foreach ($prop in $Session.PSObject.Properties) {
        $name = $prop.Name
        $value = $prop.Value
        if ($name -match '(StartUtc|startedAt)$') {
            $out[$name] = Format-UtcDateTime $value
        } elseif ($name -eq 'sidecars') {
            $sidecars = @()
            foreach ($sidecar in @($value)) {
                $entry = [ordered]@{}
                foreach ($sp in $sidecar.PSObject.Properties) {
                    if ($sp.Name -match 'startedUtc$') { $entry[$sp.Name] = Format-UtcDateTime $sp.Value }
                    else { $entry[$sp.Name] = $sp.Value }
                }
                $sidecars += [pscustomobject]$entry
            }
            $out[$name] = $sidecars
        } elseif ($value -is [datetime]) {
            $out[$name] = Format-UtcDateTime $value
        } else {
            $out[$name] = $value
        }
    }
    return [pscustomobject]$out
}

if ($SelfTest) {
    function Assert-StopTest {
        param([bool]$Condition, [string]$Name)
        if ($Condition) { $script:passed++ } else { $script:failed++; Write-Host "SELFTEST FAIL: $Name" -ForegroundColor Red }
    }
    $script:passed = 0
    $script:failed = 0
    $cmd = '"C:\Work\voice-engine\target\release\ferrum-voice.exe" --config "C:\Users\USERNAME\.ferrum\v06b\voice-v06b.runtime.toml"'
    $actualStart = [datetime]::Parse('2026-12-19T16:26:05.1234567Z', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::RoundtripKind).ToUniversalTime()
    $info = [pscustomobject]@{ ProcessId = 4242; StartUtc = $actualStart; CommandLine = $cmd; Name = 'ferrum-voice'; Path = 'C:\Work\voice-engine\target\release\ferrum-voice.exe' }
    $markers = @('C:/Work', 'C:/Users/USERNAME/.ferrum/v06b/voice-v06b.runtime.toml')
    $json = '{"engineStartUtc":"2026-12-19T16:26:05.1234567Z"}'
    $parsedSession = $json | ConvertFrom-Json
    Assert-StopTest (Test-ProcessIdentity $info $parsedSession.engineStartUtc $markers) 'ConvertFrom-Json DateTime/string from JSON'
    Assert-StopTest (Test-ProcessIdentity $info '2026-12-19T16:26:05.1234567Z' $markers) 'ISO UTC string'
    Assert-StopTest (Test-ProcessIdentity $info $actualStart $markers) 'DateTime UTC object'
    Assert-StopTest (Test-ProcessIdentity $info ([datetimeoffset]::Parse('2026-12-19T17:26:05.1234567+01:00')) $markers) 'DateTimeOffset'
    Assert-StopTest (-not (Test-ProcessIdentity $info '2026-12-19T15:26:05.1234567Z' $markers)) 'wrong hour rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $info '2026-12-19T16:26:08.1234567Z' $markers)) '3 s delta rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $info '2026-12-19 16:26:05' $markers)) 'naive timestamp rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $info 'not-a-date' $markers)) 'malformed timestamp rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $info $null $markers)) 'null expected start rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $info '' $markers)) 'empty expected start rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $null $parsedSession.engineStartUtc $markers)) 'missing process rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $info $parsedSession.engineStartUtc @('C:/Work', '--null-output'))) 'missing marker rejected'
    Assert-StopTest (-not (Test-ProcessIdentity $info $parsedSession.engineStartUtc @('tray.ps1'))) 'wrong marker rejected'
    $eval = Get-IdentityEvaluation -Info $info -ExpectedStartUtc '2026-12-19T15:26:05.1234567Z' -Markers $markers -ExpectedPid 4242
    Assert-StopTest ((-not $eval.Matches) -and (($eval.Reasons -join '; ') -match 'Startzeit weicht ab') -and ([Math]::Abs($eval.DeltaSeconds - 3600) -lt 0.01)) 'deviation reports start time and delta'
    $eval = Get-IdentityEvaluation -Info $info -ExpectedStartUtc $parsedSession.engineStartUtc -Markers $markers -ExpectedPid 9999
    Assert-StopTest (-not $eval.Matches -and (($eval.Reasons -join '; ') -match 'PID weicht ab')) 'PID mismatch rejected'
    $freeStates = @(
        [pscustomobject]@{ port = 8788; checkError = $null; listeners = @() },
        [pscustomobject]@{ port = 8791; checkError = $null; listeners = @() }
    )
    Assert-StopTest (Test-PortStateSatisfied $freeStates) 'free ports pass'
    $busyStates = @(
        [pscustomobject]@{ port = 8788; checkError = $null; listeners = @() },
        [pscustomobject]@{ port = 8791; checkError = $null; listeners = @([pscustomobject]@{ owningProcess = 1234 }) }
    )
    Assert-StopTest (-not (Test-PortStateSatisfied $busyStates)) 'busy port blocks'
    $errorStates = @([pscustomobject]@{ port = 8801; checkError = 'Zugriff verweigert'; listeners = @() })
    Assert-StopTest (-not (Test-PortStateSatisfied $errorStates)) 'port check error blocks'
    Assert-StopTest (-not (Test-PortStateSatisfied @())) 'empty port check list blocks'
    $newPorts = @(Get-SessionPorts ([pscustomobject]@{ version = 'v06b'; port = 8788; managerPort = 8791; gatewayUrl = 'http://127.0.0.1:19887'; gatewayPort = 19887; gatewayPid = 500; audioCppPort = 8801 }))
    Assert-StopTest (((($newPorts | Sort-Object) -join ',') -eq '8788,8791,8801,19887')) 'new session resolves four ports'
    $savedAudioPorts = $env:FERRUM_AUDIO_PORTS
    try {
        Remove-Item Env:FERRUM_AUDIO_PORTS -ErrorAction SilentlyContinue
        $oldPorts = @(Get-SessionPorts ([pscustomobject]@{ version = 'v06b'; port = 8788; managerPort = 8791; gatewayPid = 500 }))
        Assert-StopTest (((($oldPorts | Sort-Object) -join ',') -eq '8788,8791,8801,19887')) 'legacy session resolves four ports'
        $reusedPorts = @(Get-SessionPorts ([pscustomobject]@{ version = 'v06b'; port = 8788; managerPort = 8791; gatewayUrl = 'http://127.0.0.1:19887'; gatewayPid = $null }))
        Assert-StopTest (((($reusedPorts | Sort-Object) -join ',') -eq '8788,8791,8801')) 'unowned gateway port not required'
    } finally {
        if ($null -ne $savedAudioPorts) { $env:FERRUM_AUDIO_PORTS = $savedAudioPorts }
    }
    $normalized = Convert-SessionForReport ([pscustomobject]@{ enginePid = 4242; engineStartUtc = $parsedSession.engineStartUtc; sidecars = @([pscustomobject]@{ pid = 7; startedUtc = $parsedSession.engineStartUtc }) })
    Assert-StopTest ($normalized.engineStartUtc -eq '2026-12-19T16:26:05.1234567Z') 'session snapshot normalizes JSON start time'
    Assert-StopTest ($normalized.sidecars[0].startedUtc -eq '2026-12-19T16:26:05.1234567Z') 'session snapshot normalizes sidecar start time'
    Assert-StopTest (Test-TreeReadyForRootStop -ChildActions @([pscustomobject]@{ action = 'stopped' }, [pscustomobject]@{ action = 'absent' })) 'verified children allow root stop'
    Assert-StopTest (-not (Test-TreeReadyForRootStop -ChildActions @([pscustomobject]@{ action = 'identity-mismatch' }))) 'identity-mismatch child blocks root stop'
    Assert-StopTest (-not (Test-TreeReadyForRootStop -ChildActions @([pscustomobject]@{ action = 'stop-failed' }))) 'stop-failed child blocks root stop'
    Assert-StopTest (Test-TreeReadyForRootStop -ChildActions @([pscustomobject]@{ action = 'stopped' })) 'new descendants do not block safe root stop and are handled afterwards'
    Assert-StopTest (Test-TreeReadyForRootStop -ChildActions @([pscustomobject]@{ action = 'skipped-conhost' })) 'conhost alone does not block root stop'
    $obs = [pscustomobject]@{ ProcessId = 4242; ParentProcessId = 1000; CreationDate = $actualStart; CommandLine = 'x' }
    $sidecarInfo = [pscustomobject]@{ ProcessId = 4242; ParentProcessId = 1000; StartUtc = $actualStart; CommandLine = 'python.exe C:/Work/voice-engine/sidecars/local_voice.py --preload'; Name = 'python'; Path = 'C:\Work\python.exe' }
    Assert-StopTest (Test-NewDescendantIdentity -Info $sidecarInfo -Observed $obs -Markers @('C:/Work', 'sidecars')) 'restarted sidecar matches parent, start time and markers'
    Assert-StopTest (-not (Test-NewDescendantIdentity -Info $sidecarInfo -Observed $obs -Markers @('C:/Work', '--null-output'))) 'restarted sidecar with missing marker rejected'
    $obsOtherParent = [pscustomobject]@{ ProcessId = 4242; ParentProcessId = 1001; CreationDate = $actualStart; CommandLine = 'x' }
    Assert-StopTest (-not (Test-NewDescendantIdentity -Info $sidecarInfo -Observed $obsOtherParent -Markers @('C:/Work', 'sidecars'))) 'restarted sidecar with different parent rejected'
    $obsOtherStart = [pscustomobject]@{ ProcessId = 4242; ParentProcessId = 1000; CreationDate = $actualStart.AddSeconds(5); CommandLine = 'x' }
    Assert-StopTest (-not (Test-NewDescendantIdentity -Info $sidecarInfo -Observed $obsOtherStart -Markers @('C:/Work', 'sidecars'))) 'restarted sidecar with different start time rejected'
    $audioInfo = [pscustomobject]@{ ProcessId = 4343; ParentProcessId = 1000; StartUtc = $actualStart; CommandLine = 'C:\Users\USERNAME\.ferrum\v06a_hf02\bin\audio-v0.9.8\audiocpp_server.exe --config C:\Users\USERNAME\.ferrum\v06a_hf02\run\server_cuda_8801.json --no-ui --log --log-file C:\Users\USERNAME\.ferrum\v06a_hf02\run\server_cuda_8801.log'; Name = 'audiocpp_server'; Path = 'C:\Users\USERNAME\.ferrum\v06a_hf02\bin\audiocpp_server.exe' }
    $obsAudio = [pscustomobject]@{ ProcessId = 4343; ParentProcessId = 1000; CreationDate = $actualStart; CommandLine = 'x' }
    $audioAlt = @('audiocpp_server', '--no-ui', '--log-file', 'server_cuda_8801.json')
    Assert-StopTest (Test-NewDescendantIdentity -Info $audioInfo -Observed $obsAudio -Markers @('C:/Work', 'sidecars') -AlternateMarkers $audioAlt) 'restarted audiocpp_server matches alternate markers'
    Assert-StopTest (-not (Test-NewDescendantIdentity -Info $audioInfo -Observed $obsAudio -Markers @('C:/Work', 'sidecars') -AlternateMarkers @('audiocpp_server', '--no-ui', 'server_cpu_8802.json'))) 'restarted audiocpp_server with wrong alternate marker rejected'
    Assert-StopTest (-not (Test-NewDescendantIdentity -Info $audioInfo -Observed $obsOtherParent -Markers @('C:/Work', 'sidecars') -AlternateMarkers $audioAlt)) 'restarted audiocpp_server with different parent rejected'
    Assert-StopTest (Test-IsConhostName 'conhost.exe') 'recorded conhost name is skipped'
    Assert-StopTest (Test-IsConhostName 'CONHOST.EXE') 'recorded conhost name check is case-insensitive'
    Assert-StopTest (-not (Test-IsConhostName 'python.exe')) 'python sidecar is not treated as conhost'
    Assert-StopTest (-not (Test-IsConhostName '')) 'empty process name is not conhost'
    # Regression 23.12.2026: reused parent PIDs put unrelated processes below the voice engine.
    function New-Proc([int]$Id, [int]$Parent, [int]$Second) {
        [pscustomobject]@{ ProcessId = $Id; ParentProcessId = $Parent; Name = "p$Id"; ExecutablePath = ''; CommandLine = ''; CreationDate = $actualStart.AddSeconds($Second) }
    }
    $snapshot = @(
        (New-Proc 100 1 0), (New-Proc 101 100 1), (New-Proc 102 101 2),
        (New-Proc 200 100 -500),   # older than the engine: its real parent had PID 100 before
        (New-Proc 201 200 -400),
        (New-Proc 300 102 -300),   # older than the grandchild that now holds PID 102
        (New-Proc 301 300 50)
    )
    $ids = (@(Get-DescendantProcesses -RootProcessId 100 -All $snapshot) | ForEach-Object { $_.ProcessId } | Sort-Object) -join ','
    Assert-StopTest ($ids -eq '101,102') "reused parent PIDs are not descendants (got $ids)"
    $gone = @($snapshot | Where-Object { $_.ProcessId -ne 100 })
    $ids = (@(Get-DescendantProcesses -RootProcessId 100 -RootStartUtc $actualStart -All $gone) | ForEach-Object { $_.ProcessId } | Sort-Object) -join ','
    Assert-StopTest ($ids -eq '101,102') "exited root keeps only later children (got $ids)"
    Assert-StopTest (@(Get-DescendantProcesses -RootProcessId 100 -All $gone).Count -eq 0) 'unknown root age yields no descendants'
    $takenOver = @((New-Proc 100 1 900), (New-Proc 101 100 1), (New-Proc 400 100 901))
    $ids = (@(Get-DescendantProcesses -RootProcessId 100 -RootStartUtc $actualStart -All $takenOver) | Where-Object { $_.ProcessId -eq 101 } | ForEach-Object { $_.ProcessId }) -join ','
    Assert-StopTest ($ids -eq '101') 'recorded root start wins over a reused root PID'
    $live = [pscustomobject]@{ ProcessId = 7; StartUtc = $actualStart.AddSeconds(5) }
    Assert-StopTest ((Get-SidecarDisposition -Info $null -RecordedStartUtc $actualStart -EngineStartUtc $actualStart) -eq 'absent') 'sidecar gone'
    Assert-StopTest ((Get-SidecarDisposition -Info $live -RecordedStartUtc $actualStart.AddSeconds(-900) -EngineStartUtc $actualStart) -eq 'not-a-descendant') 'entry older than the engine is never a target'
    Assert-StopTest ((Get-SidecarDisposition -Info $live -RecordedStartUtc $actualStart.AddSeconds(60) -EngineStartUtc $actualStart) -eq 'pid-reused') 'reused sidecar PID is not a failure'
    Assert-StopTest ((Get-SidecarDisposition -Info $live -RecordedStartUtc $actualStart.AddSeconds(5) -EngineStartUtc $actualStart) -eq 'check') 'same start time still needs the marker check'
    # Regression 23.12.2026: a short-lived helper exits between enumeration and identity check.
    foreach ($case in @(@{ Lives = 0; Ok = $true }, @{ Lives = 1000; Ok = $false })) {
        $script:lookups = 0; $script:lives = $case.Lives; $script:killed = 0
        function Get-DescendantProcesses { param($RootProcessId, $RootStartUtc) [pscustomobject]@{ ProcessId = 999; Depth = 1; Name = 'helper.exe'; ParentProcessId = 1; CreationDate = $actualStart; CommandLine = 'helper' } }
        function Get-ProcessIdentity { param($ProcessId) $script:lookups++; if ($script:lookups -gt 1 + $script:lives) { return $null }; [pscustomobject]@{ ProcessId = 999; ParentProcessId = 2; StartUtc = $actualStart; CommandLine = 'helper'; Path = '' } }
        function Stop-VerifiedProcess { $script:killed++; $true }
        $r = Stop-RecoveredDescendants -RootProcessId 1 -Markers @('x') -RootLabel 'engine' -RootStartUtc $actualStart
        Assert-StopTest ($r.Ok -eq $case.Ok) "unverified descendant, still alive=$($case.Lives -gt 0)"
        Assert-StopTest ($script:killed -eq 0) 'an unverified descendant is never stopped'
    }
    Write-Host "stop-v06b self-test: $($script:passed) passed, $($script:failed) failed"
    if ($script:failed -gt 0) { exit 1 }
    exit 0
}

$Runtime = if ($env:FERRUM_RUNTIME_DIR) { $env:FERRUM_RUNTIME_DIR } else { Join-Path $env:USERPROFILE '.ferrum' }
$PidFile = Join-Path $Runtime 'v06b\session.json'
$FailureFile = Join-Path $Runtime 'v06b\session.shutdown-failure.json'
if (-not (Test-Path -LiteralPath $PidFile)) {
    if (-not $Quiet) { Write-Host 'Keine laufende V06B-Sitzung gefunden.' }
    exit 0
}
try {
    $rawSession = Get-Content -LiteralPath $PidFile -Raw
    $session = $rawSession | ConvertFrom-Json
} catch {
    if (-not $Quiet) { Write-Host "FEHLER: Sitzungsdatei nicht lesbar; Sitzung bleibt erhalten: $($_.Exception.Message)" -ForegroundColor Red }
    exit 1
}
$script:killed = @()
$script:warnings = @()
$script:shutdownFailed = $false
$script:targetReports = New-Object System.Collections.ArrayList
$workRoot = if ($session.workRoot) { [string]$session.workRoot } else { '' }
$auditError = $null
$portStates = @()
$portsFree = $false

try {
    $engineMarkers = @()
    if ($session.config) { $engineMarkers += [string]$session.config }
    if ($workRoot) { $engineMarkers += $workRoot }

    if ($session.enginePid) {
        $audioPortForMarkers = if ($session.audioCppPort) { [int]$session.audioCppPort } else { 8801 }
        $audioServerMarkers = @('audiocpp_server', '--no-ui', '--log-file', "server_cuda_$audioPortForMarkers.json")
        Stop-ProcessTree -RootProcessId ([int]$session.enginePid) -ExpectedStartUtc $session.engineStartUtc -Markers $engineMarkers -RootLabel 'enginePid' -ExpectedPath ([string]$session.enginePath) -PostStopMarkers @($workRoot, 'sidecars') -PostStopAlternateMarkers $audioServerMarkers
    }

    # Recorded sidecar identities (covers orphans if the engine already exited).
    if ($session.sidecars) {
        foreach ($s in @($session.sidecars)) {
            $sid = [int]$s.pid
            if (-not $sid) { continue }
            if ($script:killed -match "=$sid$") { continue }
            $info = Get-ProcessIdentity -ProcessId $sid
            $markers = @()
            if ($workRoot) { $markers += $workRoot }
            $markers += 'sidecars'
            $eval = Get-IdentityEvaluation -Info $info -ExpectedStartUtc $s.startedUtc -Markers $markers -ExpectedPid $sid
            $report = [ordered]@{
                label = 'sidecar'
                kind = 'recorded-sidecar'
                pid = $sid
                expectedStartUtc = Format-UtcDateTime $s.startedUtc
                expectedMarkers = @($markers)
                expectedPath = if ($s.path) { [string]$s.path } else { '' }
                recordedParentPid = if ($s.parentPid) { [int]$s.parentPid } else { $null }
                existed = [bool]$info
                identity = [pscustomobject]@{
                    matches = $eval.Matches
                    reasons = @($eval.Reasons)
                    expectedStartUtc = $eval.ExpectedStartUtc
                    actualStartUtc = $eval.ActualStartUtc
                    deltaSeconds = $eval.DeltaSeconds
                    missingMarkers = @($eval.MissingMarkers)
                }
                actual = $null
                hierarchy = @()
                action = 'absent'
                stopError = $null
            }
            $disposition = Get-SidecarDisposition -Info $info -RecordedStartUtc $s.startedUtc -EngineStartUtc $session.engineStartUtc
            if ($disposition -eq 'not-a-descendant' -or $disposition -eq 'pid-reused') {
                $report.action = $disposition
            } elseif ($info) {
                $report.actual = [pscustomobject]@{
                    processId = [int]$info.ProcessId
                    parentProcessId = $info.ParentProcessId
                    name = [string]$info.Name
                    path = [string]$info.Path
                    commandLine = [string]$info.CommandLine
                    startUtc = Format-UtcDateTime $info.StartUtc
                }
                $report.hierarchy = @(Get-TreeSnapshot -RootInfo $info -Descendants @())
                if ((Test-IsConhostName ([string]$s.name)) -or (Test-IsConhostName ([string]$info.Name))) {
                    # conhost.exe is an OS console helper without our command line markers.
                    # It exits with its console owner and is never a shutdown target.
                    $report.action = 'skipped-conhost'
                } elseif ($eval.Matches) {
                    $stopped = Stop-VerifiedProcess $info 'sidecar'
                    $report.action = if ($stopped) { 'stopped' } else { 'stop-failed' }
                } else {
                    $script:warnings += "sidecar=$sid Identitaet passt nicht; nicht beendet"
                    $script:shutdownFailed = $true
                    $report.action = 'identity-mismatch'
                }
            }
            [void]$script:targetReports.Add([pscustomobject]$report)
        }
    }

    $targets = @(
        @{ Key = 'trayPid'; Start = 'trayStartUtc'; Label = 'trayPid'; Markers = @('tray.ps1'); PathKey = 'trayScript' },
        @{ Key = 'managerPid'; Start = 'managerStartUtc'; Label = 'managerPid'; Markers = @('manager.py'); PathKey = 'managerScript' },
        @{ Key = 'gatewayPid'; Start = 'gatewayStartUtc'; Label = 'gatewayPid'; Markers = @('ferrum-gateway'); PathKey = 'gatewayPath' }
    )
    foreach ($target in $targets) {
        $targetPid = $session.($target.Key)
        if (-not $targetPid) { continue }
        $tid = [int]$targetPid
        if ($script:killed -match "=$tid$") { continue }
        $markers = @($target.Markers)
        if ($target.Label -eq 'managerPid' -and $session.managerPort) { $markers += "--port $($session.managerPort)" }
        if ($target.Label -eq 'trayPid' -and $session.managerPort) { $markers += "$($session.managerPort)" }
        if ($target.Label -eq 'gatewayPid' -and $session.gatewayConfig) { $markers += [string]$session.gatewayConfig }
        $expectedPath = ''
        if ($target.PathKey -and $session.($target.PathKey)) { $expectedPath = [string]$session.($target.PathKey) }
        Stop-ProcessTree -RootProcessId $tid -ExpectedStartUtc $session.($target.Start) -Markers $markers -RootLabel $target.Label -ExpectedPath $expectedPath
    }
} catch {
    $auditError = $_.Exception.Message
    $script:shutdownFailed = $true
    $script:warnings += "Unerwarteter Fehler beim Beenden: $auditError"
}

try {
    $sessionPorts = @(Get-SessionPorts -Session $session)
    $deadline = (Get-Date).AddSeconds(3)
    do {
        $portStates = @(Get-PortStates -Ports ([int[]]$sessionPorts))
        $portsFree = Test-PortStateSatisfied $portStates
        if ($portsFree) { break }
        Start-Sleep -Milliseconds 200
    } while ((Get-Date) -lt $deadline)
    if (-not $portsFree) {
        $script:shutdownFailed = $true
        $busy = @()
        foreach ($state in @($portStates)) {
            if ($state.checkError) { $busy += "$($state.port)=Prueffehler($($state.checkError))" }
            elseif (@($state.listeners).Count -gt 0) {
                $owners = @($state.listeners | ForEach-Object { "$($_.owningProcess)/$($_.processName)" }) -join '; '
                $busy += "$($state.port)=belegt($owners)"
            }
        }
        $script:warnings += "Ports nicht frei: $($busy -join ', ')"
    }
} catch {
    $auditError = $_.Exception.Message
    $script:shutdownFailed = $true
    $portsFree = $false
    $script:warnings += "Portpruefung fehlgeschlagen: $auditError"
}

if ($script:shutdownFailed) {
    $failureWritten = $false
    $failureWriteError = $null
    try {
        $failureReport = [ordered]@{
            schema = 'ferrum.v06b.shutdown-failure.v1'
            timestampUtc = (Get-Date).ToUniversalTime().ToString('o')
            shutdownSucceeded = $false
            sessionPreserved = $true
            sessionFile = $PidFile
            portsFree = $portsFree
            ports = @($portStates)
            warnings = @($script:warnings)
            killed = @($script:killed)
            unexpectedError = $auditError
            session = Convert-SessionForReport -Session $session
            targets = @($script:targetReports)
        }
        $utf8 = New-Object System.Text.UTF8Encoding($false)
        [System.IO.File]::WriteAllText($FailureFile, ($failureReport | ConvertTo-Json -Depth 12), $utf8)
        $failureWritten = $true
    } catch {
        $failureWriteError = $_.Exception.Message
        $script:warnings += "Fehlerbericht konnte nicht geschrieben werden: $failureWriteError"
    }
    if (-not $Quiet) {
        foreach ($warning in $script:warnings) { Write-Host "Hinweis: $warning" -ForegroundColor Yellow }
        Write-Host "FEHLER: V06B-Shutdown nicht vollstaendig; Sitzung bleibt erhalten: $PidFile" -ForegroundColor Red
        if ($failureWritten) { Write-Host "Diagnose: $FailureFile" }
    }
    exit 1
}

try {
    Remove-Item -LiteralPath $PidFile -Force -ErrorAction Stop
} catch {
    if (-not $Quiet) {
        foreach ($warning in $script:warnings) { Write-Host "Hinweis: $warning" -ForegroundColor Yellow }
        Write-Host "FEHLER: Sitzung konnte nach dem Beenden nicht entfernt werden: $($_.Exception.Message)" -ForegroundColor Red
    }
    exit 1
}
if (Test-Path -LiteralPath $FailureFile) {
    try { Remove-Item -LiteralPath $FailureFile -Force -ErrorAction Stop }
    catch { $script:warnings += "Alter Fehlerbericht konnte nicht entfernt werden: $($_.Exception.Message)" }
}
if (-not $Quiet) {
    if ($script:killed.Count -gt 0) { Write-Host ("FERRUM V06B beendet: " + ($script:killed -join ', ')) }
    else { Write-Host 'FERRUM V06B war nicht mehr aktiv; Sitzung bereinigt.' }
    foreach ($w in $script:warnings) { Write-Host "Hinweis: $w" -ForegroundColor Yellow }
}
exit 0
