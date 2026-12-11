<#
.SYNOPSIS
    Phase 3, step 1 trial: nasdisk with write-back on this PC, with the
    TrueNAS test LUN as the NAS volume, while the NAS's iSCSI service is
    restarted, stopped for longer than Windows holds requests, and the test
    zvol is rolled back to a snapshot.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1.

    Changes the NAS over SSH (-NasSsh, key login) with midclt: restarts,
    stops and starts its iSCSI service, which serves every iSCSI target on
    the NAS (the script stops before changing anything if another computer
    is logged in to it), and makes, rolls back to and deletes a snapshot of
    the test zvol (-Zvol). The rollback is never recursive: if newer
    snapshots exist it fails, and that part is skipped.

    0. Logs in to the TrueNAS test LUN if needed and checks it. Checks SSH
       and midclt, that the iSCSI service runs and that only this PC is
       logged in to it. Logs out a session to the loopback target left by
       an earlier run.
    1. Writes the configuration (io = overlapped, a write log of -LogSize),
       makes the loopback CHAP secret, FORMATS THE TEST LUN FOR NASDISK
       (everything on it is lost), replaces the cache file with a new one,
       starts serve, logs in over 127.0.0.1 and makes an NTFS volume.
    A. A NAS restart that Windows hides. Copies a test folder onto the
       volume (by default the largest Steam game of at most
       -MaxSourceBytes; the Steam library is only read) and, -RestartAfter
       seconds in, restarts the NAS's iSCSI service. Windows reconnects to
       the NAS and sends again what was in flight, so nasdisk may see no
       error, but a NAS that restarts can lose writes it acknowledged and
       had not flushed: serve must notice that the NAS connection changed
       and write back again from its verified point. After writeback has
       caught up, every file is checked (the reads come from the NAS).
    B. A NAS outage. Stops the NAS's iSCSI service for -OutageSeconds, longer
       than Windows holds requests to the NAS disk (60 s; then it removes
       the disk, and finds it again when it reconnects), while DiskSpd reads
       a file the cache does not hold and writes 20 MB/s to another. The
       read must wait for the NAS and then complete, the writes must go on
       into the write log, the nasdisk drive must stay connected, and
       writeback must resume. Windows scans the volume; then serve is
       stopped, the cache discarded (cache-discard) and the data checked
       from the NAS alone.
    C. A rollback. Snapshots the zvol, writes a file and lets writeback
       catch up (so the cache's verified point passes the snapshot), writes
       a large file and logs out while writeback is still busy with it,
       kills serve, stops the NAS's iSCSI service, rolls the zvol back to
       the snapshot and starts the service again. serve must refuse to
       start (its write log cannot be written over an older volume);
       cache-discard drops the log, and the volume must read as it was at
       the snapshot: no file system errors, the copy and the outage file
       intact, the later files gone. Deletes the snapshot.
    2. Logs out, waits until writeback has caught up, stops serve cleanly
       and checks that the volume was released.

    Each check is a "CHECK ...: passed/FAILED" line in the notes. serve logs
    statistics every second. Results: log.txt, summary.txt, the serve logs,
    robocopy and DiskSpd outputs, and events.txt (the storage and iSCSI
    events in Windows' event logs during the trial) in -OutDir.

    Task Manager must be closed: it holds every disk open, and Windows then
    refuses to log out of the nasdisk drive. The script waits for it.

.EXAMPLE
    .\trial-phase3.ps1 -CacheSize 32G
#>
[CmdletBinding()]
param(
    [string]$Nasdisk = "$env:USERPROFILE\Documents\claude\nasdisk-phase3\target\release\nasdisk.exe",
    [string]$DiskSpd = "$env:USERPROFILE\Documents\claude\nasdisk-spike\diskspd\amd64\diskspd.exe",
    [string]$OutDir = "$env:USERPROFILE\Documents\claude\nasdisk-trial\results\phase3-$(Get-Date -Format 'yyyyMMdd-HHmmss')",
    [string]$ConfigDir = "$env:ProgramData\nasdisk",
    [string]$Name = 'trial',
    [string]$CacheSize = '32G',
    [string]$LogSize = '4G',
    [long]$MinFreeAfterCache = 15GB,

    # The NAS test LUN.
    [string]$NasPortal = '10.0.0.6',
    [int]$NasPort = 3260,
    [string]$NasTarget = 'iqn.2005-10.org.freenas.ctl:nasdisk-spike',
    [string]$NasUser = 'beast',
    [string]$NasChapFile = "$env:USERPROFILE\.nasdisk\nas-chap.txt",
    [string]$NasSerial = '9d8a0f4ba15f000',
    [long]$NasSizeBytes = 100GB,

    # What to copy; by default the largest Steam game of 1 GiB to this size.
    [string]$SourceDir,
    [long]$MaxSourceBytes = 12GB,

    # The NAS: the zvol behind the test LUN, an SSH login that may run
    # midclt (directly or with sudo -n), and its iSCSI service.
    [string]$Zvol = 'data/nasdisk/spike',
    [string]$NasSsh = 'zqureshi@10.0.0.6',
    [string]$NasService = 'iscsitarget',

    # Seconds into the copy at which the NAS's iSCSI service is restarted.
    [int]$RestartAfter = 8,
    # How long the NAS's iSCSI service stays stopped in part B, from the
    # stop request; more than Windows' 60 s hold time.
    [int]$OutageSeconds = 65,
    # The file written in part C just before serve is killed (MiB): large
    # enough that writeback has not caught up with it by then.
    [int]$RollbackWriteMiB = 3072
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
foreach ($f in $Nasdisk, $DiskSpd) {
    if (-not (Test-Path -LiteralPath $f)) { throw "Not found: $f" }
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$results = New-Object System.Collections.Generic.List[object]
$notes = New-Object System.Collections.Generic.List[string]
$failures = New-Object System.Collections.Generic.List[string]

$ConfPath = Join-Path $ConfigDir "$Name.conf"
$CachePath = Join-Path $ConfigDir "$Name-cache.bin"
$LoopChapFile = Join-Path $ConfigDir "$Name-chap.txt"
$LoopIqn = "iqn.2026-12.local.nasdisk:$Name"
$LoopUser = 'nasdisk'
$LoopPortal = '127.0.0.1'
$LoopPort = 3260
$VirtualBytes = $NasSizeBytes - 1MB
$script:AllowAnyPid = $false
$script:Serve = $null
$script:Drive = $null
$script:StatsSeen = 0
$script:TrialName = 'trial-phase3.ps1'
$script:Io = 'overlapped'
$script:LogSize = $LogSize
$script:Copies = New-Object System.Collections.Generic.List[object]
$script:WbLog = $null
$script:WbSeen = 0
$script:Midclt = $null
$script:NasStopped = $false
$script:Snapshot = $null
$script:Background = New-Object System.Collections.Generic.List[object]
$trialStart = Get-Date

. (Join-Path $PSScriptRoot 'trial-common.ps1')

# --------------------------------------------------------------- checks --

# A line in the notes that says whether a check passed; a failed check is
# also a failure of the trial.
function Add-Check([string]$Check, [bool]$Passed, [string]$Detail) {
    $word = if ($Passed) { 'passed' } else { 'FAILED' }
    $more = if ($Detail) { " ($Detail)" } else { '' }
    Add-Note ('CHECK {0}: {1}{2}' -f $Check, $word, $more)
    if (-not $Passed) { $failures.Add(('{0}{1}' -f $Check, $more)) }
}

function Test-VolumeScan([string]$Letter, [string]$Label) {
    try {
        $scan = "$(Repair-Volume -DriveLetter $Letter -Scan -ErrorAction Stop)"
    } catch {
        $scan = "failed: $($_.Exception.Message)"
    }
    Add-Check "${Label}: no file system errors" ($scan -match '^(NoErrorsFound|0)$') "Repair-Volume -Scan: $scan"
}

function Get-Sha256([string]$Path) { return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash }

# ------------------------------------------------------------ the serve log --

function Get-ServeLines {
    if (-not $script:Serve) { return @() }
    return @((Read-SharedText $script:Serve.Log) -split "`r?`n")
}

# How many lines the current serve log has: a mark to search from.
function Get-ServeMark { return @(Get-ServeLines).Count }

# The lines of the current serve log from $Mark on that match $Pattern,
# without the time and level (callers wrap this in @()).
function Find-ServeLines([int]$Mark, [string]$Pattern) {
    $lines = @(Get-ServeLines)
    $found = New-Object System.Collections.Generic.List[string]
    for ($i = [math]::Max(0, $Mark - 1); $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match $Pattern) { $found.Add(($lines[$i] -replace '^\s*[\d.]+\s+\w+\s+', '')) }
    }
    return $found.ToArray()
}

# Waits for a line matching $Pattern from $Mark on; returns it, or $null
# after $TimeoutSec or if serve exits.
function Wait-ServeLine([int]$Mark, [string]$Pattern, [int]$TimeoutSec) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $TimeoutSec) {
        $found = @(Find-ServeLines $Mark $Pattern)
        if ($found.Count -gt 0) { return $found[0] }
        if (-not $script:Serve -or $script:Serve.Process.HasExited) { return $null }
        Start-Sleep -Milliseconds 500
    }
    return $null
}

# The writeback restarts serve counted because the NAS connection changed
# or the link went down, from $Mark on.
function Get-WbReconnects([int]$Mark) {
    $n = 0
    foreach ($l in @(Find-ServeLines $Mark 'NAS reconnects noticed by writeback \d+')) {
        $n += [int][regex]::Match($l, 'NAS reconnects noticed by writeback (\d+)').Groups[1].Value
    }
    return $n
}

# What serve logged about the NAS link from $Mark on, into the notes.
function Add-LinkNotes([int]$Mark, [string]$Label) {
    $pattern = 'NAS link down|NAS link up again|fenced|NAS connection changed|NAS was unreachable since|read-only|offline so'
    # Not the statistics lines, which say "NAS link DOWN" every second of
    # an outage.
    $lines = @(Find-ServeLines $Mark $pattern | Where-Object { $_ -notmatch '^last \d+ s:' })
    foreach ($l in @($lines | Select-Object -First 12)) { Add-Note "${Label}: serve: $l" }
    if ($lines.Count -gt 12) { Add-Note "${Label}: serve: ... and $($lines.Count - 12) more such lines" }
}

# serve must know the NAS disk's iSCSI connection, or it cannot notice a
# NAS restart that Windows hides.
function Test-NasLoginKnown([string]$Label) {
    $login = @(Find-ServeLines 0 'NAS login: ')
    $unknown = @(Find-ServeLines 0 "cannot find the NAS disk's iSCSI session")
    if ($login.Count -gt 0) { Add-Note "serve ${Label}: $($login[0])" }
    $detail = if ($unknown.Count -gt 0) { $unknown[0] } else { '' }
    Add-Check "serve $Label knows the NAS connection" ($login.Count -gt 0 -and $unknown.Count -eq 0) $detail
}

# --------------------------------------------------------------- the NAS --

# Runs a shell script on the NAS over SSH. It goes base64-encoded, so that
# Windows PowerShell's quoting of native arguments cannot mangle it.
function Invoke-NasShell([string]$Script) {
    $text = "PATH=`$PATH:/usr/bin:/usr/sbin:/usr/local/bin`n$Script`n"
    $b64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($text))
    return Invoke-Native 'ssh.exe' @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', '-o', 'ServerAliveInterval=5',
        '-o', 'ServerAliveCountMax=6', $NasSsh, "echo $b64 | base64 -d | sh")
}

