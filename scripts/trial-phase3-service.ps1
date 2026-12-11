<#
.SYNOPSIS
    Phase 3, step 3 trial: the Windows service. nasdisk installed as the
    service nasdisk-<Name> on this PC, with the TrueNAS test LUN as the NAS
    volume: it logs the drive in itself, survives being killed during a
    copy, refuses to stop while a program holds the drive and names it,
    detaches, and (with -Reboot) dismounts the drive at shutdown and serves
    it again at boot.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1. Changes nothing
    on the NAS.

    0. Logs in to the TrueNAS test LUN if needed and checks it. Logs out a
       session to the loopback target left by an earlier run, and removes a
       nasdisk-<Name> service left by one.
    1. Writes the configuration (a write log of -LogSize, and the NAS login
       settings, so that the service can log in to the NAS itself at boot),
       makes the loopback CHAP secret, FORMATS THE TEST LUN FOR NASDISK
       (everything on it is lost), replaces the cache file with a new one,
       INSTALLS THE SERVICE (nasdisk.exe is copied to
       %ProgramFiles%\nasdisk; the service starts at boot) and starts it.
       The service logs the initiator in to the drive; the script makes an
       NTFS volume on it.
    A. Kills the service during a copy (by default the largest Steam game
       of at most -MaxSourceBytes; the Steam library is only read). Windows
       must restart it within seconds, the initiator must reconnect without
       losing the disk, and the copy must finish.
    B. Holds a file open on the drive. Windows' own stop (sc stop) must be
       refused (the service does not take it), and `nasdisk stop` must be
       refused, naming the program, with the service still serving. Once
       the file is closed, `nasdisk stop` must stop it, logging the drive
       out.
    C. Starts the service again: the cache must be warm and the copy must
       read back. Shows a test alert: a message box "nasdisk test alert"
       appears on this screen (click OK).
    D. Writes a file, then detaches: the service must write everything back,
       release the volume and stop. The cache is then emptied
       (cache-discard, which must find nothing in the write log that the NAS
       lacks), so that, started again, the service starts cold and
       everything must read back from the NAS.
    E. Only with -Reboot: writes one more file, registers a one-time task
       that runs this script again, elevated, when you next sign in
       (-AfterReboot), and RESTARTS WINDOWS 30 s later (cancel with
       shutdown /a). After the restart the task checks that the service
       dismounted the drive at shutdown, started at boot (logging in to the
       NAS itself if Windows had not), serves the drive warm with a clean
       volume, and that every file reads back; then it removes the task.
    2. Stops the service and removes it (and %ProgramFiles%\nasdisk, if
       this trial made it). With -Reboot, the run after the restart does
       this.

    Each check is a "CHECK ...: passed/FAILED" line in the notes. The
    service logs statistics every second to <ConfigDir>\<Name>.log, and its
    status to <ConfigDir>\<Name>.status. Results: log.txt, summary.txt (and
    summary-after-reboot.txt), robocopy output, copies of the service's log
    and status file, and events.txt in -OutDir.

    Task Manager must be closed: it holds every disk open, and Windows then
    refuses to log out of the nasdisk drive. The script waits for it.

.EXAMPLE
    .\trial-phase3-service.ps1
.EXAMPLE
    .\trial-phase3-service.ps1 -Reboot
