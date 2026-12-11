<#
.SYNOPSIS
    Phase 2 trial: nasdisk with write-back (a write log on the cache file)
    on this PC, end to end, with the TrueNAS test LUN as the NAS volume,
    including a crash of nasdisk in the middle of a copy.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1.

    1. Logs in to the TrueNAS test LUN if needed and checks it by serial
       number, size and bus. Logs out a session to the loopback target
       left by an earlier run.
    2. Writes the configuration to -ConfigDir (io = overlapped, a write
       log of -LogSize), makes the loopback CHAP secret, FORMATS THE TEST
       LUN FOR NASDISK (everything on it is lost) and creates the cache
       file with its write log (replacing the Phase 1 trial's cache).
    3. Starts `nasdisk serve`, logs the Windows iSCSI initiator in over
       127.0.0.1 with CHAP, and creates a GPT disk with one NTFS volume
       (16 KiB clusters).
    4. Copies a test folder onto the volume (by default the largest Steam
       game of at most -MaxSourceBytes; the Steam library is only read):
       writes now complete once they are in the write log. Logs out and
       in again and checks the SHA-256 of every file while writeback runs
       (reads come from the log and the NAS), then waits until writeback
       has caught up.
    5. Starts a second copy and, -KillAfter seconds into it, kills nasdisk
       (as a crash would: no stop, no close), starts it again at once and
       waits for the initiator to reconnect. The copy carries on (Windows
       holds its requests and sends them again) or retries. Then robocopy
       runs again to finish anything that failed, Windows scans the volume
       for errors (Repair-Volume -Scan), and after logging out and in both
       copies are checked.
    6. DiskSpd writes on a test file (they fill the log, then go at the
       speed writeback reaches), reads after them, and the wait until
       writeback has caught up.
    7. Logs out, waits until writeback has caught up, stops serve cleanly
       and checks that the volume was released (the image's dirty flag is
       clear), then REPLACES THE CACHE WITH AN EMPTY ONE and checks both
       copies again, now read entirely from the NAS: the NAS volume alone
       holds every write, including those the kill interrupted.
    8. Deletes the second copy and the DiskSpd file, waits for writeback,
       and checks that the zvol on the NAS shrank (over SSH, if beast's
       key works); then the same after a retrim. Logs out and stops serve.

    serve logs statistics every second. Results: log.txt, summary.txt, the
    serve logs, robocopy and DiskSpd outputs, and events.txt (the storage
    and iSCSI events in Windows' event logs during the trial) in -OutDir.

    Task Manager must be closed: it holds every disk open, and Windows then
    refuses to log out of the nasdisk drive. The script waits for it.

.EXAMPLE
    .\trial-phase2.ps1
#>
[CmdletBinding()]
param(
    [string]$Nasdisk = "$env:USERPROFILE\Documents\claude\nasdisk-phase2\target\release\nasdisk.exe",
    [string]$DiskSpd = "$env:USERPROFILE\Documents\claude\nasdisk-spike\diskspd\amd64\diskspd.exe",
    [string]$OutDir = "$env:USERPROFILE\Documents\claude\nasdisk-trial\results\phase2-$(Get-Date -Format 'yyyyMMdd-HHmmss')",
    [string]$ConfigDir = "$env:ProgramData\nasdisk",
    [string]$Name = 'trial',
    [string]$CacheSize = '48G',
    [string]$LogSize = '4G',
    [long]$MinFreeAfterCache = 20GB,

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

    # For the TRIM check: the zvol behind the test LUN, and an SSH login on
    # the NAS that may run zfs get.
    [string]$Zvol = 'data/nasdisk/spike',
    [string]$NasSsh = 'zqureshi@10.0.0.6',

    # Seconds into the second copy at which nasdisk is killed.
    [int]$KillAfter = 5,
    [int]$Seconds = 10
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
$script:TrialName = 'trial-phase2.ps1'
$script:Io = 'overlapped'
$script:LogSize = $LogSize
$script:Copies = New-Object System.Collections.Generic.List[object]
$script:WbLog = $null
$script:WbSeen = 0
$trialStart = Get-Date

. (Join-Path $PSScriptRoot 'trial-common.ps1')

# ---------------------------------------------------------- write-back --

# How much of the write log serve's newest statistics line says is in use,
# in MiB; $null before the first line.
function Get-LogUsedMiB {
    if (-not $script:Serve) { return $null }
    $last = @(Select-String -LiteralPath $script:Serve.Log -Pattern '; log ([\d.]+) MiB of [\d.]+ MiB used' |
        Select-Object -Last 1)
    if ($last.Count -eq 0) { return $null }
    return [double]::Parse($last[0].Matches[0].Groups[1].Value, [Globalization.CultureInfo]::InvariantCulture)
}

# Writeback's speed while it was busy (at least 256 MiB of the log in use),
# in MiB/s averaged over those seconds, since the last call for this serve;
# $null if it was not busy.
function Get-WritebackRate {
    if (-not $script:Serve) { return $null }
    if ($script:WbLog -ne $script:Serve.Log) {
        $script:WbLog = $script:Serve.Log
        $script:WbSeen = 0
    }
    $lines = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'last \d+ s:')
    $inv = [Globalization.CultureInfo]::InvariantCulture
    [double]$sum = 0
    $n = 0
    for ($i = $script:WbSeen; $i -lt $lines.Count; $i++) {
        $m = [regex]::Match($lines[$i].Line, '; log ([\d.]+) MiB of [\d.]+ MiB used.*?written back ([\d.]+) MiB')
        if ($m.Success -and [double]::Parse($m.Groups[1].Value, $inv) -ge 256) {
            $sum += [double]::Parse($m.Groups[2].Value, $inv)
            $n++
        }
    }
    $script:WbSeen = $lines.Count
    if ($n -eq 0) { return $null }
    return [pscustomobject]@{ MiBs = [math]::Round($sum / $n, 0); Seconds = $n }
}

# Waits until writeback has caught up (at most 1 MiB of the log in use) and
# records how long that took and how fast writeback went while busy.
function Wait-WrittenBack([string]$Label, [int]$TimeoutSec = 1200) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $start = Get-LogUsedMiB
    while ($true) {
        $used = Get-LogUsedMiB
        if ($null -ne $used -and $used -le 1.0) { break }
        if ($null -eq $used -and $sw.Elapsed.TotalSeconds -gt 15) {
            Add-Note "${Label}: serve has logged no statistics (no writes and nothing to write back)"
            return
        }
        if ($sw.Elapsed.TotalSeconds -gt $TimeoutSec) {
            throw "${Label}: writeback did not catch up within $TimeoutSec s ($used MiB of the log still in use)"
        }
        Start-Sleep -Seconds 1
    }
    $sw.Stop()
    $note = 'writeback caught up {0:N0} s later ({1} MiB of the log in use then)' -f $sw.Elapsed.TotalSeconds, $start
    $wb = Get-WritebackRate
    $mibs = $null
    if ($wb) {
        $mibs = $wb.MiBs
        $note += '; while busy it wrote back {0} MiB/s on average ({1} s)' -f $wb.MiBs, $wb.Seconds
    }
    Add-Note "${Label}: $note"
    if ($null -ne $start -and $start -gt 1.0) { Add-Result "$Label (writeback)" $mibs $null $null $null $note }
    Get-NewStats $Label
}

# Kills serve the way a crash would: no stop request, no close. Returns the
# time of the kill.
function Stop-ServeHard {
    $s = $script:Serve
    if (-not $s) { throw 'serve is not running' }
    $used = Get-LogUsedMiB
    $script:Serve = $null
    Stop-Process -Id $s.Process.Id -Force
    $at = Get-Date
    $null = $s.Process.WaitForExit(15000)
    Add-Note ('Killed serve ({0}) at {1:HH:mm:ss.fff}; its last statistics line had {2} MiB of the log in use' -f $s.Tag, $at,
        $(if ($null -ne $used) { $used } else { 'unknown' }))
    foreach ($l in @(Select-String -LiteralPath $s.Log -Pattern 'WARN|ERROR|refusing')) {
        Add-Note ('serve {0}: {1}' -f $s.Tag, ($l.Line -replace '^\s*[\d.]+\s+', ''))
    }
    return $at
}

# Waits until the initiator is connected to the loopback target again.
function Wait-Reconnected([int]$TimeoutSec = 90) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while (@(Get-ConnectedSession $LoopIqn).Count -eq 0) {
        if ($sw.Elapsed.TotalSeconds -gt $TimeoutSec) { throw "The initiator did not reconnect within $TimeoutSec s" }
        Start-Sleep -Milliseconds 250
    }
}