function ConvertTo-ShArg([string]$s) { return "'" + ($s -replace "'", "'\''") + "'" }

# Calls a middleware method with midclt on the NAS. Returns whether it
# worked, its output, and its result: parsed JSON, a number (a job's id
# when the method is a job), $true or $false (midclt prints Python's True
# and False), or the text.
function Invoke-NasCall([string]$Method, [string[]]$CallArgs = @(), [int]$TimeoutSec = 120, [switch]$Quiet) {
    $quoted = @($CallArgs | ForEach-Object { ConvertTo-ShArg $_ })
    if (-not $Quiet) { Write-Log ('NAS: midclt call {0} {1}' -f $Method, ($CallArgs -join ' ')) }
    $r = Invoke-NasShell ('timeout {0} {1} call {2} {3}' -f $TimeoutSec, $script:Midclt, $Method, ($quoted -join ' '))
    $value = $null
    $parsed = $false
    $last = @($r.Output | Where-Object { $_ -match '\S' } | Select-Object -Last 1)
    if ($r.ExitCode -eq 0 -and $last.Count -eq 1) {
        $t = $last[0].Trim()
        if ($t -ceq 'True') {
            $value = $true
        } elseif ($t -ceq 'False') {
            $value = $false
        } elseif ($t -match '^-?\d+$') {
            $value = [long]$t
        } elseif ($t -match '^(\{|\[|null$)') {
            try { $value = ConvertFrom-Json -InputObject $t } catch { $t = $null }
        } else {
            $value = $t
        }
        $parsed = ($null -ne $t)
    }
    if (-not $Quiet -or $r.ExitCode -ne 0) {
        foreach ($l in $r.Output) {
            $s = "$l"
            if ($s.Length -gt 300) { $s = $s.Substring(0, 300) + '...' }
            Write-Log "  $s"
        }
    }
    return [pscustomobject]@{ Ok = ($r.ExitCode -eq 0); ExitCode = $r.ExitCode; Output = $r.Output; Parsed = $parsed; Value = $value }
}

