<#
.SYNOPSIS
    Measures the nasdisk loopback iSCSI path through the
    Windows inbox iSCSI initiator, tries larger initiator settings, and
    checks whether cache flushes reach the NAS's disks.

.DESCRIPTION
    Must run elevated (the iSCSI, Storage and PnP cmdlets need it). Written
    for Windows PowerShell 5.1.

    Loopback: for each -LoopConfig entry ("name=ram-target options") the
    script starts `nasdisk ram-target` with those options, logs in, finds
    the disk by serial number and size, runs the DiskSpd tests on the raw
    disk, logs out and stops the target. After the first entry's tests it
    also runs the flush probe, as a baseline for the NAS. The target
    serves RAM, so the write tests lose nothing.

    -TuneInitiator saves the Windows iSCSI initiator's transfer settings
    (FirstBurstLength, MaxBurstLength, MaxRecvDataSegmentLength and
    MaxTransferLength), raises them, restarts the initiator (only when it
    has no sessions), repeats the first loopback entry as "tuned", then
    restores the saved values and restarts the initiator again. Until they
    are restored, the saved values are kept in
    %USERPROFILE%\.nasdisk\iscsi-initiator-original.json, and a later run
    restores from that file.

    -NasBench runs the round 1 NAS tests and the TRIM check: EVERYTHING ON
    THE NAS LUN IS DESTROYED.

    -NasFlushProbe logs in to the NAS LUN, records its cache settings and
    the zvol's sync settings, and times 4 KiB writes in four modes (plain,
    then flush, write-through, and a SYNCHRONIZE CACHE sent straight to the
    disk) while counting ZFS intent log commits on the NAS over SSH. It
    writes 4 KiB blocks 64 KiB apart from 1 GiB on, destroying data there.

    Disk selection is defensive. A disk is only used when it belongs to the
    iSCSI session this script opened, is on the iSCSI bus, is not a boot or
    system disk, and has the expected size (and serial number, where known).
    Otherwise the script stops before any write.

    The results table, notes and failures go to summary.txt in -OutDir,
    which is written last.

.EXAMPLE
    .\bench-loopback.ps1 -LoopConfig 'pool=--prefault','inline=--prefault --workers 0' -TuneInitiator

.EXAMPLE
    .\bench-loopback.ps1 -SkipLoopback -NasFlushProbe -NasPortal 192.0.2.10 `
        -NasTarget iqn.2005-10.org.freenas.ctl:nasdisk-test -NasUser mypc -NasSizeBytes 100GB `
        -NasZvol tank/nasdisk/test -SshTarget admin@192.0.2.10