#>
[CmdletBinding()]
param(
    # Default: the release build of the worktree this script is in.
    [string]$Nasdisk,
    [string]$OutDir = "$env:USERPROFILE\Documents\claude\nasdisk-trial\results\phase3-service-$(Get-Date -Format 'yyyyMMdd-HHmmss')",
    [string]$ConfigDir = "$env:ProgramData\nasdisk",
    [string]$Name = 'trial',
    [string]$CacheSize = '32G',
    [string]$LogSize = '4G',
    [long]$MinFreeAfterCache = 15GB,

    # The NAS test LUN.
    [string]$NasPortal = (& "$PSScriptRoot\trial-defaults.ps1" NasPortal),
    [int]$NasPort = 3260,
    [string]$NasTarget = (& "$PSScriptRoot\trial-defaults.ps1" NasTarget),
    [string]$NasUser = (& "$PSScriptRoot\trial-defaults.ps1" NasUser),
    [string]$NasChapFile = "$env:USERPROFILE\.nasdisk\nas-chap.txt",
    [string]$NasSerial = (& "$PSScriptRoot\trial-defaults.ps1" NasSerial),
    [long]$NasSizeBytes = 100GB,

    # What to copy; by default the largest Steam game of 1 GiB to this size.
    [string]$SourceDir,
    [long]$MaxSourceBytes = 12GB,

    # Restart Windows at the end (part E), and the run after the restart.
    [switch]$Reboot,
    [switch]$AfterReboot
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Here rather than in param(): the first launch with powershell.exe -File
# ended at once, before writing anything, and a $PSScriptRoot default in
# param() is the one step before that which the other trial scripts lack.
if (-not $Nasdisk) { $Nasdisk = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\target\release\nasdisk.exe')) }

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
$TaskName = 'nasdisk-trial-after-reboot'
$StateFile = Join-Path $OutDir 'reboot-state.xml'
if ($AfterReboot) {
    if (-not (Test-Path -LiteralPath $StateFile)) { throw "No ${StateFile}: pass the -OutDir of the run before the restart" }
    $state = Import-Clixml -LiteralPath $StateFile
    # The settings of the run before the restart.
    $Nasdisk = $state.Nasdisk
    $ConfigDir = $state.ConfigDir
    $Name = $state.Name
    $NasTarget = $state.NasTarget
    $NasSerial = $state.NasSerial
    $NasSizeBytes = $state.NasSizeBytes
}
if (-not (Test-Path -LiteralPath $Nasdisk)) { throw "Not found: $Nasdisk" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$results = New-Object System.Collections.Generic.List[object]
$notes = New-Object System.Collections.Generic.List[string]
$failures = New-Object System.Collections.Generic.List[string]

$ConfPath = Join-Path $ConfigDir "$Name.conf"
$CachePath = Join-Path $ConfigDir "$Name-cache.bin"
$LoopChapFile = Join-Path $ConfigDir "$Name-chap.txt"
$StatusPath = Join-Path $ConfigDir "$Name.status"
$ServiceLog = Join-Path $ConfigDir "$Name.log"
$ServiceName = "nasdisk-$Name"
$InstallDir = Join-Path $env:ProgramFiles 'nasdisk'
$LoopIqn = "iqn.2026-12.local.nasdisk:$Name"
$LoopUser = 'nasdisk'
$LoopPortal = '127.0.0.1'
$LoopPort = 3260
$VirtualBytes = $NasSizeBytes - 1MB
$script:AllowAnyPid = $false
$script:Serve = $null
$script:Drive = $null
$script:StatsSeen = 0
$script:TrialName = 'trial-phase3-service.ps1'
$script:Io = 'overlapped'
$script:LogSize = $LogSize
$script:Copies = New-Object System.Collections.Generic.List[object]
$script:Held = $null
$script:Installed = $false
$script:RebootScheduled = $false
$script:MadeInstallDir = $false
$trialStart = Get-Date
$inv = [Globalization.CultureInfo]::InvariantCulture

. (Join-Path $PSScriptRoot 'trial-common.ps1')

# ------------------------------------------------------------ the service --

# The status file's keys and values (empty if it cannot be read just now).
function Read-Status {
    $map = @{}
    $text = ''
    for ($i = 0; $i -lt 5; $i++) {
        try { $text = Read-SharedText $StatusPath; break } catch { Start-Sleep -Milliseconds 100 }
    }
    foreach ($l in ($text -split "`r?`n")) {
        $at = $l.IndexOf(' = ')
        if ($l.TrimStart().StartsWith('#') -or $at -lt 1) { continue }
        $map[$l.Substring(0, $at).Trim()] = $l.Substring($at + 3).Trim()
    }
    return $map
}

function Get-StatusLong($St, [string]$Key) {
    [long]$v = -1
    if ($St.ContainsKey($Key) -and [long]::TryParse([string]$St[$Key], [ref]$v)) { return $v }
    return -1
}

function Get-ServiceState {
    $s = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if ($s) { return [string]$s.Status }
    return 'NotInstalled'
}

function Get-ServicePid {
    $s = Get-CimInstance Win32_Service -Filter "Name='$ServiceName'" -ErrorAction SilentlyContinue
    if ($s) { return [int]$s.ProcessId }
    return 0
}

# Waits until the service, in a process other than $NotPid, serves the
# drive with the initiator logged in; returns the status.
function Wait-Serving([int]$TimeoutSec = 180, [int]$NotPid = 0) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $st = @{}
    while ($sw.Elapsed.TotalSeconds -lt $TimeoutSec) {
        $svcPid = Get-ServicePid
        $st = Read-Status
        if ($svcPid -ne 0 -and $svcPid -ne $NotPid -and [string]$st['pid'] -eq "$svcPid" -and $st['state'] -eq 'serving' -and
            ([string]$st['drive']) -like 'logged in, disk *') {
            return $st
        }
        Start-Sleep -Milliseconds 250
    }
    throw ('The service did not serve the drive within {0} s (service {1}; status: state {2}, drive {3}, error {4})' -f
        $TimeoutSec, (Get-ServiceState), $st['state'], $st['drive'], $st['error'])
}

function Get-ServiceLogLines { return @((Read-SharedText $ServiceLog) -split "`r?`n") }

# How many lines the service's log has: a mark to search from.
function Get-ServiceLogMark { return @(Get-ServiceLogLines).Count }

# A line of the service's log without its time, seconds and level.
function Get-LineText([string]$Line) { return ($Line -replace '^\S+ \S+\s+[\d.]+\s+\w+\s+', '') }

# The lines of the service's log from $Mark on (and before $Before) whose
# text (without the time and level) matches $Pattern; with -Raw the whole
# lines, else the text (callers wrap this in @()).
function Find-ServiceLog([int]$Mark, [string]$Pattern, [switch]$Raw, [int]$Before = [int]::MaxValue) {
    $lines = @(Get-ServiceLogLines)
    $found = New-Object System.Collections.Generic.List[string]
    $end = [math]::Min([long]$lines.Count, [long]$Before - 1)
    for ($i = [math]::Max(0, $Mark - 1); $i -lt $end; $i++) {
        $text = Get-LineText $lines[$i]
        if ($text -match $Pattern) {
            if ($Raw) { $found.Add($lines[$i]) } else { $found.Add($text) }
        }
    }
    return $found.ToArray()
}

# The mark of the last line from $Mark on that matches $Pattern ($Mark if
# none does).
function Get-LastMatchMark([int]$Mark, [string]$Pattern) {
    $lines = @(Get-ServiceLogLines)
    for ($i = $lines.Count - 1; $i -ge [math]::Max(0, $Mark - 1); $i--) {
        if ((Get-LineText $lines[$i]) -match $Pattern) { return $i + 1 }
    }
    return $Mark
}

# The time (UTC) at the start of a raw line of the service's log.
function Get-LineTime([string]$Line) {
    $m = [regex]::Match($Line, '^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{3})Z')
    if (-not $m.Success) { return $null }
    return [datetime]::ParseExact($m.Groups[1].Value, 'yyyy-MM-dd HH:mm:ss.fff', $inv,
        [Globalization.DateTimeStyles]::AssumeUniversal -bor [Globalization.DateTimeStyles]::AdjustToUniversal)
}

# The drive's serial number, from the service's newest "serving" line.
function Get-DriveSerial {
    $m = [regex]::Matches((Read-SharedText $ServiceLog), 'serving \S+ \(serial (NASDISK[0-9A-F]+)\)')
    if ($m.Count -eq 0) { throw 'The service log does not say the drive serial number' }
    return $m[$m.Count - 1].Groups[1].Value
}

# The drive's disk, checked, once Windows shows it online.
function Get-DriveDisk {
    $s = @(Get-ConnectedSession $LoopIqn)
    if ($s.Count -eq 0) { throw "The initiator has no session to $LoopIqn" }
    $disk = Get-CheckedDisk -Session $s[0] -SizeBytes $VirtualBytes -Serial (Get-DriveSerial) -Vendor 'NASDISK'
    for ($i = 0; $i -lt 40 -and ($disk.IsOffline -or $disk.IsReadOnly); $i++) {
        Start-Sleep -Milliseconds 250
        $disk = Get-Disk -Number $disk.Number
    }
    if ($disk.IsOffline -or $disk.IsReadOnly) {
        throw "The service did not bring disk $($disk.Number) online and writable (offline $($disk.IsOffline), read-only $($disk.IsReadOnly))"
    }
    return $disk
}

# nasdisk stop (or detach) until it is not refused, for up to a minute:
# something like Windows Defender can hold a file on the drive for a
# moment. Returns the last result and how many tries it took.
function Invoke-Release([string]$Command) {
    $r = $null
    for ($try = 1; $try -le 7; $try++) {
        Wait-TaskManagerClosed
        $r = Invoke-Nasdisk @($Command, '-c', $ConfPath) -AllowFailure
        $out = $r.Output -join ' '
        if ($r.ExitCode -eq 0 -or $out -notmatch 'refused to') { break }
        Add-Note "$Command refused (try $try): $out"
        Start-Sleep -Seconds 10
    }
    return [pscustomobject]@{ Result = $r; Tries = $try }
}

# nasdisk events (Application log) with id $Id since $Since. Like every
# function here, its array reaches the caller unrolled: one event comes as
# the event itself, which has no Count under Set-StrictMode, so callers wrap
# the call in @().
function Get-NasdiskEvents([datetime]$Since, [int]$Id) {
    return @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'nasdisk'; Id = $Id; StartTime = $Since } `
            -ErrorAction SilentlyContinue)
}

# Service Control Manager events about this service since $Since.
function Get-ScmEvents([datetime]$Since, [int]$Id) {
    return @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager'; Id = $Id; StartTime = $Since } `
            -ErrorAction SilentlyContinue | Where-Object { ([string]$_.Message) -match "nasdisk $Name\b" })
}