# The image header's dirty flag, from nasdisk image-info (serve stopped).
function Test-ImageDirty {
    $r = Invoke-Nasdisk @('image-info', '-c', $ConfPath)
    $line = @($r.Output | Where-Object { $_ -match '^\s*dirty:\s*(true|false)' })
    if ($line.Count -ne 1) { throw 'image-info did not show the dirty flag' }
    return ($line[0] -match 'true')
}

# Start-Process joins its arguments with spaces and quotes none of them.
function ConvertTo-Arg([string]$s) {
    if ($s -match '[\s"]') { return '"' + ($s -replace '"', '\"') + '"' }
    return $s
}

function Copy-Tree([string]$From, [string]$To, [string]$LogName) {
    $log = Join-Path $OutDir $LogName
    $a = @((ConvertTo-Arg $From), (ConvertTo-Arg $To), '/MIR', '/COPY:DAT', '/DCOPY:T', '/R:3', '/W:2', '/MT:8', '/NP',
        '/NFL', '/NDL', (ConvertTo-Arg "/UNILOG:$log"))
    $p = Start-Process -FilePath 'robocopy.exe' -ArgumentList $a -NoNewWindow -PassThru
    $null = $p.Handle
    $c = [pscustomobject]@{ Process = $p; Log = $log }
    $script:Copies.Add($c)
    return $c
}