# Waits for a middleware job to end; returns its result, or throws if it
# failed or did not end in time.
function Wait-NasJob([long]$Id, [string]$What, [int]$TimeoutSec = 180) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        $r = Invoke-NasCall 'core.get_jobs' @("[[`"id`", `"=`", $Id]]") -Quiet
        if ($r.Ok -and $r.Parsed) {
            foreach ($j in @($r.Value)) {
                if ($null -eq $j) { continue }
                if ($j.state -eq 'SUCCESS') { return $j.result }
                if ($j.state -eq 'FAILED' -or $j.state -eq 'ABORTED') { throw "$What failed on the NAS ($($j.state)): $($j.error)" }
            }
        }
        if ($sw.Elapsed.TotalSeconds -gt $TimeoutSec) { throw "$What did not finish on the NAS within $TimeoutSec s" }
        Start-Sleep -Milliseconds 500
    }
}

function Get-NasServiceState {
    $r = Invoke-NasCall 'service.query' @("[[`"service`", `"=`", `"$NasService`"]]") -Quiet
    if (-not $r.Ok -or -not $r.Parsed) { return 'unknown' }
    foreach ($s in @($r.Value)) {
        if ($null -ne $s -and $s.PSObject.Properties['state']) { return [string]$s.state }
    }
    return 'missing'
}

# Starts, stops or restarts the NAS's iSCSI service and waits until it is
# done; returns how long that took in seconds.
function Set-NasService([string]$Verb) {
    if ($Verb -ne 'START') { $script:NasStopped = $true }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $r = Invoke-NasCall 'service.control' @($Verb, $NasService)
    if (-not $r.Ok -or -not $r.Parsed) { throw "service.control $Verb $NasService failed on the NAS (exit $($r.ExitCode))" }
    $result = $r.Value
    if ($result -is [long]) { $result = Wait-NasJob $result "service.control $Verb $NasService" }
    $sw.Stop()
    $state = Get-NasServiceState
    $want = if ($Verb -eq 'STOP') { 'STOPPED' } else { 'RUNNING' }
    if ($state -eq 'RUNNING') { $script:NasStopped = $false }
    Write-Log ('NAS: {0} {1}: result {2}, now {3}, in {4:N1} s' -f $Verb, $NasService, $result, $state, $sw.Elapsed.TotalSeconds)
    if ($state -ne $want) { throw "After $Verb the NAS's $NasService service is $state, not $want" }
    return $sw.Elapsed.TotalSeconds
}

