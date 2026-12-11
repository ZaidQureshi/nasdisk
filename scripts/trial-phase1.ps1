<#
.SYNOPSIS
    Phase 1 trial: the nasdisk SSD read cache on this PC, end to end, with
    the TrueNAS test LUN as the NAS volume.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1.

    1. Logs in to the TrueNAS test LUN if needed and checks it by serial
       number, size and bus.
    2. Writes the configuration to -ConfigDir, makes the loopback CHAP
       secret, FORMATS THE TEST LUN FOR NASDISK (everything on it is lost)
       and creates the cache file. -Reuse skips this step and keeps both.
    3. Starts `nasdisk serve`, logs the Windows iSCSI initiator in over
       127.0.0.1 with CHAP, and creates a GPT disk with one NTFS volume
       (16 KiB clusters) on the new disk.
    4. Copies a test folder onto the volume (by default the largest Steam
       game of at most -MaxSourceBytes; the Steam library is only read),
       then checks the SHA-256 of every file twice: after logging out and
       in again (cold SSD cache), and after a clean restart of serve (warm
       cache), each pass timed. Then reads the folder with nasdisk
       read-tree, unbuffered, with 1 and 8 threads (the source on C: too,
       for comparison).
    5. Runs DiskSpd on a test file on the volume, unbuffered: first reads
       (from the NAS), repeated reads (from the SSD), random 4 KiB reads,
       and writes (which go through to the NAS).
    6. With serve stopped, times random reads of the cache file itself
       (DiskSpd and nasdisk bench-read; reads only), to tell the SSD's
       speed apart from the rest of the stack.
    7. Restarts serve with io = overlapped (step 3 to 5 use io = handles):
       checks every file again, repeats read-tree and the DiskSpd reads,
       copies the test folder a second time, logs out and in, reads the
       copy with 8 threads (from the NAS) and checks it.
    8. Deletes the second copy and the DiskSpd file, and checks that the
       zvol on the NAS shrank (over SSH, if this PC's key works), first from
       the file system's own TRIMs, then after a retrim. Then logs out and
       stops serve (unless -KeepRunning). The volume's data stays on the
       NAS.

    A session to the loopback target left by an earlier run is logged out
    first. Logouts take the disk offline first and retry for a minute if
    Windows says the disk is in use.

    serve logs statistics every second; the summary shows a steady-state
    line for each DiskSpd test, with where the time went.

    The connection-owner check (PID 4 or the MSiSCSI service's process may
    connect) is on by default. If the initiator's connections are refused
    anyway, the script notes it, turns the check off in the configuration
    and goes on.

    Results: log.txt, summary.txt, the serve logs and DiskSpd outputs in
    -OutDir.

.EXAMPLE
    .\trial-phase1.ps1
#>
[CmdletBinding()]
param(
    [string]$Nasdisk = "$env:USERPROFILE\Documents\claude\nasdisk\target\release\nasdisk.exe",
    [string]$DiskSpd = "$env:USERPROFILE\Documents\claude\nasdisk-spike\diskspd\amd64\diskspd.exe",
    [string]$OutDir = "$env:USERPROFILE\Documents\claude\nasdisk-trial\results\$(Get-Date -Format 'yyyyMMdd-HHmmss')",
    [string]$ConfigDir = "$env:ProgramData\nasdisk",
    [string]$Name = 'trial',
    [string]$CacheSize = '48G',
    [long]$MinFreeAfterCache = 20GB,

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

    [int]$Seconds = 15,
    [switch]$Reuse,
    [switch]$KeepRunning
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
$script:TrialName = 'trial-phase1.ps1'
# Steps 3 to 6 use io = handles; step 7 io = overlapped (the default).
$script:Io = 'handles'
# Write-through: no write log.
$script:LogSize = $null

. (Join-Path $PSScriptRoot 'trial-common.ps1')


# ----------------------------------------------------------------- main --

try {
    Write-Log "nasdisk Phase 1 trial, results in $OutDir"
    Disable-QuickEdit
    Write-Log ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' '))
    $repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $Nasdisk))
    try { Add-Note ('nasdisk commit: ' + ((Invoke-Native 'git.exe' @('-C', $repo, 'log', '-1', '--format=%h %s')).Output -join ' ')) } catch { }
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)
    Write-Environment

    # 1. The NAS LUN, and no leftover session to the loopback target.
    $nasLun = Connect-Nas
    Clear-StaleLoopSession
    $null = Invoke-Nasdisk @('list-disks')

    # 2. Configuration, secret, format, cache.
    if (-not $Reuse) {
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
    } elseif (-not (Test-Path -LiteralPath $ConfPath)) {
        throw "-Reuse needs an existing configuration at $ConfPath"
    }
    $null = Invoke-Nasdisk @('image-info', '-c', $ConfPath)
    $null = Invoke-Nasdisk @('cache-info', '-c', $ConfPath)

    # 3. Serve, log in, make the volume.
    $disk = Start-Disk 'first'
    $D = Mount-TrialVolume $disk

    # 4. Copy and verify.
    if (-not $SourceDir) { $SourceDir = Find-SteamGame }
    $SourceDir = $SourceDir.TrimEnd('\')
    $dest = "${D}:\data\" + (Split-Path -Leaf $SourceDir)
    Add-Note "Test data: $SourceDir"
    $src = Get-TreeHashes $SourceDir
    Add-Note ('Source: {0} files, {1}, hashed in {2:N1} s' -f $src.Files, (Format-GiB $src.Bytes), $src.Seconds)
    Invoke-ReadTree 'read-tree 1 thread (source on C:)' $SourceDir 1
    Invoke-ReadTree 'read-tree 8 threads (source on C:)' $SourceDir 8

    $sw = [Diagnostics.Stopwatch]::StartNew()
    $rc = Invoke-Native 'robocopy.exe' @($SourceDir, $dest, '/MIR', '/COPY:DAT', '/DCOPY:T', '/R:1', '/W:1', '/MT:8', '/NP', '/NFL', '/NDL', '/NJH')
    Write-VolumeCache -DriveLetter $D
    $sw.Stop()
    foreach ($l in @($rc.Output | Where-Object { $_ -match '\S' } | Select-Object -Last 8)) { Write-Log "  $l" }
    if ($rc.ExitCode -ge 8) { throw "robocopy failed with exit code $($rc.ExitCode)" }
    $copyMiBs = [math]::Round($src.Bytes / 1MB / $sw.Elapsed.TotalSeconds, 0)
    Add-Note ('Copy to {0}: {1} in {2:N1} s ({3} MiB/s), writes go through to the NAS' -f $dest, (Format-GiB $src.Bytes),
        $sw.Elapsed.TotalSeconds, $copyMiBs)
    Add-Result 'copy (write-through)' $copyMiBs $null $null $null ''
    Get-NewStats 'copy'

    # Log out and in again so that Windows' own file cache is empty. The
    # drive letter is looked up again after every login.
    Disconnect-Loop
    $disk = Connect-Loop
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\" + (Split-Path -Leaf $SourceDir)
    Compare-Hashes $src (Get-TreeHashes $dest) 'read 1 (cold SSD cache)'
    Get-NewStats 'read 1'

    # A clean restart: the saved cache map makes the next start warm.
    Stop-Disk
    $disk = Start-Disk 'second'
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\" + (Split-Path -Leaf $SourceDir)
    Compare-Hashes $src (Get-TreeHashes $dest) 'read 2 (warm SSD cache, after a restart)'
    Get-NewStats 'read 2'
    Invoke-ReadTree 'read-tree 1 thread (warm SSD cache)' $dest 1
    Invoke-ReadTree 'read-tree 8 threads (warm SSD cache)' $dest 8

    # 5. DiskSpd on a test file, unbuffered.
    $testFile = "${D}:\diskspd\test.dat"
    New-Item -ItemType Directory -Force -Path "${D}:\diskspd" | Out-Null
    if (Test-Path -LiteralPath $testFile) { Remove-Item -LiteralPath $testFile -Force }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    Invoke-DiskSpdFile 'create-8G' $testFile @('-c8G', '-b1M', '-o1', '-t1', '-w0') 1
    $sw.Stop()
    Add-Note ('Created the 8 GiB DiskSpd file in {0:N1} s' -f $sw.Elapsed.TotalSeconds)
    Invoke-DiskSpdFile 'seq-read-1M-QD8 first (NAS)' $testFile @('-b1M', '-o8', '-t1', '-w0') 12
    Invoke-DiskSpdFile 'seq-read-1M-QD8 again (SSD)' $testFile @('-f2G', '-b1M', '-o8', '-t1', '-w0') $Seconds 2
    Invoke-DiskSpdFile 'rand-read-4K-QD32 (SSD)' $testFile @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w0') $Seconds 2
    Invoke-DiskSpdFile 'rand-read-4K-QD1 (SSD)' $testFile @('-f2G', '-r', '-b4K', '-o1', '-t1', '-w0') $Seconds 2
    Invoke-DiskSpdFile 'seq-write-1M-QD8 (to NAS)' $testFile @('-f2G', '-b1M', '-o8', '-t1', '-w100', '-Zr') $Seconds 2
    Invoke-DiskSpdFile 'rand-write-4K-QD32 (to NAS)' $testFile @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w100', '-Zr') 10 2
    Invoke-DiskSpdFile 'rand-read-4K-QD32 after writes' $testFile @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w0') 10 2

    # 6. The cache file alone, with serve stopped.
    Stop-Disk
    Invoke-CacheReadBench

    # 7. Overlapped I/O to the NAS disk and the cache file.
    $script:Io = 'overlapped'
    Write-Config
    $disk = Start-Disk 'third'
    $D = Mount-TrialVolume $disk
    $dest = "${D}:\data\" + (Split-Path -Leaf $SourceDir)
    $testFile = "${D}:\diskspd\test.dat"
    Compare-Hashes $src (Get-TreeHashes $dest) 'read 3 (warm SSD cache, io = overlapped)'
    Get-NewStats 'read 3'
    Invoke-ReadTree 'ovl read-tree 1 thread (warm SSD cache)' $dest 1
    Invoke-ReadTree 'ovl read-tree 8 threads (warm SSD cache)' $dest 8
    # The first pass refetches what the write tests replaced; the rest are
    # served from the SSD.
    Invoke-DiskSpdFile 'ovl seq-read-1M-QD8 (refill)' $testFile @('-f2G', '-b1M', '-o8', '-t1', '-w0') $Seconds 2
    Invoke-DiskSpdFile 'ovl rand-read-4K-QD32 (SSD)' $testFile @('-f2G', '-r', '-b4K', '-o8', '-t4', '-w0') $Seconds 2
    Invoke-DiskSpdFile 'ovl rand-read-4K-QD1 (SSD)' $testFile @('-f2G', '-r', '-b4K', '-o1', '-t1', '-w0') $Seconds 2
    Invoke-DiskSpdFile 'ovl seq-read-1M-QD8 again (SSD)' $testFile @('-f2G', '-b1M', '-o8', '-t1', '-w0') $Seconds 2
    $dest2 = "${D}:\data2\" + (Split-Path -Leaf $SourceDir)
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $rc = Invoke-Native 'robocopy.exe' @($SourceDir, $dest2, '/MIR', '/COPY:DAT', '/DCOPY:T', '/R:1', '/W:1', '/MT:8', '/NP', '/NFL', '/NDL', '/NJH')
    Write-VolumeCache -DriveLetter $D
    $sw.Stop()
    if ($rc.ExitCode -ge 8) { throw "robocopy (second copy) failed with exit code $($rc.ExitCode)" }
    $copyMiBs = [math]::Round($src.Bytes / 1MB / $sw.Elapsed.TotalSeconds, 0)
    Add-Note ('Second copy to {0}: {1} in {2:N1} s ({3} MiB/s), io = overlapped' -f $dest2, (Format-GiB $src.Bytes),
        $sw.Elapsed.TotalSeconds, $copyMiBs)
    Add-Result 'copy 2 (write-through, io = overlapped)' $copyMiBs $null $null $null ''
    Disconnect-Loop
    $disk = Connect-Loop
    $D = Mount-TrialVolume $disk
    $dest2 = "${D}:\data2\" + (Split-Path -Leaf $SourceDir)
    $testFile = "${D}:\diskspd\test.dat"
    Invoke-ReadTree 'ovl read-tree 8 threads (second copy, cold: from the NAS)' $dest2 8
    Compare-Hashes $src (Get-TreeHashes $dest2) 'read 4 (second copy, io = overlapped)'
    Get-NewStats 'read 4'

    # 8. TRIM: free about 15 GiB on the volume and see the zvol shrink, first
    # from the TRIMs NTFS sends as it deletes, then after a retrim.
    $zBefore = Get-ZvolBytes
    $trimsBefore = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'NAS trim of').Count
    Remove-Item -LiteralPath $testFile -Force
    Remove-Item -LiteralPath "${D}:\data2" -Recurse -Force
    Write-VolumeCache -DriveLetter $D
    $zDeleted = Wait-ZvolSettled
    try { Optimize-Volume -DriveLetter $D -ReTrim -ErrorAction Stop } catch { Add-Note "Optimize-Volume -ReTrim: $($_.Exception.Message)" }
    $zAfter = Wait-ZvolSettled
    $trimErrors = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'NAS trim of').Count - $trimsBefore
    Add-Note ('TRIM: deleted the second copy and the DiskSpd file; zvol {0} referenced {1}, then {2} after the deletes, {3} after a retrim; new NAS trim warnings: {4}' -f
        $Zvol, (Format-Zvol $zBefore), (Format-Zvol $zDeleted), (Format-Zvol $zAfter), $trimErrors)
    if ($trimErrors -gt 0) { $failures.Add("NAS trims failed ($trimErrors warnings in the serve log)") }
    Get-NewStats 'trim'

    if ($KeepRunning) {
        Add-Note "Left running: drive ${D}: is the nasdisk volume. Stop with: Disconnect-IscsiTarget -NodeAddress $LoopIqn, then nasdisk stop -c $ConfPath"
    }
} catch {
    $failures.Add("main: $($_.Exception.Message)")
    Write-Log "FAILED: $($_.Exception.Message)"
    Write-Log "$($_.ScriptStackTrace)"
} finally {
    if (-not $KeepRunning -or $failures.Count -gt 0) { Stop-Disk }
    try { $null = Invoke-Nasdisk @('cache-info', '-c', $ConfPath) -AllowFailure } catch { }
    $text = ($results | Select-Object Test, 'MiB/s', IOPS, AvgMs, P99Ms, Note | Format-Table -AutoSize | Out-String -Width 220)
    $text += "`r`nNotes:`r`n" + ($notes -join "`r`n") + "`r`n"
    if ($failures.Count -gt 0) { $text += "`r`nFailures:`r`n" + ($failures -join "`r`n") + "`r`n" }
    try { $results | Export-Csv -NoTypeInformation -LiteralPath (Join-Path $OutDir 'results.csv') } catch { }
    Set-Content -LiteralPath (Join-Path $OutDir 'summary.txt') -Value $text
    Write-Host $text
}
if ($failures.Count -gt 0) { exit 1 }