# The nasdisk and Service Control Manager events since $Since, into the
# notes and service-events.txt.
function Write-ServiceEvents([datetime]$Since, [string]$File) {
    $ev = @()
    $ev += @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'nasdisk'; StartTime = $Since } -ErrorAction SilentlyContinue)
    $ev += @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Service Control Manager'; StartTime = $Since } `
            -ErrorAction SilentlyContinue | Where-Object { ([string]$_.Message) -match "nasdisk $Name\b" })
    $lines = foreach ($e in @($ev | Sort-Object TimeCreated)) {
        '{0:HH:mm:ss.fff}  {1} {2} ({3}): {4}' -f $e.TimeCreated, $e.ProviderName, $e.Id, $e.LevelDisplayName,
            (([string]$e.Message -split "`r?`n")[0])
    }
    Set-Content -LiteralPath (Join-Path $OutDir $File) -Value ($lines -join "`r`n")
    foreach ($g in @($ev | Group-Object ProviderName, Id)) {
        $e = $g.Group[0]
        Add-Note ('Event log: {0} event {1} x{2} (first at {3:HH:mm:ss}): {4}' -f $e.ProviderName, $e.Id, $g.Count, $e.TimeCreated,
            (([string]$e.Message -split "`r?`n")[0]))
    }
}

function Save-ServiceFiles([string]$Suffix) {
    foreach ($f in @($ServiceLog, $StatusPath)) {
        if (Test-Path -LiteralPath $f) {
            $leaf = [IO.Path]::GetFileNameWithoutExtension($f) + "$Suffix" + [IO.Path]::GetExtension($f)
            Set-Content -LiteralPath (Join-Path $OutDir $leaf) -Value (Read-SharedText $f)
        }
    }
}

# Waits until the write log is (nearly) empty, per the status file.
function Wait-LogEmpty([string]$Label, [int]$TimeoutSec = 600) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $TimeoutSec) {
        $used = Get-StatusLong (Read-Status) 'log_used_bytes'
        if ($used -ge 0 -and $used -le 1MB) {
            Write-Log ('{0}: the write log is empty ({1:N0} s)' -f $Label, $sw.Elapsed.TotalSeconds)
            return
        }
        Start-Sleep -Seconds 1
    }
    throw "${Label}: writeback did not catch up within $TimeoutSec s"
}

# Hashes $Root and compares it with $Expected; a check line says whether
# every file matched.
function Test-SameFiles($Expected, [string]$Root, [string]$Label) {
    $before = $failures.Count
    $actual = Get-TreeHashes $Root
    Compare-Hashes $Expected $actual $Label
    Add-Check "${Label}: every file matches" ($failures.Count -eq $before) ''
}