# The initiators other than this PC that are logged in to the NAS's iSCSI
# service (callers wrap this in @()).
function Get-OtherNasInitiators {
    $mine = @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $NasTarget } |
        ForEach-Object { [string]$_.InitiatorNodeAddress } | Select-Object -First 1)
    if ($mine.Count -eq 0) { throw "Cannot tell this PC's iSCSI initiator name (no session to $NasTarget)" }
    $r = Invoke-NasCall 'iscsi.global.sessions'
    if (-not $r.Ok -or -not $r.Parsed) { throw "Cannot list the sessions of the NAS's iSCSI service" }
    $others = New-Object System.Collections.Generic.List[string]
    $n = 0
    foreach ($s in @($r.Value)) {
        if ($null -eq $s) { continue }
        $n++
        $who = $null
        if ($s.PSObject.Properties['initiator']) { $who = [string]$s.initiator }
        if (-not $who) {
            $others.Add('a session whose initiator is not named')
        } elseif ($who -ne $mine[0]) {
            $addr = if ($s.PSObject.Properties['initiator_addr']) { " at $($s.initiator_addr)" } else { '' }
            $others.Add("$who$addr")
        }
    }
    Write-Log "NAS: $n iSCSI session(s); this PC is $($mine[0])"
    return $others.ToArray()
}

# Finds out how to run midclt on the NAS and checks that the trial may
# stop its iSCSI service. Changes nothing.
function Initialize-NasControl {
    $version = $null
    foreach ($m in @('midclt', 'sudo -n midclt')) {
        $r = Invoke-NasShell "timeout 60 $m call system.version"
        $last = @($r.Output | Where-Object { $_ -match '\S' } | Select-Object -Last 1)
        if ($r.ExitCode -eq 0 -and $last.Count -eq 1) {
            $script:Midclt = $m
            $version = $last[0].Trim()
            break
        }
        Write-Log ("NAS: '{0} call system.version' failed (exit {1}): {2}" -f $m, $r.ExitCode, (@($r.Output | Select-Object -Last 2) -join ' '))
    }
    if (-not $script:Midclt) { throw "midclt does not work over SSH as $NasSsh, with or without sudo -n; the NAS steps need it" }
    Add-Note "NAS: $version; midclt runs as '$($script:Midclt)' over SSH as $NasSsh"
    $state = Get-NasServiceState
    if ($state -ne 'RUNNING') { throw "The NAS's $NasService service is $state, not RUNNING" }
    $others = @(Get-OtherNasInitiators)
    if ($others.Count -gt 0) {
        throw ("Other computers are logged in to the NAS's iSCSI service ({0}); stopping it would cut them off, so " +
            'nothing was changed') -f ($others -join ', ')
    }
    Add-Note "NAS: its $NasService service runs and only this PC is logged in to it"
}