#>
[CmdletBinding()]
param(
    [string]$Nasdisk = "$PSScriptRoot\..\target\release\nasdisk.exe",
    [string]$DiskSpd = "$PSScriptRoot\..\tools\diskspd\amd64\diskspd.exe",
    [string]$OutDir = "$PSScriptRoot\..\target\trials\$(Get-Date -Format 'yyyyMMdd-HHmmss')",
    [int]$Seconds = 10,
    [int]$WarmupSeconds = 2,

    # Loopback runs: "name=ram-target options". The script sets --listen,
    # --iqn and --size itself.
    [string[]]$LoopConfig = @('default=--prefault'),
    [switch]$SkipLoopback,
    [string]$LoopTarget = 'iqn.2026-12.local.nasdisk:ramdisk',
    [string]$LoopSerial = 'NASDISKRAM0001',
    [long]$LoopSizeBytes = 8GB,

    # Windows initiator tuning experiment (loopback only).
    [switch]$TuneInitiator,
    [int]$TuneFirstBurst = 262144,
    [int]$TuneMaxBurst = 1048576,
    [int]$TuneMaxRecvData = 262144,
    [int]$TuneMaxTransfer = 1048576,
    [switch]$KeepTuning,

    # NAS
    [switch]$NasBench,
    [switch]$NasFlushProbe,
    [string]$NasPortal,
    [int]$NasPort = 3260,
    [string]$NasTarget,
    [string]$NasUser,
    [string]$ChapFile = "$env:USERPROFILE\.nasdisk\nas-chap.txt",
    [long]$NasSizeBytes,
    [string]$NasSerial,
    [long]$NasTestBytes = 4GB,
    [string]$NasZvol,
    [string]$SshTarget,
    [switch]$SkipTrimTest,
    [int]$ProbeCount = 200,

    # Stale discovery portals to remove first, as "address:port".
    [string[]]$RemovePortal = @()
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
if (-not (Test-Path -LiteralPath $DiskSpd)) { throw "DiskSpd not found at $DiskSpd" }
if (-not (Test-Path -LiteralPath $Nasdisk)) { throw "nasdisk.exe not found at $Nasdisk" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$summaryPath = Join-Path $OutDir 'summary.txt'
$results = New-Object System.Collections.Generic.List[object]
$notes = New-Object System.Collections.Generic.List[string]
$failures = New-Object System.Collections.Generic.List[string]

# Under HKEY_LOCAL_MACHINE: the SCSI adapter device class.
$InitiatorClass = 'SYSTEM\CurrentControlSet\Control\Class\{4d36e97b-e325-11ce-bfc1-08002be10318}'
$TuneNames = @('FirstBurstLength', 'MaxBurstLength', 'MaxRecvDataSegmentLength', 'MaxTransferLength')
$ZilKeys = [ordered]@{
    zil_commit_count              = 'commits'
    zil_commit_writer_count       = 'writer'
    zil_itx_count                 = 'itx'
    zil_itx_metaslab_normal_count = 'normal-blocks'
    zil_itx_metaslab_slog_count   = 'slog-blocks'
}

function Write-Log([string]$msg) {
    $line = '{0}  {1}' -f (Get-Date -Format 'HH:mm:ss'), $msg
    Write-Host $line
    Add-Content -LiteralPath (Join-Path $OutDir 'log.txt') -Value $line
}

# A line that also goes into summary.txt.
function Add-Note([string]$msg) {
    $notes.Add($msg)
    Write-Log $msg
}

function Invoke-Phase([string]$Name, [scriptblock]$Body) {
    Write-Log "=== $Name"
    try {
        $null = & $Body
    } catch {
        $failures.Add("${Name}: $($_.Exception.Message)")
        Write-Log "FAILED ${Name}: $($_.Exception.Message)"
        Write-Log "$($_.ScriptStackTrace)"
    }
}

# Runs a console program and returns its output lines (stderr included) and
# exit code. Windows PowerShell turns redirected stderr into errors, which
# 'Stop' would make fatal, so the preference is relaxed around the call.
function Invoke-Native([string]$Exe, [string[]]$ArgList) {
    $eap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = -1 # stays -1 if the program cannot start
    try {
        $out = @(& $Exe @ArgList 2>&1 | ForEach-Object { "$_" })
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $eap
    }
    return [pscustomobject]@{ Output = $out; ExitCode = $code }
}

# Keeps a click in the console window from pausing the script (QuickEdit
# selection blocks console output, and with it the script).
function Disable-QuickEdit {
    try {
        Add-Type -Namespace NasdiskBench -Name ConsoleMode -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern IntPtr GetStdHandle(int nStdHandle);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GetConsoleMode(IntPtr h, out uint mode);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleMode(IntPtr h, uint mode);
'@
        $h = [NasdiskBench.ConsoleMode]::GetStdHandle(-10)
        [uint32]$mode = 0
        if ([NasdiskBench.ConsoleMode]::GetConsoleMode($h, [ref]$mode)) {
            # Clear ENABLE_QUICK_EDIT_MODE (0x40); ENABLE_EXTENDED_FLAGS (0x80)
            # makes the change stick.
            $new = [uint32](($mode -band 0xFFBF) -bor 0x80)
            if ([NasdiskBench.ConsoleMode]::SetConsoleMode($h, $new)) { Write-Log 'QuickEdit is off for this window' }
        }
    } catch {
        Write-Log "Could not turn QuickEdit off: $($_.Exception.Message)"
    }
}

# ---------------------------------------------------------------- iSCSI --

function Remove-Portal([string]$Spec) {
    $m = [regex]::Match($Spec, '^(.+):(\d+)$')
    if (-not $m.Success) { throw "Bad portal '$Spec'; expected address:port" }
    $addr = $m.Groups[1].Value
    $port = [int]$m.Groups[2].Value
    try {
        $p = @(Get-IscsiTargetPortal -ErrorAction SilentlyContinue |
            Where-Object { $_.TargetPortalAddress -eq $addr -and [int]$_.TargetPortalPortNumber -eq $port })
        if ($p.Count -gt 0) {
            # Piping the portal object avoids the "Type mismatch" that
            # -TargetPortalPortNumber gives.
            $p | Remove-IscsiTargetPortal -Confirm:$false | Out-Null
            Write-Log "Removed discovery portal ${addr}:$port"
        }
    } catch {
        Write-Log "Removing portal ${addr}:${port}: $($_.Exception.Message)"
    }
}

function Disconnect-TestTarget {
    param([string]$Portal, [int]$Port, [string]$Node)
    try {
        $t = @(Get-IscsiTarget -ErrorAction SilentlyContinue | Where-Object { $_.NodeAddress -eq $Node -and $_.IsConnected })
        if ($t.Count -gt 0) { Disconnect-IscsiTarget -NodeAddress $Node -Confirm:$false | Out-Null }
    } catch {
        Write-Log "Logout from ${Node}: $($_.Exception.Message)"
    }
    $left = @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $Node -and $_.IsConnected })
    if ($left.Count -gt 0) { Write-Log "WARNING: $($left.Count) session(s) to $Node are still connected" }
    Remove-Portal "${Portal}:$Port"
}