# Compares single files with their expected hashes ($Files maps the path
# to the hash).
function Test-SameHashes([hashtable]$Files, [string]$Label) {
    $bad = @()
    foreach ($k in $Files.Keys) {
        $h = if (Test-Path -LiteralPath $k) { Get-Sha256 $k } else { 'missing' }
        if ($h -ne $Files[$k]) { $bad += "$k ($h)" }
    }
    Add-Check "${Label}: $($Files.Count) file(s) match" ($bad.Count -eq 0) ($bad -join '; ')
}

# Stops and removes the service (and the program folder this trial made),
# then checks that the clean stop released the volume.
function Remove-TrialService([switch]$CheckReleased) {
    if ((Get-ServiceState) -eq 'NotInstalled') { return }
    if ((Get-ServiceState) -eq 'Running') {
        try { Wait-LogEmpty 'end' 900 } catch { Add-Note $_.Exception.Message }
    }
    $u = $null
    for ($try = 1; $try -le 7; $try++) {
        Wait-TaskManagerClosed
        $u = Invoke-Nasdisk @('service', 'uninstall', '-c', $ConfPath) -AllowFailure
        if ($u.ExitCode -eq 0 -or ($u.Output -join ' ') -notmatch 'refused to') { break }
        Start-Sleep -Seconds 10
    }
    Add-Check 'end: the service was stopped and removed' ($u.ExitCode -eq 0 -and (Get-ServiceState) -eq 'NotInstalled') `
        ($u.Output -join ' ')
    if ($script:MadeInstallDir -and (Test-Path -LiteralPath $InstallDir)) {
        try { Remove-Item -LiteralPath $InstallDir -Recurse -Force; Write-Log "Removed $InstallDir" } catch { Add-Note "Could not remove ${InstallDir}: $($_.Exception.Message)" }
    }
    if ($CheckReleased -and (Get-ServiceState) -eq 'NotInstalled') {
        Add-Check 'end: the clean stop released the volume' (-not (Test-ImageDirty)) ''
    }
}

# Copies the service's files and events into the results and writes the
# summary.
function Write-Summary([string]$File) {
    $suffix = if ($AfterReboot) { '-after-reboot' } else { '' }
    try { Save-ServiceFiles $suffix } catch { Write-Log "Saving the service files: $($_.Exception.Message)" }
    try { Write-SystemEvents $trialStart "events$suffix.txt" } catch { Write-Log "System log: $($_.Exception.Message)" }
    try { Write-ServiceEvents $trialStart "service-events$suffix.txt" } catch { Write-Log "Event log: $($_.Exception.Message)" }
    $checks = @($notes | Where-Object { $_ -like 'CHECK *' })
    $passed = @($checks | Where-Object { $_ -match ': passed' }).Count
    $text = ($results | Select-Object Test, 'MiB/s', Note | Format-Table -AutoSize | Out-String -Width 220)
    $text += "`r`nChecks: $passed of $($checks.Count) passed`r`n" + ($checks -join "`r`n") + "`r`n"
    $text += "`r`nNotes:`r`n" + ($notes -join "`r`n") + "`r`n"
    if ($failures.Count -gt 0) { $text += "`r`nFailures:`r`n" + ($failures -join "`r`n") + "`r`n" }
    Set-Content -LiteralPath (Join-Path $OutDir $File) -Value $text
    Write-Host $text
}

# ------------------------------------------------------- after the restart --

if ($AfterReboot) {
    try {
        Write-Log "nasdisk Phase 3 step 3 (service) trial, after the restart; results in $OutDir"
        try { Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false; Write-Log "Removed the task $TaskName" } catch { Add-Note "Removing the task $TaskName`: $($_.Exception.Message)" }
        $script:MadeInstallDir = $state.MadeInstallDir
        $boot = (Get-CimInstance Win32_OperatingSystem).LastBootUpTime
        $trialStart = $state.RebootAt
        Add-Note ('Windows was restarted at {0:HH:mm:ss} and started at {1:HH:mm:ss}' -f $state.RebootAt, $boot)

        # The shutdown, from the service's log of the run before; the boot's
        # run starts at its "service is starting" line.
        $st = Wait-Serving 600
        $markBoot = Get-LastMatchMark $state.LogMark 'service is starting \(process'
        if ($markBoot -eq $state.LogMark) { throw 'The service log shows no start since the restart' }
        $raw = @(Find-ServiceLog $state.LogMark 'Windows is shutting down|flushed and dismounted|could not dismount|logged the drive out|session is gone already|logout at shutdown|could not log the drive out|took disk \d+ offline|closed: the cache map was saved|not yet on the NAS|totals:' -Raw -Before $markBoot)
        foreach ($l in $raw) { Add-Note ('service at shutdown: ' + (Get-LineText $l)) }
        $began = @($raw | Where-Object { $_ -match 'Windows is shutting down' } | Select-Object -First 1)
        $closed = @($raw | Where-Object { $_ -match 'closed: the cache map was saved' } | Select-Object -First 1)
        Add-Check 'E: at shutdown the service was told in time (preshutdown)' ($began.Count -eq 1) ''
        $dismounted = @($raw | Where-Object { $_ -match 'flushed and dismounted' })
        Add-Check 'E: it flushed and dismounted the volume' ($dismounted.Count -ge 1) ''
        $out = @($raw | Where-Object { $_ -match 'logged the drive out|session is gone already' })
        Add-Check 'E: it logged the drive out' ($out.Count -ge 1) ''
        Add-Check 'E: it closed the cache' ($closed.Count -eq 1) ''
        if ($began.Count -eq 1 -and $closed.Count -eq 1) {
            $t0 = Get-LineTime $began[0]
            $t1 = Get-LineTime $closed[0]
            if ($t0 -and $t1) { Add-Note ('E: the shutdown took the service {0:N1} s' -f ($t1 - $t0).TotalSeconds) }
        }

        # The start at boot.
        $started = @(Find-ServiceLog $markBoot 'service is starting \(process' -Raw | Select-Object -First 1)
        $servingAt = @(Find-ServiceLog $markBoot 'the drive is disk \d+' -Raw | Select-Object -First 1)
        if ($started.Count -eq 1 -and $servingAt.Count -eq 1) {
            $t0 = Get-LineTime $started[0]
            $t1 = Get-LineTime $servingAt[0]
            if ($t0 -and $t1) {
                Add-Note ('E: the service started {0:N0} s after Windows did, and the drive was there {1:N0} s later' -f
                    ($t0.ToLocalTime() - $boot).TotalSeconds, ($t1 - $t0).TotalSeconds)
            }
        }
        Add-Check 'E: the service started at boot and serves the drive' ($st['state'] -eq 'serving') "drive: $($st['drive'])"
        foreach ($l in @(Find-ServiceLog $markBoot '^(NAS login|logging in to the NAS|logged in to the NAS|waiting for the NAS volume|still waiting for the NAS volume|the NAS volume is there|Windows logs in to|cannot log in to the NAS|the initiator has a session|logged the drive in|the drive is already logged in|warm start|cold start|write-back:|the drive is disk)')) {
            Add-Note "service at boot: $l"
        }
        $warm = @(Find-ServiceLog $markBoot '^(warm|cold) start')
        Add-Check 'E: the cache was warm after the restart' ($warm.Count -ge 1 -and $warm[-1] -like 'warm start*') $(if ($warm.Count) { $warm[-1] } else { '' })
        $disk = Get-DriveDisk
        $D = Mount-TrialVolume $disk
        Add-Note "E: the drive is disk $($disk.Number), volume ${D}: (before the restart $($state.Drive):)"
        $r = Invoke-Native 'fsutil.exe' @('dirty', 'query', "${D}:")
        $dirtyText = ($r.Output -join ' ').Trim()
        Add-Check 'E: the volume was not dirty at boot' ($r.ExitCode -eq 0 -and $dirtyText -match 'NOT Dirty') $dirtyText
        Test-VolumeScan $D 'E'
        $unexpected = @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; Id = 6008; StartTime = $state.RebootAt } -ErrorAction SilentlyContinue)
        Add-Check 'E: Windows shut down cleanly (no event 6008)' ($unexpected.Count -eq 0) ''

        # The data.
        $dest = $state.Dest -replace '^[A-Z]:', "${D}:"
        Test-SameFiles $state.Source $dest 'E: the copy read back after the restart'
        $files = @{}
        foreach ($k in $state.Files.Keys) { $files[($k -replace '^[A-Z]:', "${D}:")] = $state.Files[$k] }
        Test-SameHashes $files 'E: the files written before the restart'
        Wait-LogEmpty 'E: the log from before the restart' 900
        Add-Note ('E: status after the read-back: reads {0}; log {1}' -f (Read-Status)['reads'], (Read-Status)['log'])

        Remove-TrialService -CheckReleased
        Clear-StaleLoopSession
    } catch {
        $failures.Add("after the restart: $($_.Exception.Message)")
        Write-Log "FAILED: $($_.Exception.Message)"
        Write-Log "$($_.ScriptStackTrace)"
        try { Remove-TrialService } catch { $failures.Add("removing the service: $($_.Exception.Message)") }
    } finally {
        Write-Summary 'summary-after-reboot.txt'
    }
    if ($failures.Count -gt 0) { exit 1 }
    exit 0
}