function New-NasSnapshot([string]$SnapName) {
    $r = Invoke-NasCall 'pool.snapshot.create' @("{`"dataset`": `"$Zvol`", `"name`": `"$SnapName`"}")
    if (-not $r.Ok) { throw "Could not snapshot $Zvol on the NAS" }
    $script:Snapshot = "$Zvol@$SnapName"
    Add-Note "NAS: made snapshot $($script:Snapshot)"
    return $script:Snapshot
}

function Remove-NasSnapshot {
    if (-not $script:Snapshot) { return }
    $id = $script:Snapshot
    $r = Invoke-NasCall 'pool.snapshot.delete' @($id)
    if ($r.Ok -and $r.Parsed -and $r.Value -is [long]) {
        try { $null = Wait-NasJob $r.Value "deleting $id" } catch { $r = [pscustomobject]@{ Ok = $false } }
    }
    if ($r.Ok) {
        Add-Note "NAS: deleted snapshot $id"
        $script:Snapshot = $null
    } else {
        Add-Note "LEFT ON THE NAS: snapshot $id could not be deleted; delete it in the TrueNAS web UI (Datasets, $Zvol)"
    }
}

# Rolls the zvol back to the snapshot (never recursively: fails if newer
# snapshots exist). Returns whether it worked.
function Invoke-NasRollback([string]$Id) {
    $r = Invoke-NasCall 'pool.snapshot.rollback' @($Id, '{}')
    if ($r.Ok -and $r.Parsed -and $r.Value -is [long]) {
        try { $null = Wait-NasJob $r.Value "rollback to $Id" } catch { Write-Log $_.Exception.Message; return $false }
    }
    return $r.Ok
}

# Waits until the initiator is connected to the NAS LUN again (it
# reconnects by itself once the service is back), or logs in after
# $TimeoutSec; returns the NAS disk.
function Wait-NasBack([string]$Label, [int]$TimeoutSec = 120) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while (@(Get-ConnectedSession $NasTarget).Count -eq 0 -and $sw.Elapsed.TotalSeconds -lt $TimeoutSec) {
        Start-Sleep -Milliseconds 500
    }
    if (@(Get-ConnectedSession $NasTarget).Count -eq 0) {
        Add-Note "${Label}: the initiator did not reconnect to the NAS LUN within $TimeoutSec s; logging in"
    } else {
        Add-Note ('{0}: the initiator was connected to the NAS LUN again {1:N1} s after the service started' -f $Label,
            $sw.Elapsed.TotalSeconds)
    }
    $d = Connect-Nas
    Write-Log "${Label}: the NAS LUN is disk $($d.Number)"
    return $d
}

# ------------------------------------------------------------- the data --

# Writes a new file of $MiB MiB (incompressible) through Windows' file cache
# and flushes it to the drive.
function New-DataFile([string]$Path, [int]$MiB) {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Path) | Out-Null
    $chunk = New-Object byte[] (4MB)
    (New-Object Random).NextBytes($chunk)
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $fs = New-Object IO.FileStream($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read, 4MB)
    try {
        for ($i = 0; $i -lt [math]::Ceiling($MiB / 4); $i++) {
            [BitConverter]::GetBytes([long]$i).CopyTo($chunk, 0)
            $fs.Write($chunk, 0, $chunk.Length)
        }
        $fs.Flush($true)
    } finally {
        $fs.Dispose()
    }
    $sw.Stop()
    Write-Log ('Wrote {0} ({1} MiB) in {2:N1} s' -f $Path, $MiB, $sw.Elapsed.TotalSeconds)
}

# Makes a file whose data was never written through nasdisk: its clusters
# hold whatever the NAS volume holds there, so reading it goes to the NAS
# (nothing of it is in the cache or the write log).
function New-UnwrittenFile([string]$Path, [long]$Bytes) {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Path) | Out-Null
    foreach ($op in 'createnew', 'setvaliddata') {
        $r = Invoke-Native 'fsutil.exe' @('file', $op, $Path, "$Bytes")
        if ($r.ExitCode -ne 0) { throw "fsutil file $op $Path failed: $($r.Output -join ' ')" }
    }
    Write-Log ('Made {0} ({1}) without writing its data' -f $Path, (Format-GiB $Bytes))
}

# DiskSpd's totals: MiB/s, IOPS, average, p99 and max latency in ms; $null
# if the output has none.
function Read-DiskSpdTotals([string]$Text) {
    $m = [regex]::Match($Text, 'Total IO[\s\S]*?total:\s*([\d]+)\s*\|\s*([\d]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)')
    if (-not $m.Success) { return $null }
    $p99 = [regex]::Match($Text, '99th \|[^\r\n]*\|\s*([\d.]+)\s*[\r\n]')
    $max = [regex]::Match($Text, '\n\s*max \|[^\r\n]*\|\s*([\d.]+)\s*[\r\n]')
    return [pscustomobject]@{
        Ios   = [long]$m.Groups[2].Value
        MiBs  = [double]$m.Groups[3].Value
        Iops  = [double]$m.Groups[4].Value
        AvgMs = [double]$m.Groups[5].Value
        P99Ms = $(if ($p99.Success) { [double]$p99.Groups[1].Value } else { $null })
        MaxMs = $(if ($max.Success) { [double]$max.Groups[1].Value } else { $null })
    }
}

function Start-DiskSpdBackground([string]$Label, [string]$File, [string[]]$SpdArgs) {
    $safe = $Label -replace '[^\w.-]+', '_'
    $out = Join-Path $OutDir "diskspd-$safe.txt"
    $allArgs = @('-L', '-Sh') + $SpdArgs + @((ConvertTo-Arg $File))
    Write-Log ('{0}: diskspd {1} (in the background)' -f $Label, ($allArgs -join ' '))
    $p = Start-Process -FilePath $DiskSpd -ArgumentList $allArgs -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError "$out.err"
    $null = $p.Handle
    $job = [pscustomobject]@{ Label = $Label; Process = $p; Out = $out }
    $script:Background.Add($job)
    return $job
}

# Waits for a background DiskSpd and records its totals; $null if it
# failed (its last lines go into the notes).
function Complete-DiskSpdBackground($Job, [int]$TimeoutSec) {
    if (-not $Job.Process.WaitForExit($TimeoutSec * 1000)) {
        Stop-Process -Id $Job.Process.Id -Force -ErrorAction SilentlyContinue
        Add-Note "$($Job.Label): DiskSpd did not finish within $TimeoutSec s"
        return $null
    }
    $Job.Process.WaitForExit()
    $text = Read-SharedText $Job.Out
    $t = Read-DiskSpdTotals $text
    if ($Job.Process.ExitCode -ne 0 -or -not $t) {
        $all = ($text + "`n" + (Read-SharedText "$($Job.Out).err")) -split "`r?`n" | Where-Object { $_ -match '\S' }
        Add-Note ('{0}: DiskSpd failed (exit {1}): {2}' -f $Job.Label, $Job.Process.ExitCode, (@($all | Select-Object -Last 6) -join ' / '))
        return $null
    }
    Add-Result $Job.Label $t.MiBs $t.Iops $t.AvgMs $t.P99Ms ('max {0} ms, {1} I/Os' -f $t.MaxMs, $t.Ios)
    Add-Note ('{0}: {1} MiB/s, {2} IOPS, avg {3} ms, p99 {4} ms, max {5} ms, {6} I/Os' -f $Job.Label, $t.MiBs, $t.Iops,
        $t.AvgMs, $t.P99Ms, $t.MaxMs, $t.Ios)
    return $t
}

# ----------------------------------------------------------------- main --