function Wait-Copy($Copy, [string]$Label, [int]$TimeoutSec = 1800) {
    if (-not $Copy.Process.WaitForExit($TimeoutSec * 1000)) {
        Stop-Process -Id $Copy.Process.Id -Force -ErrorAction SilentlyContinue
        throw "${Label}: robocopy did not finish within $TimeoutSec s"
    }
    $code = $Copy.Process.ExitCode
    $tail = @(Get-Content -LiteralPath $Copy.Log -ErrorAction SilentlyContinue | Where-Object { $_ -match '\S' } | Select-Object -Last 8)
    foreach ($l in $tail) { Write-Log "  $l" }
    Add-Note "${Label}: robocopy exit code $code"
    return $code
}

# Storage and iSCSI events in the System and Application logs since
# $Since, into events.txt: how the initiator saw the kill (connection lost,
# reconnected), programs that kept the drive from being removed, retrim
# results and any disk or NTFS errors. Each kind gets a line in the notes.
function Write-SystemEvents([datetime]$Since) {
    $pattern = '^(iScsiPrt|MSiSCSI|disk|Ntfs|Microsoft-Windows-Ntfs|volmgr|partmgr|storport|Microsoft-Windows-StorPort|' +
        'Microsoft-Windows-Kernel-PnP|Microsoft-Windows-Defrag|Defrag)$'
    $ev = @(Get-WinEvent -FilterHashtable @{ LogName = 'System', 'Application'; StartTime = $Since } -ErrorAction SilentlyContinue |
        Where-Object { $_.ProviderName -match $pattern } | Sort-Object TimeCreated)
    $first = { param($e) if ($e.Message) { ($e.Message -split "`r?`n")[0] } else { '(no message text)' } }
    $lines = foreach ($e in $ev) {
        '{0:HH:mm:ss.fff}  {1} {2} ({3}): {4}' -f $e.TimeCreated, $e.ProviderName, $e.Id, $e.LevelDisplayName, (& $first $e)
    }
    Set-Content -LiteralPath (Join-Path $OutDir 'events.txt') -Value ($lines -join "`r`n")
    foreach ($g in @($ev | Group-Object ProviderName, Id)) {
        $e = $g.Group[0]
        Add-Note ('System log: {0} event {1} x{2} ({3}, first at {4:HH:mm:ss}): {5}' -f $e.ProviderName, $e.Id, $g.Count,
            $e.LevelDisplayName, $e.TimeCreated, (& $first $e))
    }
    if ($ev.Count -eq 0) { Add-Note 'System log: no storage or iSCSI events during the trial' }
}

