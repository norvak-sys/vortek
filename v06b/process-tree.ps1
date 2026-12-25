# Process-tree helpers shared by start-v06b.ps1 and stop-v06b.ps1.
# Windows keeps the parent PID of a process after that parent has exited, and reuses PIDs.
# A process is therefore only a child if it was created AFTER its parent. Without this check
# unrelated system and user processes appear below the voice engine and get stopped.

# Returns $null if there is no such process. Otherwise the process object, with Pinned = $true once a
# handle is open: from then on the object means this process and nothing else, even after it exits.
function Open-PinnedProcess {
    param([int]$ProcessId)
    try { $proc = [System.Diagnostics.Process]::GetProcessById($ProcessId) }
    catch [System.ArgumentException] { return $null }
    try {
        $null = $proc.SafeHandle
        if ($proc.HasExited) { return $null }
    } catch [System.InvalidOperationException] {
        return $null                                        # exited while we opened it
    } catch {
        return [pscustomobject]@{ Process = $proc; Pinned = $false }   # no access: identity stays unknown
    }
    return [pscustomobject]@{ Process = $proc; Pinned = $true }
}

# 'stopped', 'exited' (it was already gone) or the reason why it still runs. Acts on the handle only.
function Stop-PinnedProcess {
    param($Process, [int]$TimeoutMs = 1000)
    if (-not $Process) { return 'kein Prozesshandle' }
    try {
        if ($Process.HasExited) { return 'exited' }
        $Process.Kill()
        if ($Process.WaitForExit($TimeoutMs)) { return 'stopped' }
        return 'nach dem Beenden noch aktiv'
    } catch {
        $reason = $_.Exception.Message
        try { if ($Process.HasExited) { return 'exited' } } catch { }
        return $reason
    }
}

function Get-DescendantProcesses {
    param(
        [int]$RootProcessId,
        $RootStartUtc = $null,     # needed once the root has exited
        $All = $null               # process snapshot; tests pass a synthetic one
    )
    if ($null -eq $All) { $All = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue) }
    $map = @{}
    $rootBorn = $null
    foreach ($p in $All) {
        $ppid = [int]$p.ParentProcessId
        if (-not $map.ContainsKey($ppid)) { $map[$ppid] = New-Object System.Collections.ArrayList }
        [void]$map[$ppid].Add($p)
        if ([int]$p.ProcessId -eq $RootProcessId -and $p.CreationDate) { $rootBorn = ([datetime]$p.CreationDate).ToUniversalTime() }
    }
    if ($null -ne $RootStartUtc) {
        # The recorded start wins: a PID taken over by another process must not widen the tree.
        $rootBorn = if ($RootStartUtc -is [datetime]) { ([datetime]$RootStartUtc).ToUniversalTime() }
                    else { ([datetimeoffset]::Parse([string]$RootStartUtc, [Globalization.CultureInfo]::InvariantCulture)).UtcDateTime }
        $rootBorn = $rootBorn.AddSeconds(-1)
    }
    $out = New-Object System.Collections.ArrayList
    if ($null -eq $rootBorn) { return $out }   # unknown age: nothing is provably a child
    $queue = New-Object System.Collections.Queue
    $queue.Enqueue(@($RootProcessId, $rootBorn, 0))
    $seen = @{ $RootProcessId = $true }
    while ($queue.Count -gt 0) {
        $item = $queue.Dequeue()
        $cur = [int]$item[0]
        $born = [datetime]$item[1]
        $depth = [int]$item[2]
        if (-not $map.ContainsKey($cur)) { continue }
        foreach ($child in $map[$cur]) {
            $cid = [int]$child.ProcessId
            if ($seen.ContainsKey($cid) -or -not $child.CreationDate) { continue }
            $childBorn = ([datetime]$child.CreationDate).ToUniversalTime()
            if ($childBorn -lt $born) { continue }
            $seen[$cid] = $true
            [void]$out.Add([pscustomobject]@{
                ProcessId = $cid
                ParentProcessId = $cur
                Name = [string]$child.Name
                ExecutablePath = [string]$child.ExecutablePath
                CommandLine = [string]$child.CommandLine
                CreationDate = $child.CreationDate
                Depth = $depth + 1
            })
            $queue.Enqueue(@($cid, $childBorn, ($depth + 1)))
        }
    }
    return $out
}

# Stop a process this script has just started, together with its real descendants.
# Replaces `taskkill /T`, which follows parent PIDs without looking at creation times.
function Stop-OwnProcessTree {
    param([System.Diagnostics.Process]$Process)
    if (-not $Process) { return }
    $null = $Process.SafeHandle
    if ($Process.HasExited) { return }
    $children = @(Get-DescendantProcesses -RootProcessId $Process.Id -RootStartUtc $Process.StartTime)
    foreach ($c in ($children | Sort-Object Depth -Descending)) {
        $pin = Open-PinnedProcess ([int]$c.ProcessId)
        if (-not $pin -or -not $pin.Pinned -or -not $c.CreationDate) { continue }
        # Only the process that was enumerated: a PID taken over meanwhile has another creation time.
        $born = ([datetime]$c.CreationDate).ToUniversalTime()
        if ([Math]::Abs(($pin.Process.StartTime.ToUniversalTime() - $born).TotalSeconds) -gt 1) { continue }
        $null = Stop-PinnedProcess $pin.Process
    }
    $null = Stop-PinnedProcess $Process
}