try {
    Write-Log "nasdisk Phase 3 step 1 (safety) trial, results in $OutDir"
    Disable-QuickEdit
    Write-Log ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' '))
    $repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $Nasdisk))
    try { Add-Note ('nasdisk commit: ' + ((Invoke-Native 'git.exe' @('-C', $repo, 'log', '-1', '--format=%h %s')).Output -join ' ')) } catch { }
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)
    Write-Environment
    Wait-TaskManagerClosed

    # 0. The NAS LUN, what the trial may do on the NAS, no leftover session
    # to the loopback target.
    $nasLun = Connect-Nas
    Initialize-NasControl
    Clear-StaleLoopSession
    $null = Invoke-Nasdisk @('list-disks')

    # 1. Configuration, secret, format, cache, serve, volume.
    $cacheBytes = ConvertFrom-Size $CacheSize
    $free = (Get-PSDrive -Name ($ConfigDir.Substring(0, 1))).Free
    if (Test-Path -LiteralPath $CachePath) { $free += (Get-Item -LiteralPath $CachePath).Length }
    if ($free - $cacheBytes -lt $MinFreeAfterCache) {
        throw "Not enough free space for a $CacheSize cache: $(Format-GiB $free) free, and $(Format-GiB $MinFreeAfterCache) must stay free"
    }
    Write-Config
    $null = Invoke-Nasdisk @('chap-create', '-c', $ConfPath)
    Add-Note "Formatting the NAS test LUN (disk $($nasLun.Number), serial $NasSerial) for nasdisk"
    $null = Invoke-Nasdisk @('image-format', '-c', $ConfPath, '--yes-destroy-data', '--label', $Name)
    # The volume was just formatted, so whatever the old cache's log held
    # for it is moot.
    $null = Invoke-Nasdisk @('cache-create', '-c', $ConfPath, '--replace', '--discard-unwritten')
    $ci = Invoke-Nasdisk @('cache-info', '-c', $ConfPath)
    if (-not ($ci.Output -match 'writes:\s+write-back')) { throw 'The new cache is not in write-back mode' }
    $disk = Start-Disk 'first'
    Test-NasLoginKnown 'first'
    $D = Mount-TrialVolume $disk

    # A. A NAS restart during a copy. The log fills within seconds, so
    # writeback is busy when the service restarts.
    if (-not $SourceDir) { $SourceDir = Find-SteamGame }
    $SourceDir = $SourceDir.TrimEnd('\')
    $leaf = Split-Path -Leaf $SourceDir
    $dest = "${D}:\data\$leaf"
    Add-Note "Test data: $SourceDir"
    $src = Get-TreeHashes $SourceDir
    Add-Note ('Source: {0} files, {1}, hashed in {2:N1} s' -f $src.Files, (Format-GiB $src.Bytes), $src.Seconds)

    $mark = Get-ServeMark
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $copy = Copy-Tree $SourceDir $dest 'robocopy-copyA.txt'
    Start-Sleep -Seconds $RestartAfter
    # What matters is that writeback has unverified data in flight when the
    # NAS restarts (checked below from the log in use). robocopy can be done
    # by then: its writes are still in Windows' file cache, on their way
    # into the write log.
    $busy = Get-LogUsedMiB
    if ($copy.Process.HasExited) { Add-Note "A: robocopy had finished before the restart; Windows was still writing its data out" }
    $took = Set-NasService 'RESTART'
    Add-Note ('A: restarted the NAS''s iSCSI service {0} s into the copy, with {1} MiB of the write log in use; the restart took {2:N1} s' -f
        $RestartAfter, $busy, $took)
    $code = Wait-Copy $copy 'A: copy (the NAS iSCSI service restarted during it)'
    Write-VolumeCache -DriveLetter $D
    $sw.Stop()
    Add-Check 'A: the copy finished' ($code -lt 8) "robocopy exit code $code"
    Add-Result "A: copy (NAS restarted at $RestartAfter s)" ([math]::Round($src.Bytes / 1MB / $sw.Elapsed.TotalSeconds, 0)) `
        $null $null $null "robocopy exit code $code"
    Get-NewStats 'A: copy'
    Wait-WrittenBack 'A: copy'
    Add-LinkNotes $mark 'A'
    $reconnects = Get-WbReconnects $mark
    $outages = @(Find-ServeLines $mark 'NAS link up again').Count
    $fenced = @(Find-ServeLines $mark 'fenced')
    if ($reconnects + $outages -gt 0) {
        Add-Check 'A: serve noticed the NAS restart' $true ('{0} writeback restart(s) from the verified point, {1} link outage(s)' -f
            $reconnects, $outages)
    } elseif ($null -ne $busy -and $busy -lt 64) {
        Add-Note 'A: the restart came while writeback had nothing unverified, so there was nothing to notice (inconclusive)'
    } else {
        Add-Check 'A: serve noticed the NAS restart' $false 'no writeback restart and no link outage in the serve log'
    }
    Add-Check 'A: the NAS volume stayed in use (not fenced)' ($fenced.Count -eq 0) ($fenced -join ' / ')
    Disconnect-Loop
    $disk = Connect-Loop
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    Compare-Hashes $src (Get-TreeHashes $dest) 'A: copy read back after writeback (from the NAS)'
    Get-NewStats 'A: read back'

    # B. The NAS stopped for longer than Windows holds requests to it.
    $uncached = "${D}:\outage\uncached.dat"
    $outFile = "${D}:\outage\outage-write.dat"
    New-UnwrittenFile $uncached 1GB
    New-UnwrittenFile $outFile 2GB
    Write-VolumeCache -DriveLetter $D
    Wait-WrittenBack 'B: files made'
    $nasBefore = $nasLun.Number
    $mark = Get-ServeMark
    $stopAt = Get-Date
    $took = Set-NasService 'STOP'
    Add-Note ('B: stopped the NAS''s iSCSI service (in {0:N1} s); starting it again {1} s after the stop request' -f $took, $OutageSeconds)
    $reader = Start-DiskSpdBackground 'B: 64K random reads of an uncached file' $uncached `
        @("-d$($OutageSeconds + 60)", '-W0', '-r', '-b64K', '-o1', '-t1', '-w0')
    $writer = Start-DiskSpdBackground 'B: 1M writes at 20 MB/s during the outage' $outFile `
        @("-d$OutageSeconds", '-W0', '-b1M', '-o2', '-t1', '-w100', '-g20480', '-Zr')
    $samples = 0
    $loopDown = 0
    $until = $stopAt.AddSeconds($OutageSeconds)
    while ((Get-Date) -lt $until) {
        $samples++
        if (@(Get-ConnectedSession $LoopIqn).Count -eq 0) { $loopDown++ }
        Start-Sleep -Seconds 2
    }
    $took = Set-NasService 'START'
    Add-Note ('B: started the NAS''s iSCSI service {0:N0} s after the stop request (in {1:N1} s)' -f ((Get-Date) - $stopAt).TotalSeconds, $took)
    $nasLun = Wait-NasBack 'B'
    $up = Wait-ServeLine $mark 'NAS link up again' 240
    # Writeback's rate after the outage, not counting the seconds it waited
    # for the NAS.
    $null = Get-WritebackRate
    while (-not $reader.Process.HasExited) {
        $samples++
        if (@(Get-ConnectedSession $LoopIqn).Count -eq 0) { $loopDown++ }
        if (((Get-Date) - $stopAt).TotalSeconds -gt $OutageSeconds + 360) { break }
        Start-Sleep -Seconds 2
    }
    $read = Complete-DiskSpdBackground $reader 120
    $wrote = Complete-DiskSpdBackground $writer 120
    Add-LinkNotes $mark 'B'
    $down = @(Find-ServeLines $mark 'NAS link down')
    Add-Check 'B: serve kept running' (-not $script:Serve.Process.HasExited) ''
    Add-Check 'B: the nasdisk drive stayed connected' ($loopDown -eq 0 -and @(Get-ConnectedSession $LoopIqn).Count -gt 0) `
        "$loopDown of $samples checks found it disconnected"
    Add-Check 'B: serve saw the NAS go and come back' ($down.Count -gt 0 -and $null -ne $up) $(if ($up) { $up } else { 'serve logged no "NAS link up again"' })
    if (-not $up) { throw 'B: the NAS link did not come back; the rest of the trial needs it' }
    if ($up -notmatch 'opened again') { Add-Note 'B: the NAS disk was not opened again (Windows kept it through the outage)' }
    Add-Note "B: the NAS LUN was disk $nasBefore before the outage and is disk $($nasLun.Number) now"
    $detail = if ($read) { 'the longest read took {0:N1} s' -f ($read.MaxMs / 1000) } else { 'DiskSpd reported a failed read' }
    Add-Check 'B: reads waited for the NAS and then completed' ($null -ne $read) $detail
    $detail = if ($wrote) { 'avg {0} ms, max {1} ms' -f $wrote.AvgMs, $wrote.MaxMs } else { 'DiskSpd reported a failed write' }
    Add-Check 'B: writes went on during the outage' ($null -ne $wrote) $detail
    $hashOut = Get-Sha256 $outFile
    Get-NewStats 'B: outage'
    Wait-WrittenBack 'B: after the outage'
    Test-VolumeScan $D 'B: after the outage'

    # The NAS alone must now hold everything: discard the cache.
    Disconnect-Loop
    $summary = @(Find-ServeLines $mark 'commands since the target started')
    if ($summary.Count -gt 0) { Add-Note "B: target: $($summary[-1])" }
    Wait-WrittenBack 'B: logout'
    Start-Sleep -Seconds 3
    Stop-Serve
    Add-Check 'B: the clean stop released the volume' (-not (Test-ImageDirty)) ''
    $r = Invoke-Nasdisk @('cache-discard', '-c', $ConfPath, '--yes')
    Add-Check 'B: cache-discard emptied the cache' (($r.Output -join ' ') -match 'Discarded') ''
    $disk = Start-Disk 'after-discard'
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    $outFile = "${D}:\outage\outage-write.dat"
    Compare-Hashes $src (Get-TreeHashes $dest) 'B: copy read from the NAS alone (cache discarded)'
    $hashOut2 = Get-Sha256 $outFile
    Add-Check 'B: the file written during the outage reads the same from the NAS alone' ($hashOut2 -eq $hashOut) ''
    Get-NewStats 'B: read back'

    # C. A rollback to a snapshot taken while serve ran.
    Write-VolumeCache -DriveLetter $D
    Wait-WrittenBack 'C: before the snapshot'
    $snap = New-NasSnapshot ('nasdisk-trial-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
    $later = "${D}:\after-snapshot"
    New-DataFile "$later\b.dat" 256
    Write-VolumeCache -DriveLetter $D
    Wait-WrittenBack 'C: a file written after the snapshot'
    New-DataFile "$later\c.dat" $RollbackWriteMiB
    Write-VolumeCache -DriveLetter $D
    Disconnect-Loop
    $null = Stop-ServeHard
    # Read-only: what the log holds that the NAS lacks.
    $pending = Invoke-Nasdisk @('cache-discard', '-c', $ConfPath) -AllowFailure
    $hasRecords = ($pending.Output -join ' ') -match 'holds writes that have not reached the NAS'
    $null = Set-NasService 'STOP'
    $rolled = Invoke-NasRollback $snap
    $null = Set-NasService 'START'
    $nasLun = Wait-NasBack 'C'
    if (-not $rolled) {
        Add-Note "C: the rollback to $snap failed (does $Zvol have newer snapshots?); skipping the rest of part C"
        $disk = Start-Disk 'no-rollback'
        $D = Mount-TrialVolume $disk
        Remove-NasSnapshot
    } else {
        Add-Note "C: rolled $Zvol back to $snap"
        if ($hasRecords) {
            $refusal = $null
            try { Start-Serve 'rolled-back' } catch { $refusal = $_.Exception.Message }
            if ($null -eq $refusal) {
                Add-Check 'C: serve refused the rolled-back volume' $false 'serve started on it with writes in its log'
                Stop-Serve
            } else {
                $why = @($refusal -split "`r?`n" | Where-Object { $_ -match 'older than this cache' } | Select-Object -First 1)
                $detail = if ($why.Count -gt 0) { ($why[0] -replace '^\s*[\d.]+\s+\w+\s+', '') } else { $refusal }
                Add-Check 'C: serve refused the rolled-back volume' ($why.Count -gt 0) $detail
            }
            $r = Invoke-Nasdisk @('cache-discard', '-c', $ConfPath, '--yes')
            Add-Check 'C: cache-discard dropped the log and released the volume' (($r.Output -join ' ') -match 'released the volume') ''
            $disk = Start-Disk 'after-rollback'
        } else {
            Add-Note 'C: writeback had caught up before serve was killed, so the log held nothing: serve should start cold, not refuse'
            $disk = Start-Disk 'after-rollback'
            $cold = @(Find-ServeLines 0 'cold start: the volume is older than this cache')
            Add-Check 'C: serve started cold on the rolled-back volume' ($cold.Count -gt 0) $(if ($cold.Count) { $cold[0] } else { '' })
        }
        $D = Mount-TrialVolume $disk
        Test-VolumeScan $D 'C: the rolled-back volume'
        Compare-Hashes $src (Get-TreeHashes "${D}:\data\$leaf") 'C: copy on the rolled-back volume'
        Add-Check 'C: the outage file is as it was at the snapshot' ((Get-Sha256 "${D}:\outage\outage-write.dat") -eq $hashOut) ''
        Add-Check 'C: the files written after the snapshot are gone' (-not (Test-Path -LiteralPath "${D}:\after-snapshot")) ''
        Get-NewStats 'C: rolled back'
        Remove-NasSnapshot
    }

    # 2. A clean stop must release the volume.
    Disconnect-Loop
    Wait-WrittenBack 'end: logout'
    Start-Sleep -Seconds 3
    Stop-Serve
    Add-Check 'end: the clean stop released the volume' (-not (Test-ImageDirty)) ''
} catch {
    $failures.Add("main: $($_.Exception.Message)")
    Write-Log "FAILED: $($_.Exception.Message)"
    Write-Log "$($_.ScriptStackTrace)"
} finally {
    foreach ($c in $script:Copies) {
        if (-not $c.Process.HasExited) {
            Write-Log "Stopping robocopy (PID $($c.Process.Id)), which was still running"
            Stop-Process -Id $c.Process.Id -Force -ErrorAction SilentlyContinue
            $null = $c.Process.WaitForExit(10000)
        }
    }
    foreach ($b in $script:Background) {
        if (-not $b.Process.HasExited) {
            Write-Log "Stopping DiskSpd (PID $($b.Process.Id)), which was still running"
            Stop-Process -Id $b.Process.Id -Force -ErrorAction SilentlyContinue
            $null = $b.Process.WaitForExit(10000)
        }
    }
    if ($script:NasStopped) {
        try {
            $null = Set-NasService 'START'
            Add-Note "NAS: started its $NasService service again (the trial had stopped it)"
        } catch {
            Add-Note "LEFT ON THE NAS: its $NasService service could not be started again ($($_.Exception.Message)); start it in the TrueNAS web UI (System, Services)"
            $failures.Add("the NAS's $NasService service is not running")
        }
    }
    if ($script:Snapshot) { try { Remove-NasSnapshot } catch { Write-Log "Snapshot: $($_.Exception.Message)" } }
    Stop-Disk
    # A session whose serve died stays, reconnecting, until logged out.
    try { Clear-StaleLoopSession } catch { $failures.Add("logout: $($_.Exception.Message)"); Write-Log $_.Exception.Message }
    try { $null = Invoke-Nasdisk @('cache-info', '-c', $ConfPath) -AllowFailure } catch { }
    try { $null = Invoke-Nasdisk @('image-info', '-c', $ConfPath) -AllowFailure } catch { }
    try { Write-SystemEvents $trialStart } catch { Write-Log "System log: $($_.Exception.Message)" }
    $checks = @($notes | Where-Object { $_ -like 'CHECK *' })
    $passed = @($checks | Where-Object { $_ -match ': passed' }).Count
    $text = ($results | Select-Object Test, 'MiB/s', IOPS, AvgMs, P99Ms, Note | Format-Table -AutoSize | Out-String -Width 220)
    $text += "`r`nChecks: $passed of $($checks.Count) passed`r`n" + ($checks -join "`r`n") + "`r`n"
    $text += "`r`nNotes:`r`n" + ($notes -join "`r`n") + "`r`n"
    if ($failures.Count -gt 0) { $text += "`r`nFailures:`r`n" + ($failures -join "`r`n") + "`r`n" }
    try { $results | Export-Csv -NoTypeInformation -LiteralPath (Join-Path $OutDir 'results.csv') } catch { }
    Set-Content -LiteralPath (Join-Path $OutDir 'summary.txt') -Value $text
    Write-Host $text
}
if ($failures.Count -gt 0) { exit 1 }