# ----------------------------------------------------------------- main --

try {
    Write-Log "nasdisk Phase 2 (write-back) trial, results in $OutDir"
    Disable-QuickEdit
    Write-Log ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' '))
    $repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $Nasdisk))
    try { Add-Note ('nasdisk commit: ' + ((Invoke-Native 'git.exe' @('-C', $repo, 'log', '-1', '--format=%h %s')).Output -join ' ')) } catch { }
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)
    Write-Environment
    Wait-TaskManagerClosed

    # 1. The NAS LUN, and no leftover session to the loopback target.
    $nasLun = Connect-Nas
    Clear-StaleLoopSession
    $null = Invoke-Nasdisk @('list-disks')

    # 2. Configuration, secret, format, cache with a write log.
    $cacheBytes = ConvertFrom-Size $CacheSize
    $free = (Get-PSDrive -Name ($ConfigDir.Substring(0, 1))).Free
    if (Test-Path -LiteralPath $CachePath) { $free += (Get-Item -LiteralPath $CachePath).Length }
    if ($free - $cacheBytes -lt $MinFreeAfterCache) {
        throw "Not enough free space for a $CacheSize cache: $(Format-GiB $free) free, and $(Format-GiB $MinFreeAfterCache) must stay free"
    }
    Write-Config
    $null = Invoke-Nasdisk @('chap-create', '-c', $ConfPath)
    Add-Note "Formatting the NAS test LUN (disk $($nasLun.Number), serial $NasSerial) for nasdisk"
    $zBefore = Get-ZvolBytes
    $fmt = Invoke-Nasdisk @('image-format', '-c', $ConfPath, '--yes-destroy-data', '--label', $Name)
    foreach ($l in @($fmt.Output | Where-Object { $_ -match 'trim' })) { Add-Note "image-format: $l" }
    $zAfter = Wait-ZvolSettled
    Add-Note ('zvol {0} after image-format: {1} referenced (was {2})' -f $Zvol, (Format-Zvol $zAfter), (Format-Zvol $zBefore))
    $null = Invoke-Nasdisk @('cache-create', '-c', $ConfPath, '--replace')
    $ci = Invoke-Nasdisk @('cache-info', '-c', $ConfPath)
    if (-not ($ci.Output -match 'writes:\s+write-back')) { throw 'The new cache is not in write-back mode' }

    # 3. Serve, log in, make the volume.
    $disk = Start-Disk 'first'
    $D = Mount-TrialVolume $disk

    # 4. Copy (writes complete in the log), check while writeback runs.
    if (-not $SourceDir) { $SourceDir = Find-SteamGame }
    $SourceDir = $SourceDir.TrimEnd('\')
    $leaf = Split-Path -Leaf $SourceDir
    $dest = "${D}:\data\$leaf"
    Add-Note "Test data: $SourceDir"
    $src = Get-TreeHashes $SourceDir
    Add-Note ('Source: {0} files, {1}, hashed in {2:N1} s' -f $src.Files, (Format-GiB $src.Bytes), $src.Seconds)

    $sw = [Diagnostics.Stopwatch]::StartNew()
    $code = Wait-Copy (Copy-Tree $SourceDir $dest 'robocopy-copy1.txt') 'copy 1'
    Write-VolumeCache -DriveLetter $D
    $sw.Stop()
    if ($code -ge 8) { throw "robocopy failed with exit code $code" }
    $copyMiBs = [math]::Round($src.Bytes / 1MB / $sw.Elapsed.TotalSeconds, 0)
    Add-Note ('Copy to {0}: {1} in {2:N1} s ({3} MiB/s), write-back with a {4} log' -f $dest, (Format-GiB $src.Bytes),
        $sw.Elapsed.TotalSeconds, $copyMiBs, $LogSize)
    Add-Result "copy 1 (write-back, $LogSize log)" $copyMiBs $null $null $null ''
    Get-NewStats 'copy 1'

    Disconnect-Loop
    $disk = Connect-Loop
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    Compare-Hashes $src (Get-TreeHashes $dest) 'read 1 (while writeback runs: from the log and the NAS)'
    Get-NewStats 'read 1'
    Wait-WrittenBack 'copy 1'

    # 5. Kill serve in the middle of a second copy, restart it at once.
    $dest2 = "${D}:\data2\$leaf"
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $copy2 = Copy-Tree $SourceDir $dest2 'robocopy-copy2.txt'
    Start-Sleep -Seconds $KillAfter
    if ($copy2.Process.HasExited) {
        $failures.Add("copy 2 ended before the kill ($KillAfter s); use a smaller -KillAfter")
    }
    Get-NewStats 'copy 2 until the kill'
    $killedAt = Stop-ServeHard
    Start-Serve 'after-kill'
    $restarted = ((Get-Date) - $killedAt).TotalSeconds
    Wait-Reconnected
    Add-Note ('serve was running again {0:N1} s after the kill, and the initiator connected again {1:N1} s after it' -f
        $restarted, ((Get-Date) - $killedAt).TotalSeconds)
    # Without MPIO the initiator holds requests for 60 s (MaxRequestHoldTime)
    # and then fails them: Windows loses the writes it had queued.
    if ($restarted -gt 20) { $failures.Add(('the restart after the kill took {0:N1} s; it must stay well under 60 s' -f $restarted)) }
    $code = Wait-Copy $copy2 'copy 2 (nasdisk killed and restarted during it)'
    $sw.Stop()
    Add-Result "copy 2 (killed and restarted at $KillAfter s)" ([math]::Round($src.Bytes / 1MB / $sw.Elapsed.TotalSeconds, 0)) `
        $null $null $null "robocopy exit code $code"
    $code2 = Wait-Copy (Copy-Tree $SourceDir $dest2 'robocopy-copy2-again.txt') 'copy 2 again (finishes anything that failed)'
    if ($code2 -ge 8) { $failures.Add("copy 2 could not be finished (robocopy exit code $code2)") }
    Write-VolumeCache -DriveLetter $D
    try {
        $scan = "$(Repair-Volume -DriveLetter $D -Scan -ErrorAction Stop)"
    } catch {
        $scan = "failed: $($_.Exception.Message)"
    }
    Add-Note "Volume scan after the kill (Repair-Volume -Scan): $scan"
    if ($scan -notmatch '^(NoErrorsFound|0)$') { $failures.Add("Repair-Volume -Scan after the kill: $scan") }
    Get-NewStats 'copy 2'
    Disconnect-Loop
    $disk = Connect-Loop
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    $dest2 = "${D}:\data2\$leaf"
    Compare-Hashes $src (Get-TreeHashes $dest2) 'read 2 (second copy, after the kill)'
    Compare-Hashes $src (Get-TreeHashes $dest) 'read 3 (first copy, after the kill)'
    Get-NewStats 'read 2 and 3'
    Wait-WrittenBack 'copy 2'

    # 6. DiskSpd: writes fill the log, then go at writeback's speed.
    $testFile = "${D}:\diskspd\test.dat"
    New-Item -ItemType Directory -Force -Path "${D}:\diskspd" | Out-Null
    if (Test-Path -LiteralPath $testFile) { Remove-Item -LiteralPath $testFile -Force }
    Invoke-DiskSpdFile 'create-8G' $testFile @('-c8G', '-b1M', '-o1', '-t1', '-w0') 1
    Invoke-DiskSpdFile 'wb seq-write-1M-QD8 (5 s)' $testFile @('-f2G', '-b1M', '-o8', '-t1', '-w100', '-Zr') 5
    Wait-WrittenBack 'seq-write'
    Invoke-DiskSpdFile 'wb rand-write-4K-QD32' $testFile @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w100', '-Zr') $Seconds 2
    Invoke-DiskSpdFile 'wb rand-read-4K-QD32 after writes' $testFile @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w0') $Seconds 2
    Wait-WrittenBack 'rand-write'

    # 7. A clean stop must release the volume; then an empty cache reads
    # everything from the NAS. After the logout nothing writes, so once
    # writeback has caught up the log stays empty.
    Disconnect-Loop
    Wait-WrittenBack 'logout'
    Start-Sleep -Seconds 3
    Stop-Serve
    $null = Invoke-Nasdisk @('cache-info', '-c', $ConfPath)
    if (Test-ImageDirty) {
        throw 'After a clean stop with the log written back, the volume is still marked dirty (tied to the cache)'
    }
    Add-Note 'After the clean stop the volume is released (dirty flag clear); replacing the cache with an empty one'
    $null = Invoke-Nasdisk @('cache-create', '-c', $ConfPath, '--replace')
    $disk = Start-Disk 'empty-cache'
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\$leaf"
    $dest2 = "${D}:\data2\$leaf"
    $testFile = "${D}:\diskspd\test.dat"
    Invoke-ReadTree 'read-tree 8 threads (empty cache: from the NAS)' $dest2 8
    Compare-Hashes $src (Get-TreeHashes $dest) 'read 4 (first copy, empty cache: from the NAS)'
    Compare-Hashes $src (Get-TreeHashes $dest2) 'read 5 (second copy, empty cache)'
    Get-NewStats 'read 4 and 5'

    # 8. TRIM through the log: deletes, then a retrim.
    $zBefore = Get-ZvolBytes
    $trimsBefore = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'NAS trim of|writeback.*trim.*fail').Count
    Remove-Item -LiteralPath $testFile -Force
    Remove-Item -LiteralPath "${D}:\data2" -Recurse -Force
    Write-VolumeCache -DriveLetter $D
    Wait-WrittenBack 'deletes'
    $zDeleted = Wait-ZvolSettled
    try { Optimize-Volume -DriveLetter $D -ReTrim -ErrorAction Stop } catch { Add-Note "Optimize-Volume -ReTrim: $($_.Exception.Message)" }
    Wait-WrittenBack 'retrim'
    $zAfter = Wait-ZvolSettled
    $trimErrors = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'NAS trim of|writeback.*trim.*fail').Count - $trimsBefore
    Add-Note ('TRIM: deleted the second copy and the DiskSpd file; zvol {0} referenced {1}, then {2} after the deletes, {3} after a retrim; new trim warnings: {4}' -f
        $Zvol, (Format-Zvol $zBefore), (Format-Zvol $zDeleted), (Format-Zvol $zAfter), $trimErrors)
    if ($trimErrors -gt 0) { $failures.Add("NAS trims failed ($trimErrors warnings in the serve log)") }
    Get-NewStats 'trim'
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
    Stop-Disk
    # A session whose serve died stays, reconnecting, until logged out.
    try { Clear-StaleLoopSession } catch { $failures.Add("logout: $($_.Exception.Message)"); Write-Log $_.Exception.Message }
    try { $null = Invoke-Nasdisk @('cache-info', '-c', $ConfPath) -AllowFailure } catch { }
    try { $null = Invoke-Nasdisk @('image-info', '-c', $ConfPath) -AllowFailure } catch { }
    try { Write-SystemEvents $trialStart } catch { Write-Log "System log: $($_.Exception.Message)" }
    $text = ($results | Select-Object Test, 'MiB/s', IOPS, AvgMs, P99Ms, Note | Format-Table -AutoSize | Out-String -Width 220)
    $text += "`r`nNotes:`r`n" + ($notes -join "`r`n") + "`r`n"
    if ($failures.Count -gt 0) { $text += "`r`nFailures:`r`n" + ($failures -join "`r`n") + "`r`n" }
    try { $results | Export-Csv -NoTypeInformation -LiteralPath (Join-Path $OutDir 'results.csv') } catch { }
    Set-Content -LiteralPath (Join-Path $OutDir 'summary.txt') -Value $text
    Write-Host $text
}
if ($failures.Count -gt 0) { exit 1 }
