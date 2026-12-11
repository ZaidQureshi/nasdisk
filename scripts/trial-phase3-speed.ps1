<#
.SYNOPSIS
    Phase 3, step 2 trial: writeback speed. nasdisk with write-back on this
    PC, with the TrueNAS test LUN as the NAS volume: how fast writeback
    empties a write log that is more than half full, how long reads of
    uncached data take while writeback runs, whether written data reads
    back from the SSD, and TRIM.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1. Changes nothing
    on the NAS: over SSH (-NasSsh, key login) it only reads the test zvol's
    size.

    0. Logs in to the TrueNAS test LUN if needed and checks it. Logs out a
       session to the loopback target left by an earlier run.
    1. Writes the configuration (io = overlapped, a write log of -LogSize),
       makes the loopback CHAP secret, FORMATS THE TEST LUN FOR NASDISK
       (everything on it is lost), replaces the cache file with a new one,
       starts serve, logs in over 127.0.0.1 and makes an NTFS volume.
    A. A copy larger than the write log: a test folder (by default the
       largest Steam game of at most -MaxSourceBytes; the Steam library is
       only read). Writes complete in the log until it fills, then at the
       pace of writeback, which must average -MinWritebackMiBs or more
       while the log is busy.
    B. The copy read back once writeback has caught up, with Windows' file
       cache emptied (log out and in): every file must match, and at least
       95% of it must come from the SSD (written data is kept in the read
       cache).
    C. 64 KiB random reads of data that is not cached (one at a time),
       timed alone, while DiskSpd writes 150 MB/s (writeback busy, log not
       filling: writeback keeps at most 2 writes in flight while a read
       waits for the NAS), and while DiskSpd writes as fast as it can (the
       log fills: writeback no longer holds back).
    D. 1 MiB sequential writes, more than the log holds (writeback must
       average -MinWritebackMiBs or more), then 4 KiB random writes and
       reads of what they wrote.
    E. TRIM: deletes the copy and the test files, then a retrim. The zvol
       must shrink and the NAS must take every trim.
    2. Logs out, waits until writeback has caught up, stops serve cleanly
       and checks that the volume was released.

    Each check is a "CHECK ...: passed/FAILED" line in the notes. serve logs
    statistics every second. Results: log.txt, summary.txt, the serve logs,
    robocopy and DiskSpd outputs, and events.txt (the storage and iSCSI
    events in Windows' event logs during the trial) in -OutDir.

    Task Manager must be closed: it holds every disk open, and Windows then
    refuses to log out of the nasdisk drive. The script waits for it.

.EXAMPLE
    .\trial-phase3-speed.ps1
#>
[CmdletBinding()]
param(
    [string]$Nasdisk = "$env:USERPROFILE\Documents\claude\nasdisk-phase3\target\release\nasdisk.exe",
    [string]$DiskSpd = "$env:USERPROFILE\Documents\claude\nasdisk-spike\diskspd\amd64\diskspd.exe",
    [string]$OutDir = "$env:USERPROFILE\Documents\claude\nasdisk-trial\results\phase3-speed-$(Get-Date -Format 'yyyyMMdd-HHmmss')",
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

    # For the TRIM check: the zvol behind the test LUN, and an SSH login on
    # the NAS that may run zfs get.
    [string]$Zvol = 'data/nasdisk/spike',
    [string]$NasSsh = (& "$PSScriptRoot\trial-defaults.ps1" NasSsh),

    # Writeback must average this while the log is busy (MiB/s).
    [int]$MinWritebackMiBs = 200,
    # Length of each timed DiskSpd run.
    [int]$Seconds = 20,
    # How long part D writes sequentially (at writeback's pace once the
    # log is full).
    [int]$SeqSeconds = 40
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
$script:TrialName = 'trial-phase3-speed.ps1'
$script:Io = 'overlapped'
$script:LogSize = $LogSize
$script:Copies = New-Object System.Collections.Generic.List[object]
$script:WbLog = $null
$script:WbSeen = 0
$script:LastWbRate = $null
$script:Background = New-Object System.Collections.Generic.List[object]
$trialStart = Get-Date
$inv = [Globalization.CultureInfo]::InvariantCulture

. (Join-Path $PSScriptRoot 'trial-common.ps1')

# ------------------------------------------------------------ statistics --

function ConvertTo-Double([string]$s) { return [double]::Parse($s, $inv) }

# Sums serve's per-second statistics lines between two times: what was
# read and how much of it came from the SSD, and what writeback did.
function Get-StatsSummary([datetime]$From, [datetime]$To) {
    $lines = @(Get-StatsDuring $From $To)
    $sum = [ordered]@{
        Lines = $lines.Count; ReadMiB = 0.0; SsdMiB = 0.0; NasReadMiB = 0.0; WbMiB = 0.0; WbLines = 0; Flushes = 0
        FlushMs = 0.0; VerifyMs = 0.0; InFlight = 0.0; EpochWaits = 0; VerifyWaits = 0; CopiedMiB = 0.0; DroppedMiB = 0.0
    }
    foreach ($l in $lines) {
        $m = [regex]::Match($l, 'reads \d+ \(([\d.]+) MiB(?:, ([\d.]+)% from the SSD)?\), NAS reads ([\d.]+) MiB')
        if ($m.Success) {
            $mib = ConvertTo-Double $m.Groups[1].Value
            $sum.ReadMiB += $mib
            if ($m.Groups[2].Success) { $sum.SsdMiB += $mib * (ConvertTo-Double $m.Groups[2].Value) / 100 }
            $sum.NasReadMiB += ConvertTo-Double $m.Groups[3].Value
        }
        $m = [regex]::Match($l, 'written back ([\d.]+) MiB')
        if ($m.Success) {
            $sum.WbLines++
            $sum.WbMiB += ConvertTo-Double $m.Groups[1].Value
        }
        $m = [regex]::Match($l, 'NAS flushes (\d+) \(\d+ for overlaps\), NAS flush avg (?:([\d.]+) ms|-) \(verify avg (?:([\d.]+) ms|-)\), ' +
            '([\d.]+) writes in flight, waits at epoch ends (\d+) and for verifies (\d+), copied to the read cache ([\d.]+) MiB ' +
            '\(([\d.]+) MiB dropped\)')
        if ($m.Success) {
            $k = [int]$m.Groups[1].Value
            $sum.Flushes += $k
            if ($m.Groups[2].Success) { $sum.FlushMs += $k * (ConvertTo-Double $m.Groups[2].Value) }
            if ($m.Groups[3].Success) { $sum.VerifyMs += $k * (ConvertTo-Double $m.Groups[3].Value) }
            $sum.InFlight += ConvertTo-Double $m.Groups[4].Value
            $sum.EpochWaits += [int]$m.Groups[5].Value
            $sum.VerifyWaits += [int]$m.Groups[6].Value
            $sum.CopiedMiB += ConvertTo-Double $m.Groups[7].Value
            $sum.DroppedMiB += ConvertTo-Double $m.Groups[8].Value
        }
    }
    return [pscustomobject]$sum
}

# A note on what writeback did between two times.
function Add-WritebackNote([string]$Label, [datetime]$From, [datetime]$To) {
    $s = Get-StatsSummary $From $To
    if ($s.WbLines -eq 0) {
        Add-Note "${Label}: serve logged no writeback"
        return $s
    }
    $flush = if ($s.Flushes -gt 0) { '{0:N0} ms' -f ($s.FlushMs / $s.Flushes) } else { '-' }
    $verify = if ($s.Flushes -gt 0) { '{0:N0} ms' -f ($s.VerifyMs / $s.Flushes) } else { '-' }
    $text = ('{0}: written back {1:N0} MiB over {2} s of statistics; {3} NAS flushes (avg {4}, verify avg {5}), {6:N1} ' +
        'writes in flight on average, waits at epoch ends {7} and for verifies {8}, copied to the read cache {9:N0} MiB ' +
        '({10:N0} MiB dropped)') -f $Label, $s.WbMiB, $s.WbLines, $s.Flushes, $flush, $verify,
        ($s.InFlight / [math]::Max($s.WbLines, 1)), $s.EpochWaits, $s.VerifyWaits, $s.CopiedMiB, $s.DroppedMiB
    Add-Note $text
    return $s
}

# Waits until writeback has caught up and checks how fast it went while the
# log was busy.
function Test-WritebackRate([string]$Label) {
    $script:LastWbRate = $null
    Wait-WrittenBack $Label
    $wb = $script:LastWbRate
    if (-not $wb) {
        Add-Check "${Label}: writeback at $MinWritebackMiBs MiB/s or more while the log was busy" $false `
            'the log was never busy (256 MiB or more in use); the test wrote too little'
        return
    }
    Add-Check "${Label}: writeback at $MinWritebackMiBs MiB/s or more while the log was busy" ($wb.MiBs -ge $MinWritebackMiBs) `
        ('{0} MiB/s on average over {1} s' -f $wb.MiBs, $wb.Seconds)
}

# Random 64 KiB reads, one at a time, of a file whose data the cache does
# not hold, for -Seconds; returns DiskSpd's totals ($null if it failed).
# A note says how much of it came from the SSD after all: DiskSpd reads
# some offsets twice, and the second read finds the data cached.
function Invoke-UncachedReads([string]$Label, [string]$File) {
    $from = Get-Date
    $job = Start-DiskSpdBackground $Label $File @("-d$Seconds", '-W0', '-r', '-b64K', '-o1', '-t1', '-w0')
    $totals = Complete-DiskSpdBackground $job ($Seconds + 300)
    Start-Sleep -Seconds 2
    $s = Get-StatsSummary $from (Get-Date)
    if ($s.ReadMiB -gt 0) {
        Add-Note ('{0}: {1:N1}% of the {2:N0} MiB read came from the SSD, {3:N0} MiB from the NAS' -f $Label,
            (100 * $s.SsdMiB / $s.ReadMiB), $s.ReadMiB, $s.NasReadMiB)
    }
    return $totals
}

# ----------------------------------------------------------------- main --

try {
    Write-Log "nasdisk Phase 3 step 2 (speed) trial, results in $OutDir"
    Disable-QuickEdit
    Write-Log ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' '))
    $repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $Nasdisk))
    try { Add-Note ('nasdisk commit: ' + ((Invoke-Native 'git.exe' @('-C', $repo, 'log', '-1', '--format=%h %s')).Output -join ' ')) } catch { }
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)
    Write-Environment
    Wait-TaskManagerClosed

    # 0. The NAS LUN, and no leftover session to the loopback target.
    $nasLun = Connect-Nas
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
    $zStart = Wait-ZvolSettled
    Add-Note ('zvol {0} after image-format: {1} referenced' -f $Zvol, (Format-Zvol $zStart))
    # The volume was just formatted, so whatever the old cache's log held
    # for it is moot.
    $null = Invoke-Nasdisk @('cache-create', '-c', $ConfPath, '--replace', '--discard-unwritten')
    $ci = Invoke-Nasdisk @('cache-info', '-c', $ConfPath)
    if (-not ($ci.Output -match 'writes:\s+write-back')) { throw 'The new cache is not in write-back mode' }
    $disk = Start-Disk 'first'
    $D = Mount-TrialVolume $disk
    $r = Invoke-Native 'fsutil.exe' @('fsinfo', 'sectorinfo', "${D}:")
    foreach ($l in @($r.Output | Where-Object { $_ -match '\S' })) { Write-Log "  fsutil sectorinfo: $l" }
    $thin = @($r.Output | Where-Object { $_ -match 'Thin|Slab|Trim|Unmap' })
    if ($thin.Count -gt 0) { Add-Note ('Windows sees the nasdisk drive as: ' + (($thin | ForEach-Object { "$_".Trim() }) -join '; ')) }

    # A. A copy larger than the write log.
    if (-not $SourceDir) { $SourceDir = Find-SteamGame }
    $SourceDir = $SourceDir.TrimEnd('\')
    $leaf = Split-Path -Leaf $SourceDir
    $dest = "${D}:\data\$leaf"
    Add-Note "Test data: $SourceDir"
    $src = Get-TreeHashes $SourceDir
    Add-Note ('Source: {0} files, {1}, hashed in {2:N1} s' -f $src.Files, (Format-GiB $src.Bytes), $src.Seconds)
    if ($src.Bytes -le (ConvertFrom-Size $LogSize)) {
        Add-Note "A: the test data is smaller than the $LogSize log, so the log may never be more than half full"
    }
    $null = Get-WritebackRate
    $from = Get-Date
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $code = Wait-Copy (Copy-Tree $SourceDir $dest 'robocopy-copyA.txt') 'A: copy'
    Write-VolumeCache -DriveLetter $D
    $sw.Stop()
    Add-Check 'A: the copy finished' ($code -lt 8) "robocopy exit code $code"
    Add-Result "A: copy (write-back, $LogSize log)" ([math]::Round($src.Bytes / 1MB / $sw.Elapsed.TotalSeconds, 0)) `
        $null $null $null "robocopy exit code $code; until Windows had written it to the drive"
    Get-NewStats 'A: copy'
    Test-WritebackRate 'A: copy'
    $null = Add-WritebackNote 'A: copy' $from (Get-Date)

    # B. Read back from the SSD after writeback.
    Disconnect-Loop
    $disk = Connect-Loop
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    $from = Get-Date
    $back = Get-TreeHashes $dest
    $to = Get-Date
    Compare-Hashes $src $back 'B: copy read back after writeback'
    Get-NewStats 'B: read back'
    # The last statistics line of the pass comes up to a second later.
    Start-Sleep -Seconds 2
    $s = Get-StatsSummary $from $to.AddSeconds(1.5)
    $pct = if ($s.ReadMiB -gt 0) { 100 * $s.SsdMiB / $s.ReadMiB } else { 0 }
    Add-Check 'B: the copy came back from the SSD' ($s.ReadMiB -gt 0 -and $pct -ge 95) `
        ('{0:N1}% of {1:N0} MiB read came from the SSD; NAS reads {2:N0} MiB' -f $pct, $s.ReadMiB, $s.NasReadMiB)

    # C. Uncached reads, alone and while writeback runs. Each read test has
    # a file of its own: DiskSpd draws its random offsets from the same
    # seed every time, so a second test over the same file would read what
    # the first one put in the cache (run 2 of this trial found that).
    $cold = @(1, 2, 3 | ForEach-Object { "${D}:\uncached\reads-c$_.dat" })
    $target = "${D}:\uncached\writes.dat"
    foreach ($f in $cold) { New-UnwrittenFile $f 8GB }
    New-UnwrittenFile $target 16GB
    Write-VolumeCache -DriveLetter $D
    Wait-WrittenBack 'C: files made'
    $alone = Invoke-UncachedReads 'C1: uncached 64K reads QD1, nothing else running' $cold[0]
    $from = Get-Date
    $writer = Start-DiskSpdBackground 'C2: 1M writes at 150 MB/s' $target `
        @("-d$($Seconds + 10)", '-W0', '-b1M', '-o2', '-t1', '-w100', '-g150000', '-Zr')
    Start-Sleep -Seconds 5
    $busy = Invoke-UncachedReads 'C2: uncached 64K reads QD1 while writes go on at 150 MB/s' $cold[1]
    $wrote = Complete-DiskSpdBackground $writer 300
    $c2 = Add-WritebackNote 'C2: writeback' $from (Get-Date)
    Add-Check 'C2: reads and writes completed while writeback ran' ($null -ne $busy -and $null -ne $wrote -and $c2.WbMiB -gt 0) `
        ('written back {0:N0} MiB meanwhile' -f $c2.WbMiB)
    Wait-WrittenBack 'C2'
    $from = Get-Date
    $writer = Start-DiskSpdBackground 'C3: 1M writes as fast as they go' $target `
        @("-d$($Seconds + 10)", '-W0', '-b1M', '-o8', '-t1', '-w100', '-Zr')
    Start-Sleep -Seconds 5
    $full = Invoke-UncachedReads 'C3: uncached 64K reads QD1 while the log fills' $cold[2]
    $null = Complete-DiskSpdBackground $writer 300
    $null = Add-WritebackNote 'C3: writeback' $from (Get-Date)
    Wait-WrittenBack 'C3'
    if ($alone -and $busy -and $full) {
        $text = ('C: uncached 64K reads, avg / p99 / max ms: alone {0} / {1} / {2}; with writeback at 150 MB/s {3} / {4} / ' +
            '{5}; with the log filling {6} / {7} / {8}') -f $alone.AvgMs, $alone.P99Ms, $alone.MaxMs, $busy.AvgMs, $busy.P99Ms,
            $busy.MaxMs, $full.AvgMs, $full.P99Ms, $full.MaxMs
        Add-Note $text
    }

    # D. Sequential writes larger than the log, then 4K random writes.
    $seq = "${D}:\diskspd\seq.dat"
    New-UnwrittenFile $seq 24GB
    Write-VolumeCache -DriveLetter $D
    Wait-WrittenBack 'D: file made'
    $null = Get-WritebackRate
    $from = Get-Date
    Invoke-DiskSpdFile "D: 1M sequential writes QD8 ($SeqSeconds s)" $seq @('-b1M', '-o8', '-t1', '-w100', '-Zr') $SeqSeconds
    Test-WritebackRate 'D: 1M sequential writes'
    $null = Add-WritebackNote 'D: 1M sequential writes' $from (Get-Date)
    $from = Get-Date
    Invoke-DiskSpdFile 'D: 4K random writes QD32' $seq @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w100', '-Zr') $Seconds 2
    Wait-WrittenBack 'D: 4K random writes'
    $null = Add-WritebackNote 'D: 4K random writes' $from (Get-Date)
    $from = Get-Date
    Invoke-DiskSpdFile 'D: 4K random reads QD32 of what they wrote' $seq @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w0') $Seconds 2
    Start-Sleep -Seconds 2
    $s = Get-StatsSummary $from (Get-Date)
    if ($s.ReadMiB -gt 0) {
        Add-Note ('D: the 4K random reads came {0:N1}% from the SSD (NAS reads {1:N0} MiB)' -f (100 * $s.SsdMiB / $s.ReadMiB), $s.NasReadMiB)
    }

    # E. TRIM: deletes, then a retrim.
    $zBefore = Get-ZvolBytes
    $mark = Get-ServeMark
    Remove-Item -LiteralPath "${D}:\data" -Recurse -Force
    Remove-Item -LiteralPath "${D}:\diskspd" -Recurse -Force
    Remove-Item -LiteralPath "${D}:\uncached" -Recurse -Force
    Write-VolumeCache -DriveLetter $D
    Wait-WrittenBack 'E: deletes'
    $zDeleted = Wait-ZvolSettled
    try { Optimize-Volume -DriveLetter $D -ReTrim -ErrorAction Stop } catch { Add-Note "Optimize-Volume -ReTrim: $($_.Exception.Message)" }
    Wait-WrittenBack 'E: retrim'
    $zAfter = Wait-ZvolSettled
    $refused = @(Find-ServeLines $mark 'NAS trim of .* failed')
    Add-Note ('E: zvol {0} referenced {1}, then {2} after the deletes, {3} after a retrim' -f $Zvol, (Format-Zvol $zBefore),
        (Format-Zvol $zDeleted), (Format-Zvol $zAfter))
    Add-Check 'E: the NAS took every trim' ($refused.Count -eq 0) $(if ($refused.Count) { $refused[0] } else { '' })
    if ($null -ne $zStart -and $null -ne $zBefore -and $null -ne $zAfter) {
        # Everything the trial wrote was deleted: the zvol should lose most of
        # what it gained.
        $grew = $zBefore - $zStart
        Add-Check 'E: the zvol gave back at least half of what the trial added' (($zBefore - $zAfter) -ge $grew / 2) `
            ('{0} freed of {1} added' -f (Format-GiB ($zBefore - $zAfter)), (Format-GiB $grew))
    } else {
        Add-Note 'E: the zvol size could not be read over SSH; not checked'
    }
    Get-NewStats 'E: trim'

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