# ----------------------------------------------------------------- main --

try {
    Write-Log "nasdisk Phase 3 step 3 (service) trial, results in $OutDir"
    Disable-QuickEdit
    Write-Log ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' '))
    $repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $Nasdisk))
    try { Add-Note ('nasdisk commit: ' + ((Invoke-Native 'git.exe' @('-C', $repo, 'log', '-1', '--format=%h %s')).Output -join ' ')) } catch { }
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)
    Wait-TaskManagerClosed
    if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) {
        Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
        Add-Note "Removed the task $TaskName left by an earlier run"
    }

    # 0. A service left by an earlier run, the NAS LUN, and no leftover
    # session to the loopback target.
    if ((Get-ServiceState) -ne 'NotInstalled') {
        Add-Note "Removing the service $ServiceName left by an earlier run"
        $null = Invoke-Nasdisk @('service', 'uninstall', '-c', $ConfPath)
    }
    # The service's log and status file start afresh with this trial.
    foreach ($f in @($ServiceLog, "$ServiceLog.old", $StatusPath)) {
        if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force }
    }
    $nasLun = Connect-Nas
    Clear-StaleLoopSession
    $null = Invoke-Nasdisk @('list-disks')

    # 1. Configuration, secret, format, cache, service, volume.
    $cacheBytes = ConvertFrom-Size $CacheSize
    $free = (Get-PSDrive -Name ($ConfigDir.Substring(0, 1))).Free
    if (Test-Path -LiteralPath $CachePath) { $free += (Get-Item -LiteralPath $CachePath).Length }
    if ($free - $cacheBytes -lt $MinFreeAfterCache) {
        throw "Not enough free space for a $CacheSize cache: $(Format-GiB $free) free, and $(Format-GiB $MinFreeAfterCache) must stay free"
    }
    if (-not (Test-Path -LiteralPath $NasChapFile)) { throw "NAS CHAP secret file not found: $NasChapFile" }
    Write-Config
    # The NAS login the service makes at boot when Windows has none.
    Add-Content -LiteralPath $ConfPath -Encoding ASCII -Value @(
        "nas_target = $NasTarget",
        "nas_portal = ${NasPortal}:$NasPort",
        "nas_chap_user = $NasUser",
        "nas_chap_secret_file = $NasChapFile"
    )
    Copy-Item -LiteralPath $ConfPath -Destination (Join-Path $OutDir "$Name-service.conf") -Force
    $null = Invoke-Nasdisk @('chap-create', '-c', $ConfPath)
    Add-Note "Formatting the NAS test LUN (disk $($nasLun.Number), serial $NasSerial) for nasdisk"
    $null = Invoke-Nasdisk @('image-format', '-c', $ConfPath, '--yes-destroy-data', '--label', $Name)
    $null = Invoke-Nasdisk @('cache-create', '-c', $ConfPath, '--replace', '--discard-unwritten')
    $ci = Invoke-Nasdisk @('cache-info', '-c', $ConfPath)
    if (-not ($ci.Output -match 'writes:\s+write-back')) { throw 'The new cache is not in write-back mode' }

    $script:MadeInstallDir = -not (Test-Path -LiteralPath $InstallDir)
    $logMark = 0
    $t = Get-Date
    $script:Installed = $true
    $null = Invoke-Nasdisk @('service', 'install', '-c', $ConfPath, '--start')
    $st = Wait-Serving 30
    Add-Note ('1: installed and started the service in {0:N1} s; status: {1}; drive: {2}' -f ((Get-Date) - $t).TotalSeconds,
        $st['state'], $st['drive'])
    $svc = Get-CimInstance Win32_Service -Filter "Name='$ServiceName'"
    Add-Note ('1: service {0}: start {1}, account {2}, path {3}' -f $ServiceName, $svc.StartMode, $svc.StartName, $svc.PathName)
    $qc = Invoke-Native 'sc.exe' @('qfailure', $ServiceName)
    Write-Log ('sc qfailure: ' + (($qc.Output | Where-Object { $_ -match '\S' }) -join ' / '))
    foreach ($l in @(Find-ServiceLog $logMark '^(NAS volume:|NAS login|cache: |warm start|cold start|write-back:|serving |logged the drive in|the drive is disk)')) {
        Add-Note "service: $l"
    }
    $disk = Get-DriveDisk
    $D = Mount-TrialVolume $disk
    Add-Note "1: the drive is disk $($disk.Number), volume ${D}:"
    $r = Invoke-Nasdisk @('status', '-c', $ConfPath)
    $text = $r.Output -join "`n"
    Add-Check '1: nasdisk status shows the service serving the drive' ($text -match "service = $ServiceName is running" -and
        $text -match 'state = serving' -and $text -match 'drive = logged in, disk \d+') ''

    # A. Kill the service during a copy.
    if (-not $SourceDir) { $SourceDir = Find-SteamGame }
    $SourceDir = $SourceDir.TrimEnd('\')
    $leaf = Split-Path -Leaf $SourceDir
    $dest = "${D}:\data\$leaf"
    Add-Note "Test data: $SourceDir"
    $src = Get-TreeHashes $SourceDir
    Add-Note ('Source: {0} files, {1}, hashed in {2:N1} s' -f $src.Files, (Format-GiB $src.Bytes), $src.Seconds)
    $copy = Copy-Tree $SourceDir $dest 'robocopy-A.txt'
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt 20 -and -not $copy.Process.HasExited) {
        if ((Get-StatusLong (Read-Status) 'log_used_bytes') -ge 512MB) { break }
        Start-Sleep -Milliseconds 200
    }
    $oldPid = Get-ServicePid
    $copyDone = $copy.Process.HasExited
    $used = Get-StatusLong (Read-Status) 'log_used_bytes'
    $markA = Get-ServiceLogMark
    $diskBefore = $disk.Number
    $killAt = Get-Date
    try {
        Stop-Process -Id $oldPid -Force
    } catch {
        $k = Invoke-Native 'taskkill.exe' @('/F', '/PID', "$oldPid")
        if ($k.ExitCode -ne 0) { throw "Could not kill the service (process $oldPid): $($_.Exception.Message); taskkill: $($k.Output -join ' ')" }
    }
    Add-Note ('A: killed the service (process {0}) {1:N1} s into the copy, with {2:N0} MiB of the write log in use; the copy had {3}' -f
        $oldPid, $sw.Elapsed.TotalSeconds, ($used / 1MB), $(if ($copyDone) { 'finished (in Windows'' cache)' } else { 'not finished' }))
    $st = Wait-Serving 120 $oldPid
    $back = (Get-Date) - $killAt
    Add-Check 'A: Windows restarted the service and it serves the drive again' $true ('{0:N1} s after the kill, process {1}' -f $back.TotalSeconds, $st['pid'])
    Wait-Reconnected 60
    $code = Wait-Copy $copy 'A: copy'
    Write-VolumeCache -DriveLetter $D
    Add-Check 'A: the copy finished' ($code -lt 8) "robocopy exit code $code"
    foreach ($l in @(Find-ServiceLog $markA '^(the \S+ service is starting|warm start|cold start|write-back:|the drive is already logged in|logged the drive in|the drive is disk)')) {
        Add-Note "A: service after the kill: $l"
    }
    $adopted = @(Find-ServiceLog $markA 'already logged in \(session')
    Add-Check 'A: the new process took over the existing session' ($adopted.Count -ge 1) ''
    $st = Read-Status
    Add-Check 'A: the drive kept its disk (no surprise removal)' ([string]$st['drive'] -eq "logged in, disk $diskBefore" -and
        @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'disk'; Id = 157; StartTime = $killAt } -ErrorAction SilentlyContinue).Count -eq 0) `
        "drive: $($st['drive'])"
    Add-Check 'A: Windows logged the crash and the restart (event 7031)' (@(Get-ScmEvents $killAt 7031).Count -ge 1) ''

    # B. A stop while a file is open, then once it is closed.
    Wait-TaskManagerClosed
    $heldPath = "${D}:\held\open.txt"
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $heldPath) | Out-Null
    $script:Held = [IO.File]::Open($heldPath, [IO.FileMode]::Create, [IO.FileAccess]::ReadWrite, [IO.FileShare]::ReadWrite)
    $bytes = [Text.Encoding]::ASCII.GetBytes('held open by the nasdisk trial')
    $script:Held.Write($bytes, 0, $bytes.Length)
    $script:Held.Flush($true)
    $r = Invoke-Native 'sc.exe' @('stop', $ServiceName)
    Add-Check "B: Windows' own stop is not accepted (nasdisk stop only)" (($r.ExitCode -eq 1052 -or ($r.Output -join ' ') -match '1052') -and
        (Get-ServiceState) -eq 'Running') `
        ('sc stop: exit {0}: {1}' -f $r.ExitCode, (($r.Output | Where-Object { $_ -match '\S' }) -join ' '))
    $t = Get-Date
    $r = Invoke-Nasdisk @('stop', '-c', $ConfPath) -AllowFailure
    $out = ($r.Output -join ' ')
    Add-Check 'B: the stop was refused while a file was open' ($r.ExitCode -ne 0 -and $out -match 'refused to stop') $out
    Add-Check 'B: the refusal named the program' ($out -match '\(process \d+\) has the drive open') ''
    $mine = $out -match ('powershell\.exe \(process {0}\)' -f $PID)
    Add-Note ('B: the program named was {0}' -f $(if ($mine) { "this PowerShell (process $PID)" } else { 'another one (see above)' }))
    $st = Read-Status
    Add-Check 'B: the service kept serving after the refusal' ((Get-ServiceState) -eq 'Running' -and $st['state'] -eq 'serving' -and
        ([string]$st['drive']) -like 'logged in, disk *') "status: $($st['state']), drive $($st['drive'])"
    $script:Held.Position = 0
    $buf = New-Object byte[] 64
    $n = $script:Held.Read($buf, 0, 64)
    Add-Check 'B: the open file still worked' ($n -eq $bytes.Length) "read $n bytes"
    Add-Check 'B: the refusal is in the event log (201)' (@(Get-NasdiskEvents $t 201).Count -ge 1) ''
    $script:Held.Dispose()
    $script:Held = $null
    $markB = Get-ServiceLogMark
    $t = Get-Date
    $rel = Invoke-Release 'stop'
    Add-Check 'B: the stop succeeded once the file was closed' ($rel.Result.ExitCode -eq 0 -and (Get-ServiceState) -eq 'Stopped') `
        ('{0} tries: {1}' -f $rel.Tries, ($rel.Result.Output -join ' '))
    Add-Check 'B: the drive was logged out' (@(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $LoopIqn }).Count -eq 0 -and
        @(Find-ServiceLog $markB 'logged the drive out').Count -ge 1) ''
    Add-Note ('B: the stop took {0:N1} s' -f ((Get-Date) - $t).TotalSeconds)
    $script:Drive = $null

    # C. Start again: warm, and the copy reads back.
    $markC = Get-ServiceLogMark
    $t = Get-Date
    $null = Invoke-Nasdisk @('service', 'start', '-c', $ConfPath)
    $st = Wait-Serving 30
    Add-Note ('C: started the service again in {0:N1} s' -f ((Get-Date) - $t).TotalSeconds)
    $warm = @(Find-ServiceLog $markC '^(warm|cold) start')
    Add-Check 'C: the cache was warm after the stop' ($warm.Count -ge 1 -and $warm[0] -like 'warm start*') $(if ($warm.Count) { $warm[0] } else { '' })
    $disk = Get-DriveDisk
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    Test-SameFiles $src $dest 'C: the copy read back after the kill, stop and start'
    Add-Note "C: status: reads $((Read-Status)['reads'])"
    Add-Check 'C: the held file is there' ((Test-Path -LiteralPath "${D}:\held\open.txt") -and
        ([IO.File]::ReadAllText("${D}:\held\open.txt") -eq 'held open by the nasdisk trial')) ''
    $t = Get-Date
    $markAlert = Get-ServiceLogMark
    $null = Invoke-Nasdisk @('service', 'test-alert', '-c', $ConfPath)
    Start-Sleep -Seconds 3
    Add-Check 'C: the test alert reached the event log (400)' (@(Get-NasdiskEvents $t 400).Count -ge 1) ''
    $nobody = @(Find-ServiceLog $markAlert 'no one is signed in at the console')
    Add-Note ('C: the test alert was {0}' -f $(if ($nobody.Count) { 'not shown: no one is signed in at the console' } else { 'sent to the console session as a message box' }))

    # D. Detach: everything written back, the volume released.
    $extra = "${D}:\detach\written-before-detach.bin"
    New-DataFile $extra 2048
    $extraHash = Get-Sha256 $extra
    Write-VolumeCache -DriveLetter $D
    $used = Get-StatusLong (Read-Status) 'log_used_bytes'
    $markD = Get-ServiceLogMark
    $t = Get-Date
    $rel = Invoke-Release 'detach'
    $out = ($rel.Result.Output -join ' ')
    Add-Check 'D: the detach finished' ($rel.Result.ExitCode -eq 0 -and $out -match 'Detached') ('{0} tries; {1}' -f $rel.Tries, $out)
    Add-Note ('D: the detach took {0:N1} s with {1:N0} MiB of the write log in use when asked' -f ((Get-Date) - $t).TotalSeconds, ($used / 1MB))
    $st = Read-Status
    Add-Check 'D: the service stopped, saying detached' ((Get-ServiceState) -eq 'Stopped' -and $st.ContainsKey('detached')) `
        "status: $($st['state']); $($st['detached'])"
    Add-Check 'D: the volume was released' (-not (Test-ImageDirty)) ''
    Add-Check 'D: the detach is in the event log (102)' (@(Get-NasdiskEvents $t 102).Count -ge 1) ''
    $script:Drive = $null
    # Empty the cache, so that what follows reads the NAS.
    $r = Invoke-Nasdisk @('cache-discard', '-c', $ConfPath, '--yes')
    Add-Check 'D: the write log held nothing the NAS lacks' (($r.Output -join ' ') -match 'holds nothing the NAS lacks') ($r.Output -join ' ')
    $markD2 = Get-ServiceLogMark
    $null = Invoke-Nasdisk @('service', 'start', '-c', $ConfPath)
    $st = Wait-Serving 30
    $cold = @(Find-ServiceLog $markD2 '^(warm|cold) start')
    Add-Check 'D: the emptied cache started cold (reads come from the NAS)' ($cold.Count -ge 1 -and $cold[0] -like 'cold start*') `
        $(if ($cold.Count) { $cold[0] } else { '' })
    $disk = Get-DriveDisk
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    Test-SameFiles $src $dest 'D: the copy read back from the NAS after the detach'
    Test-SameHashes @{ ("${D}:\detach\written-before-detach.bin") = $extraHash } 'D: the file written before the detach'
    Add-Note "D: status: reads $((Read-Status)['reads'])"

    if ($Reboot -and $failures.Count -gt 0) {
        Add-Note 'E: Windows is not restarted, since a check above failed'
    }
    if ($Reboot -and $failures.Count -eq 0) {
        # E. Restart Windows with the drive in use; the task checks the rest.
        $last = "${D}:\reboot\written-before-restart.bin"
        New-DataFile $last 1024
        $files = @{ ("${D}:\detach\written-before-detach.bin") = $extraHash; ($last) = (Get-Sha256 $last) }
        $st = Read-Status
        Add-Note ('E: before the restart: {0} in the write log; drive {1}' -f $st['log'], $st['drive'])
        $script:RebootScheduled = $true
        [pscustomobject]@{
            Nasdisk = $Nasdisk; ConfigDir = $ConfigDir; Name = $Name; NasTarget = $NasTarget; NasSerial = $NasSerial
            NasSizeBytes = $NasSizeBytes; Drive = $D; Dest = $dest; Source = $src; Files = $files; LogMark = (Get-ServiceLogMark)
            RebootAt = (Get-Date); MadeInstallDir = $script:MadeInstallDir
        } | Export-Clixml -LiteralPath $StateFile
        $arg = '-NoProfile -ExecutionPolicy Bypass -NoExit -File "{0}" -AfterReboot -OutDir "{1}"' -f $PSCommandPath, $OutDir
        $user = "$env:USERDOMAIN\$env:USERNAME"
        Register-ScheduledTask -TaskName $TaskName -Force `
            -Action (New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $arg) `
            -Trigger (New-ScheduledTaskTrigger -AtLogOn -User $user) `
            -Principal (New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Highest) `
            -Settings (New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Hours 2)) |
            Out-Null
        Add-Note "E: registered the task $TaskName (runs this script with -AfterReboot when $user signs in, then removes itself)"
        $r = Invoke-Native 'shutdown.exe' @('/r', '/t', '30', '/c', 'nasdisk trial: restarting Windows to test the shutdown dismount and the start at boot. Cancel with: shutdown /a')
        if ($r.ExitCode -ne 0) { throw "shutdown /r failed (exit $($r.ExitCode)): $($r.Output -join ' ')" }
        Add-Note 'E: Windows restarts in 30 s; sign in again afterwards and the task finishes the trial (summary-after-reboot.txt)'
    } else {
        Remove-TrialService -CheckReleased
    }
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
    if ($script:Held) { try { $script:Held.Dispose() } catch { } }
    if ($failures.Count -gt 0 -and $script:RebootScheduled) {
        # Something failed after the restart was set up: cancel it.
        $null = Invoke-Native 'shutdown.exe' @('/a')
        try { Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false } catch { }
        $script:RebootScheduled = $false
        Add-Note 'E: cancelled the restart and removed the task, since something failed'
    }
    if ($script:Installed -and -not $script:RebootScheduled) {
        try { Remove-TrialService } catch { $failures.Add("removing the service: $($_.Exception.Message)"); Write-Log $_.Exception.Message }
    }
    # A session whose serve died stays, reconnecting, until logged out.
    if (-not $script:RebootScheduled) {
        try { Clear-StaleLoopSession } catch { $failures.Add("logout: $($_.Exception.Message)"); Write-Log $_.Exception.Message }
    }
    Write-Summary 'summary.txt'
}
if ($failures.Count -gt 0) { exit 1 }