function Connect-TestTarget {
    param([string]$Portal, [int]$Port, [string]$Node, [string]$User, [string]$Secret)
    $chap = @{}
    if ($User) {
        $chap = @{ AuthenticationType = 'ONEWAYCHAP'; ChapUsername = $User; ChapSecret = $Secret }
    }
    # Start from a clean slate if an earlier run left the portal behind.
    Disconnect-TestTarget -Portal $Portal -Port $Port -Node $Node
    # Discovery. Try without CHAP first (TrueNAS does not require it for
    # discovery by default), then with it.
    try {
        New-IscsiTargetPortal -TargetPortalAddress $Portal -TargetPortalPortNumber $Port | Out-Null
    } catch {
        if (-not $User) { throw }
        Write-Log "Discovery without CHAP failed ($($_.Exception.Message)); retrying with CHAP"
        New-IscsiTargetPortal -TargetPortalAddress $Portal -TargetPortalPortNumber $Port @chap | Out-Null
    }
    $target = @(Get-IscsiTarget | Where-Object { $_.NodeAddress -eq $Node })
    if ($target.Count -eq 0) { throw "Target $Node was not discovered at ${Portal}:$Port" }
    if (-not $target[0].IsConnected) {
        Connect-IscsiTarget -NodeAddress $Node -TargetPortalAddress $Portal -TargetPortalPortNumber $Port `
            -IsPersistent $false @chap | Out-Null
    }
    $session = @(Get-IscsiSession | Where-Object { $_.TargetNodeAddress -eq $Node -and $_.IsConnected })
    if ($session.Count -eq 0) { throw "No connected session to $Node" }
    return $session[0]
}

function Get-SessionDisk {
    param($Session, [long]$SizeBytes, [string]$Serial)
    $disk = $null
    for ($i = 0; $i -lt 30 -and -not $disk; $i++) {
        $disk = Get-Disk -iSCSISession $Session -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not $disk) { Start-Sleep -Milliseconds 500 }
    }
    if (-not $disk) { throw 'The iSCSI session has no disk' }
    $desc = 'disk {0}: {1}, serial "{2}", {3} bytes, bus {4}, boot {5}, system {6}' -f $disk.Number,
        $disk.FriendlyName, $disk.SerialNumber, $disk.Size, $disk.BusType, $disk.IsBoot, $disk.IsSystem
    Write-Log "Session disk is $desc"
    if ($disk.BusType -ne 'iSCSI') { throw "Refusing: not an iSCSI disk ($desc)" }
    if ($disk.IsBoot -or $disk.IsSystem -or $disk.Number -eq 0) { throw "Refusing: boot or system disk ($desc)" }
    if ($SizeBytes -and $disk.Size -ne $SizeBytes) { throw "Refusing: expected $SizeBytes bytes ($desc)" }
    if ($Serial -and (([string]$disk.SerialNumber).Trim() -ne $Serial)) { throw "Refusing: expected serial $Serial ($desc)" }
    if ($disk.IsOffline) { Set-Disk -Number $disk.Number -IsOffline $false }
    if ($disk.IsReadOnly) { Set-Disk -Number $disk.Number -IsReadOnly $false }
    return $disk
}

# ------------------------------------------------------- RAM disk target

function Split-LoopConfig([string]$Entry) {
    $m = [regex]::Match($Entry, '^([A-Za-z0-9_-]+)=(.*)$')
    if (-not $m.Success) { throw "Bad -LoopConfig entry '$Entry'; expected name=options" }
    if ($m.Groups[2].Value -match '(^|\s)--(size|listen|iqn)(\s|$)') {
        throw "-LoopConfig '$Entry' must not set --size, --listen or --iqn; the script sets them"
    }
    return [pscustomobject]@{ Name = $m.Groups[1].Value; Options = $m.Groups[2].Value }
}

function Start-RamTarget([string]$Name, [string]$Options) {
    if (Get-NetTCPConnection -LocalPort 3260 -State Listen -ErrorAction SilentlyContinue) {
        throw 'Something already listens on port 3260 (an earlier RAM disk target?); stop it first'
    }
    $log = Join-Path $OutDir "ram-target-$Name.log"
    $argList = @('ram-target', '--listen', '127.0.0.1:3260', '--iqn', $LoopTarget, '--size', "$LoopSizeBytes") +
        @($Options -split '\s+' | Where-Object { $_ })
    Write-Log ('{0}: nasdisk {1}' -f $Name, ($argList -join ' '))
    $p = Start-Process -FilePath $Nasdisk -ArgumentList $argList -NoNewWindow -PassThru `
        -RedirectStandardError $log -RedirectStandardOutput "$log.out"
    $null = $p.Handle # keeps ExitCode readable after the process ends
    $deadline = (Get-Date).AddSeconds(120)
    while (-not (Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort 3260 -State Listen -ErrorAction SilentlyContinue)) {
        if ($p.HasExited) { throw "the RAM disk target exited with code $($p.ExitCode); see $log" }
        if ((Get-Date) -gt $deadline) {
            Stop-Process -Id $p.Id -Force
            throw "the RAM disk target did not listen within 120 s; see $log"
        }
        Start-Sleep -Milliseconds 250
    }
    return [pscustomobject]@{ Name = $Name; Process = $p; Log = $log }
}

function Stop-RamTarget($RamTarget) {
    if (-not $RamTarget) { return }
    if (-not $RamTarget.Process.HasExited) {
        # Give the target a moment to log the end of the session.
        Start-Sleep -Seconds 1
        Stop-Process -Id $RamTarget.Process.Id -Force
        $null = $RamTarget.Process.WaitForExit(15000)
    }
    if (Test-Path -LiteralPath $RamTarget.Log) {
        $pattern = 'Normal session from|commands since|WARN|ERROR|allocated|serving'
        foreach ($m in @(Select-String -LiteralPath $RamTarget.Log -Pattern $pattern)) {
            Add-Note ('{0}: {1}' -f $RamTarget.Name, $m.Line.Trim())
        }
    }
}

# -------------------------------------------------------------- DiskSpd --

function Invoke-DiskSpd {
    param([string]$Name, [int]$DiskNumber, [string[]]$SpdArgs, [int]$Duration = 0, $RamTarget = $null)
    if ($Duration -le 0) { $Duration = $Seconds }
    $out = Join-Path $OutDir "$Name.txt"
    $allArgs = @("-d$Duration", "-W$WarmupSeconds", '-L') + $SpdArgs + @("#$DiskNumber")
    Write-Log ('{0}: diskspd {1}' -f $Name, ($allArgs -join ' '))
    $cpu0 = $null
    if ($RamTarget) { $cpu0 = $RamTarget.Process.TotalProcessorTime }
    $timeout = $Duration + $WarmupSeconds + 120
    $p = Start-Process -FilePath $DiskSpd -ArgumentList $allArgs -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError "$out.err"
    $null = $p.Handle # keeps ExitCode readable after the process ends
    if (-not $p.WaitForExit($timeout * 1000)) {
        $p.Kill()
        throw "$Name timed out after $timeout s"
    }
    $p.WaitForExit()
    $cores = $null
    if ($RamTarget) {
        $cores = [math]::Round(($RamTarget.Process.TotalProcessorTime - $cpu0).TotalSeconds / ($Duration + $WarmupSeconds), 2)
    }
    $text = Get-Content -LiteralPath $out -Raw
    if (-not $text) { $text = '' }
    # The "total:" row of the "Total IO" table: bytes | I/Os | MiB/s | I/O per s | AvgLat | LatStdDev
    $m = [regex]::Match($text, 'Total IO[\s\S]*?total:\s*([\d]+)\s*\|\s*([\d]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)')
    $p99 = [regex]::Match($text, '99th \|[^\r\n]*\|\s*([\d.]+)\s*[\r\n]')
    $cpu = [regex]::Match($text, 'avg\.\|\s*([\d.]+)%')
    $row = [pscustomobject]@{
        Test     = $Name
        'MiB/s'  = if ($m.Success) { [double]$m.Groups[3].Value } else { $null }
        IOPS     = if ($m.Success) { [double]$m.Groups[4].Value } else { $null }
        AvgMs    = if ($m.Success) { [double]$m.Groups[5].Value } else { $null }
        P99Ms    = if ($p99.Success) { [double]$p99.Groups[1].Value } else { $null }
        'CPU%'   = if ($cpu.Success) { [double]$cpu.Groups[1].Value } else { $null }
        TgtCores = $cores
        Exit     = $p.ExitCode
        Note     = ''
    }
    $results.Add($row)
    Write-Log ('{0}: {1} MiB/s, {2} IOPS, avg {3} ms, p99 {4} ms, CPU {5}%, target {6} cores, exit {7}' -f $row.Test,
        $row.'MiB/s', $row.IOPS, $row.AvgMs, $row.P99Ms, $row.'CPU%', $row.TgtCores, $row.Exit)
}

function Invoke-LoopbackSuite([string]$Name, [int]$DiskNumber, $RamTarget) {
    $f = "-f$LoopSizeBytes"
    $t = "loop-$Name"
    # -si (one shared sequential offset) only matters with several threads.
    Invoke-DiskSpd "$t-seq-write-1M-qd8" $DiskNumber @('-b1M', '-o8', '-t1', '-w100', '-Su', '-Z1M', $f) -RamTarget $RamTarget
    Invoke-DiskSpd "$t-seq-read-1M-qd8" $DiskNumber @('-b1M', '-o8', '-t1', '-w0', '-Su', $f) -RamTarget $RamTarget
    Invoke-DiskSpd "$t-seq-write-1M-qd32" $DiskNumber @('-b1M', '-o8', '-t4', '-si', '-w100', '-Su', '-Z1M', $f) -RamTarget $RamTarget
    Invoke-DiskSpd "$t-seq-read-1M-qd32" $DiskNumber @('-b1M', '-o8', '-t4', '-si', '-w0', '-Su', $f) -RamTarget $RamTarget
    Invoke-DiskSpd "$t-rand-read-4K-qd1" $DiskNumber @('-b4K', '-o1', '-t1', '-r', '-w0', '-Su', $f) -RamTarget $RamTarget
    Invoke-DiskSpd "$t-rand-read-4K-qd32" $DiskNumber @('-b4K', '-o32', '-t1', '-r', '-w0', '-Su', $f) -RamTarget $RamTarget
    Invoke-DiskSpd "$t-rand-write-4K-qd32" $DiskNumber @('-b4K', '-o32', '-t1', '-r', '-w100', '-Su', '-Z1M', $f) -RamTarget $RamTarget
    Invoke-DiskSpd "$t-rand-read-4K-qd128" $DiskNumber @('-b4K', '-o32', '-t4', '-r', '-w0', '-Su', $f) -RamTarget $RamTarget
}

# -LoginOnly logs in and out without testing, to see what was negotiated.
function Invoke-LoopConfig([string]$Name, [string]$Options, [switch]$FlushProbe, [switch]$LoginOnly) {
    $ramTarget = Start-RamTarget -Name $Name -Options $Options
    try {
        $s = Connect-TestTarget -Portal '127.0.0.1' -Port 3260 -Node $LoopTarget
        $d = Get-SessionDisk -Session $s -SizeBytes $LoopSizeBytes -Serial $LoopSerial
        if (-not $LoginOnly) {
            Invoke-LoopbackSuite -Name $Name -DiskNumber $d.Number -RamTarget $ramTarget
            if ($FlushProbe) { Invoke-Probe -Prefix "loop-$Name" -DiskNumber $d.Number -SizeBytes $LoopSizeBytes }
        }
    } finally {
        Disconnect-TestTarget -Portal '127.0.0.1' -Port 3260 -Node $LoopTarget
        Stop-RamTarget $ramTarget
    }
}

# The login values of the last normal session in a RAM disk target's log.
function Get-Negotiated([string]$Name) {
    $log = Join-Path $OutDir "ram-target-$Name.log"
    if (-not (Test-Path -LiteralPath $log)) { return }
    $m = @(Select-String -LiteralPath $log -Pattern 'Normal session from .*burst (\d+)/(\d+), data segments (\d+)/(\d+)')
    if ($m.Count -eq 0) { return }
    $g = $m[$m.Count - 1].Matches[0].Groups
    return [pscustomobject]@{
        FirstBurst     = [int]$g[1].Value
        MaxBurst       = [int]$g[2].Value
        TargetMrdsl    = [int]$g[3].Value
        InitiatorMrdsl = [int]$g[4].Value
    }
}

# ------------------------------------------------------------ the NAS ----

function Assert-NasParams {
    foreach ($p in 'NasPortal', 'NasTarget', 'NasUser', 'NasSizeBytes') {
        if (-not (Get-Variable -Name $p -ValueOnly)) { throw "-$p is required for the NAS tests" }
    }
}

function Read-ChapSecret {
    if (-not (Test-Path -LiteralPath $ChapFile)) { throw "CHAP secret file not found: $ChapFile" }
    return (Get-Content -LiteralPath $ChapFile -Raw).Trim()
}

# Runs a command on the NAS. Windows PowerShell does not escape double
# quotes in arguments to programs, so remote commands must not use them.
function Invoke-Ssh([string]$Command) {
    if (-not $SshTarget) { return }
    if ($Command.Contains('"')) { throw 'Remote commands must not contain double quotes' }
    $r = Invoke-Native 'ssh' @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', $SshTarget, $Command)
    if ($r.ExitCode -ne 0) {
        Write-Log ("ssh exit {0}: {1}" -f $r.ExitCode, ($r.Output -join ' | '))
        return
    }
    return $r.Output
}

function Get-ZvolUsed {
    if (-not $NasZvol) { return $null }
    $v = @(Invoke-Ssh "zfs get -Hp -o value used $NasZvol")
    if ($v.Count -eq 0 -or -not $v[0]) { return $null }
    return [long]$v[0]
}

# ZFS intent log counters: the zvol's own (OpenZFS 2.2 and later keep them
# per dataset) or, failing that, the whole system's.
function Get-ZilStats {
    if (-not $NasZvol) { return $null }
    $pool = $NasZvol.Split('/')[0]
    $fmt = 'f=$(grep -l -E ''^dataset_name +[0-9]+ +{0}$'' /proc/spl/kstat/zfs/{1}/objset-* 2>/dev/null | head -n 1); ' +
        'if [ -z $f ] || ! grep -q zil_commit_count $f; then f=/proc/spl/kstat/zfs/zil; fi; echo source $f; cat $f'
    $cmd = $fmt -f $NasZvol, $pool
    $out = @(Invoke-Ssh $cmd)
    if ($out.Count -eq 0) { return $null }
    $stats = @{ _source = $null }
    foreach ($line in $out) {
        if ($line -match '^source (\S+)') { $stats['_source'] = $Matches[1]; continue }
        if ($line -match '^(\w+)\s+\d+\s+(\d+)\s*$') { $stats[$Matches[1]] = [decimal]$Matches[2] }
    }
    return $stats
}

function Format-ZilDelta($Before, $After) {
    if (-not $Before -or -not $After) { return 'no ZIL counters' }
    $parts = @()
    foreach ($k in $ZilKeys.Keys) {
        if ($Before.ContainsKey($k) -and $After.ContainsKey($k)) {
            $parts += ('{0} +{1}' -f $ZilKeys[$k], ($After[$k] - $Before[$k]))
        }
    }
    $src = '?'
    if ($After['_source']) { $src = Split-Path -Leaf ([string]$After['_source']) }
    return ('ZIL {0} [{1}]' -f ($parts -join ', '), $src)
}

# Times 4 KiB writes in each mode with `nasdisk probe-flush`.
function Invoke-Probe([string]$Prefix, [int]$DiskNumber, [long]$SizeBytes, [switch]$Zil) {
    $first = $true
    foreach ($mode in 'write', 'flush', 'write-through', 'scsi-sync') {
        $z0 = $null
        $z1 = $null
        if ($Zil) { $z0 = Get-ZilStats }
        $r = Invoke-Native $Nasdisk @('probe-flush', '--disk', "$DiskNumber", '--expect-size', "$SizeBytes",
            '--mode', $mode, '--count', "$ProbeCount")
        if ($Zil) { $z1 = Get-ZilStats }
        foreach ($line in $r.Output) {
            if ($first -and $line -match '^(windows-cache|device-cache) ') { Add-Note "${Prefix}: $line" }
            else { Write-Log "  $line" }
        }
        $first = $false
        $m = [regex]::Match(($r.Output -join "`n"), 'probe-flush mode=\S+ count=(\d+) avg_us=(\d+) p50_us=(\d+) p99_us=(\d+) max_us=(\d+)')
        $note = if ($m.Success) { 'p50 {0} us, max {1} us' -f $m.Groups[3].Value, $m.Groups[5].Value } else { ($r.Output -join ' | ') }
        if ($Zil) { $note += '; ' + (Format-ZilDelta $z0 $z1) }
        $results.Add([pscustomobject]@{
                Test     = "$Prefix-probe-$mode"
                'MiB/s'  = $null
                IOPS     = $null
                AvgMs    = if ($m.Success) { [double]$m.Groups[2].Value / 1000 } else { $null }
                P99Ms    = if ($m.Success) { [double]$m.Groups[4].Value / 1000 } else { $null }
                'CPU%'   = $null
                TgtCores = $null
                Exit     = $r.ExitCode
                Note     = $note
            })
        Write-Log "${Prefix} probe ${mode}: exit $($r.ExitCode), $note"
    }
}

function Test-Trim([int]$DiskNumber) {
    $before = Get-ZvolUsed
    Write-Log "zvol used before TRIM: $before bytes"
    Initialize-Disk -Number $DiskNumber -PartitionStyle GPT
    $part = New-Partition -DiskNumber $DiskNumber -UseMaximumSize -AssignDriveLetter:$false
    # A quick NTFS format sends TRIM for the whole volume.
    $part | Format-Volume -FileSystem NTFS -AllocationUnitSize 16384 -NewFileSystemLabel 'nasdisk-trim-test' `
        -Confirm:$false | Out-Null
    $after = $before
    for ($i = 0; $i -lt 12; $i++) {
        Start-Sleep -Seconds 5
        $after = Get-ZvolUsed
        if ($null -ne $before -and $null -ne $after -and $after -lt $before / 4) { break }
    }
    Write-Log "zvol used after TRIM: $after bytes"
    $results.Add([pscustomobject]@{ Test = 'nas-trim'; 'MiB/s' = $null; IOPS = $null; AvgMs = $null; P99Ms = $null;
            'CPU%' = $null; TgtCores = $null; Exit = $null; Note = "zvol used $before -> $after bytes" })
    Clear-Disk -Number $DiskNumber -RemoveData -RemoveOEM -Confirm:$false
}

function Invoke-NasBench {
    Assert-NasParams
    $secret = Read-ChapSecret
    try {
        $s = Connect-TestTarget -Portal $NasPortal -Port $NasPort -Node $NasTarget -User $NasUser -Secret $secret
        $secret = $null
        $d = Get-SessionDisk -Session $s -SizeBytes $NasSizeBytes -Serial $NasSerial
        $n = $d.Number
        $f = "-f$NasTestBytes"
        # Fill the test region with incompressible data first, so the reads
        # that follow read real blocks (unwritten zvol blocks read as holes).
        $fillSeconds = [int][math]::Ceiling($NasTestBytes / 150MB) + 5
        Invoke-DiskSpd 'nas-seq-write-1M-qd8' $n @('-b1M', '-o8', '-t1', '-w100', '-Su', '-Z1M', $f) -Duration $fillSeconds
        Invoke-DiskSpd 'nas-seq-read-1M-qd8' $n @('-b1M', '-o8', '-t1', '-w0', '-Su', $f)
        Invoke-DiskSpd 'nas-rand-read-4K-qd1' $n @('-b4K', '-o1', '-t1', '-r', '-w0', '-Su', $f)
        Invoke-DiskSpd 'nas-rand-read-4K-qd32' $n @('-b4K', '-o32', '-t1', '-r', '-w0', '-Su', $f)
        Invoke-DiskSpd 'nas-rand-write-4K-qd32' $n @('-b4K', '-o32', '-t1', '-r', '-w100', '-Su', '-Z1M', $f)
        Invoke-DiskSpd 'nas-rand-write-4K-qd1-fua' $n @('-b4K', '-o1', '-t1', '-r', '-w100', '-Sh', '-Z1M', $f)
        Invoke-DiskSpd 'nas-seq-write-1M-qd8-fua' $n @('-b1M', '-o8', '-t1', '-w100', '-Sh', '-Z1M', $f)
        if (-not $SkipTrimTest) { Test-Trim -DiskNumber $n }
    } finally {
        $secret = $null
        Disconnect-TestTarget -Portal $NasPortal -Port $NasPort -Node $NasTarget
    }
}

function Invoke-NasFlushProbe {
    Assert-NasParams
    $secret = Read-ChapSecret
    try {
        $s = Connect-TestTarget -Portal $NasPortal -Port $NasPort -Node $NasTarget -User $NasUser -Secret $secret
        $secret = $null
        $d = Get-SessionDisk -Session $s -SizeBytes $NasSizeBytes -Serial $NasSerial
        if ($NasZvol) {
            foreach ($l in @(Invoke-Ssh "zfs get -H -o property,value,source sync,logbias,volblocksize,compression $NasZvol")) {
                Add-Note "nas zfs: $l"
            }
        }
        # SCST's per-device settings, where this account may read them.
        $scst = 'grep -H . /sys/kernel/scst_tgt/devices/*/filename /sys/kernel/scst_tgt/devices/*/write_through ' +
            '/sys/kernel/scst_tgt/devices/*/nv_cache'
        foreach ($l in @(Invoke-Ssh $scst)) { Add-Note "nas scst: $l" }
        Invoke-Probe -Prefix 'nas' -DiskNumber $d.Number -SizeBytes $NasSizeBytes -Zil
    } finally {
        $secret = $null
        Disconnect-TestTarget -Portal $NasPortal -Port $NasPort -Node $NasTarget
    }
}

# --------------------------------------------- initiator tuning ----------

# The initiator's Parameters key, as a path under HKEY_LOCAL_MACHINE.
function Get-InitiatorKey {
    $class = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($InitiatorClass)
    if (-not $class) { throw "No HKLM\$InitiatorClass key" }
    $found = @()
    try {
        foreach ($name in $class.GetSubKeyNames()) {
            if ($name -notmatch '^\d{4}$') { continue }
            $sub = $null
            try { $sub = $class.OpenSubKey($name) } catch { continue }
            if (-not $sub) { continue }
            if ($sub.GetValue('DriverDesc') -eq 'Microsoft iSCSI Initiator') { $found += $name }
            $sub.Close()
        }
    } finally {
        $class.Close()
    }
    if ($found.Count -ne 1) { throw "Expected one Microsoft iSCSI Initiator class key, found $($found.Count)" }
    $path = "$InitiatorClass\$($found[0])\Parameters"
    $k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($path)
    if (-not $k) { throw "No HKLM\$path key" }
    $k.Close()
    return $path
}

function Get-InitiatorValues([string]$Key) {
    $k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($Key)
    try {
        $v = [ordered]@{}
        foreach ($n in $TuneNames) { $v[$n] = $k.GetValue($n, $null) }
        return $v
    } finally {
        $k.Close()
    }
}

# Sets each value as a DWORD, or deletes it where the new value is $null.
function Set-InitiatorValues([string]$Key, $Values) {
    $k = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($Key, $true)
    if (-not $k) { throw "Cannot open HKLM\$Key for writing" }
    try {
        foreach ($n in $TuneNames) {
            $v = $Values[$n]
            if ($null -eq $v) { $k.DeleteValue($n, $false) }
            else { $k.SetValue($n, [int]$v, [Microsoft.Win32.RegistryValueKind]::DWord) }
        }
    } finally {
        $k.Close()
    }
}

function Format-Values($Values) {
    return (@($TuneNames | ForEach-Object { '{0}={1}' -f $_, $Values[$_] }) -join ', ')
}

# Reloads the initiator driver so it reads its Parameters again: stops the
# MSiSCSI service, disables and enables the "Microsoft iSCSI Initiator"
# adapter, and starts the service. Refuses while any session is connected.
# Returns whether the adapter really went down (problem code 22, disabled).
function Restart-Initiator {
    $connected = @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.IsConnected })
    if ($connected.Count -gt 0) {
        throw "Refusing to restart the iSCSI initiator: $($connected.Count) session(s) are connected"
    }
    $dev = @(Get-PnpDevice -Class SCSIAdapter -PresentOnly -ErrorAction Stop |
        Where-Object { $_.FriendlyName -eq 'Microsoft iSCSI Initiator' })
    if ($dev.Count -ne 1) { throw "Expected one Microsoft iSCSI Initiator adapter, found $($dev.Count)" }
    $id = $dev[0].InstanceId
    $svc = Get-Service -Name MSiSCSI
    $dependents = @($svc.DependentServices | Where-Object { $_.Status -ne 'Stopped' })
    if ($dependents.Count -gt 0) {
        throw "Refusing to stop MSiSCSI: running dependent services $(($dependents | ForEach-Object Name) -join ', ')"
    }
    Write-Log "Restarting the iSCSI initiator (service MSiSCSI and adapter $id)"
    $wentDown = $false
    if ($svc.Status -ne 'Stopped') {
        $svc.Stop()
        $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(60))
    }
    try {
        Disable-PnpDevice -InstanceId $id -Confirm:$false
        $problem = (Get-PnpDeviceProperty -InstanceId $id -KeyName 'DEVPKEY_Device_ProblemCode').Data
        $wentDown = ($problem -eq 22)
        Write-Log "Adapter problem code after disabling: $problem (22 means disabled)"
    } finally {
        Enable-PnpDevice -InstanceId $id -Confirm:$false
        $svc.Refresh()
        if ($svc.Status -ne 'Running') {
            $svc.Start()
            $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(60))
        }
    }
    $status = (Get-PnpDevice -InstanceId $id).Status
    $problem = (Get-PnpDeviceProperty -InstanceId $id -KeyName 'DEVPKEY_Device_ProblemCode').Data
    Write-Log "Adapter status after the restart: $status, problem code $problem"
    if ($status -ne 'OK') {
        throw "The iSCSI initiator adapter is not OK after the restart ($status, problem $problem); a reboot may fix it"
    }
    return $wentDown
}

function Invoke-TuneExperiment {
    $key = Get-InitiatorKey
    $backupDir = Join-Path $env:USERPROFILE '.nasdisk'
    $backup = Join-Path $backupDir 'iscsi-initiator-original.json'
    $current = Get-InitiatorValues $key
    Add-Note ('initiator settings at start: ' + (Format-Values $current))
    if (Test-Path -LiteralPath $backup) {
        $saved = Get-Content -LiteralPath $backup -Raw | ConvertFrom-Json
        $orig = [ordered]@{}
        foreach ($n in $TuneNames) { $orig[$n] = $saved.$n }
        Add-Note "using the original settings an earlier run saved in ${backup}: $(Format-Values $orig)"
    } else {
        $orig = $current
        New-Item -ItemType Directory -Force -Path $backupDir | Out-Null
        $orig | ConvertTo-Json | Set-Content -LiteralPath $backup
    }
    Copy-Item -LiteralPath $backup -Destination (Join-Path $OutDir 'iscsi-initiator-original.json')
    $tuned = [ordered]@{
        FirstBurstLength         = $TuneFirstBurst
        MaxBurstLength           = $TuneMaxBurst
        MaxRecvDataSegmentLength = $TuneMaxRecvData
        MaxTransferLength        = $TuneMaxTransfer
    }
    $cfg = Split-LoopConfig $LoopConfig[0]
    $restarted = $false
    try {
        Set-InitiatorValues $key $tuned
        Add-Note ('initiator settings for the tuned runs: ' + (Format-Values (Get-InitiatorValues $key)))
        # If the initiator reads its settings at each login, no restart is
        # needed. MaxRecvDataSegmentLength is declared, not negotiated, so
        # the target sees exactly what the initiator uses.
        Invoke-LoopConfig -Name 'tuned-login' -Options $cfg.Options -LoginOnly
        $neg = Get-Negotiated 'tuned-login'
        if ($neg -and $neg.InitiatorMrdsl -eq $TuneMaxRecvData) {
            Add-Note 'the initiator took the tuned settings at login, without a restart'
        } else {
            Add-Note 'the initiator kept its old settings at login; restarting it'
            $restarted = $true
            if (-not (Restart-Initiator)) {
                Add-Note 'the initiator adapter did not stop; the tuned settings may need a reboot'
            }
        }
        Invoke-LoopConfig -Name 'tuned' -Options $cfg.Options
        $neg = Get-Negotiated 'tuned'
        if (-not $neg -or $neg.InitiatorMrdsl -ne $TuneMaxRecvData) {
            Add-Note 'WARNING: the tuned run did not get the tuned settings, so its numbers say nothing about them'
        }
    } finally {
        if ($KeepTuning) {
            Add-Note "keeping the tuned initiator settings (-KeepTuning); the originals are in $backup"
        } else {
            Set-InitiatorValues $key $orig
            if ($restarted) { $null = Restart-Initiator }
            Add-Note ('initiator settings restored: ' + (Format-Values (Get-InitiatorValues $key)))
            Remove-Item -LiteralPath $backup
        }
    }
}

# ------------------------------------------------------------------ main --

try {
    Write-Log "nasdisk loopback benchmark, results in $OutDir"
    Disable-QuickEdit
    Write-Log ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' '))
    Write-Log ('DiskSpd: ' + (Get-Item -LiteralPath $DiskSpd).VersionInfo.FileVersion)
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)
    foreach ($p in $RemovePortal) { Remove-Portal $p }
    if (-not $SkipLoopback) {
        $first = $true
        foreach ($entry in $LoopConfig) {
            $cfg = Split-LoopConfig $entry
            $probe = $first
            Invoke-Phase "loopback $($cfg.Name)" { Invoke-LoopConfig -Name $cfg.Name -Options $cfg.Options -FlushProbe:$probe }
            $first = $false
        }
    }
    if ($NasBench) { Invoke-Phase 'NAS benchmark' { Invoke-NasBench } }
    if ($NasFlushProbe) { Invoke-Phase 'NAS flush probe' { Invoke-NasFlushProbe } }
    # Last, because it restarts the initiator.
    if ($TuneInitiator) { Invoke-Phase 'initiator tuning' { Invoke-TuneExperiment } }
} catch {
    $failures.Add("main: $($_.Exception.Message)")
    Write-Log "FAILED: $($_.Exception.Message)"
} finally {
    $cols = 'Test', 'MiB/s', 'IOPS', 'AvgMs', 'P99Ms', 'CPU%', 'TgtCores', 'Exit'
    $text = ($results | Select-Object $cols | Format-Table -AutoSize | Out-String -Width 200)
    $testNotes = @($results | Where-Object { $_.Note } | ForEach-Object { '{0}: {1}' -f $_.Test, $_.Note })
    if ($testNotes.Count -gt 0) { $text += "`r`nTest notes:`r`n" + ($testNotes -join "`r`n") + "`r`n" }
    $text += "`r`nNotes:`r`n" + ($notes -join "`r`n") + "`r`n"
    try { $results | Export-Csv -NoTypeInformation -LiteralPath (Join-Path $OutDir 'results.csv') } catch { }
    if ($failures.Count -gt 0) { $text += "`r`nFailures:`r`n" + ($failures -join "`r`n") + "`r`n" }
    Set-Content -LiteralPath $summaryPath -Value $text
    Write-Host $text
}
if ($failures.Count -gt 0) { exit 1 }
