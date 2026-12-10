<#
.SYNOPSIS
    Phase 0 spike: measures the nasdisk loopback iSCSI path and the raw NAS
    LUN with DiskSpd, through the Windows inbox iSCSI initiator.

.DESCRIPTION
    Must run elevated (the iSCSI and Storage cmdlets need it).

    Loopback mode expects `nasdisk spike-target` to be listening on
    127.0.0.1:3260 already. It logs in to the spike target, finds its disk
    by serial number, runs read and write tests on the raw disk, and logs
    out. The spike target is a RAM disk, so the write tests lose nothing.

    Nas mode logs in to the NAS target with one-way CHAP (secret read from
    a file and never printed), finds the disk through its iSCSI session,
    runs the tests on the first few GiB, then checks that TRIM frees space
    on the NAS: it formats the disk (NTFS format trims the whole volume) and
    compares the zvol's space use over SSH before and after. Finally it
    clears the disk and logs out. EVERYTHING ON THE NAS LUN IS DESTROYED.

    Disk selection is defensive. A disk is only used when it belongs to the
    iSCSI session this script opened, is on the iSCSI bus, is not a boot or
    system disk, and has the expected size (and serial number, where known).
    Otherwise the script stops before any write.

.EXAMPLE
    .\spike-bench.ps1 -Mode Loopback -LoopSizeBytes 8GB

.EXAMPLE
    .\spike-bench.ps1 -Mode Nas -NasPortal 192.0.2.10 -NasTarget iqn.2005-10.org.freenas.ctl:nasdisk-spike `
        -NasUser beast -NasSizeBytes 100GB -NasZvol pool/nasdisk/spike -SshTarget admin@192.0.2.10
#>
[CmdletBinding()]
param(
    [ValidateSet('Loopback', 'Nas', 'All')]
    [string]$Mode = 'Loopback',

    [string]$DiskSpd = "$env:USERPROFILE\Documents\claude\nasdisk-spike\diskspd\amd64\diskspd.exe",
    [string]$OutDir = "$env:USERPROFILE\Documents\claude\nasdisk-spike\results\$(Get-Date -Format 'yyyyMMdd-HHmmss')",
    [int]$Seconds = 10,
    [int]$WarmupSeconds = 2,

    # Loopback (nasdisk spike-target)
    [string]$LoopTarget = 'iqn.2026-12.local.nasdisk:spike',
    [string]$LoopSerial = 'NASDISKSPIKE0001',
    [long]$LoopSizeBytes = 8GB,

    # NAS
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
    [switch]$SkipTrimTest
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
if (-not (Test-Path -LiteralPath $DiskSpd)) { throw "DiskSpd not found at $DiskSpd" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$summaryPath = Join-Path $OutDir 'summary.txt'
$results = New-Object System.Collections.Generic.List[object]

function Write-Log([string]$msg) {
    $line = '{0}  {1}' -f (Get-Date -Format 'HH:mm:ss'), $msg
    Write-Host $line
    Add-Content -LiteralPath (Join-Path $OutDir 'log.txt') -Value $line
}

# ---------------------------------------------------------------- iSCSI --

function Connect-SpikeTarget {
    param([string]$Portal, [int]$Port, [string]$Node, [string]$User, [string]$Secret)
    $chap = @{}
    if ($User) {
        $chap = @{ AuthenticationType = 'ONEWAYCHAP'; ChapUsername = $User; ChapSecret = $Secret }
    }
    # Start from a clean slate if an earlier run left the portal behind.
    Disconnect-SpikeTarget -Portal $Portal -Port $Port -Node $Node
    # Discovery. Try without CHAP first (TrueNAS does not require it for
    # discovery by default), then with it.
    try {
        New-IscsiTargetPortal -TargetPortalAddress $Portal -TargetPortalPortNumber $Port | Out-Null
    } catch {
        if (-not $User) { throw }
        Write-Log "Discovery without CHAP failed ($($_.Exception.Message)); retrying with CHAP"
        New-IscsiTargetPortal -TargetPortalAddress $Portal -TargetPortalPortNumber $Port @chap | Out-Null
    }
    $target = Get-IscsiTarget | Where-Object { $_.NodeAddress -eq $Node }
    if (-not $target) { throw "Target $Node was not discovered at ${Portal}:$Port" }
    if (-not $target.IsConnected) {
        Connect-IscsiTarget -NodeAddress $Node -TargetPortalAddress $Portal -TargetPortalPortNumber $Port `
            -IsPersistent $false @chap | Out-Null
    }
    $session = Get-IscsiSession | Where-Object { $_.TargetNodeAddress -eq $Node -and $_.IsConnected } |
        Select-Object -First 1
    if (-not $session) { throw "No connected session to $Node" }
    return $session
}

function Disconnect-SpikeTarget {
    param([string]$Portal, [int]$Port, [string]$Node)
    try {
        Get-IscsiSession | Where-Object { $_.TargetNodeAddress -eq $Node } | ForEach-Object {
            Disconnect-IscsiTarget -SessionIdentifier $_.SessionIdentifier -Confirm:$false | Out-Null
        }
    } catch { Write-Log "Logout from ${Node}: $($_.Exception.Message)" }
    try {
        Get-IscsiTargetPortal | Where-Object { $_.TargetPortalAddress -eq $Portal -and $_.TargetPortalPortNumber -eq $Port } |
            ForEach-Object { Remove-IscsiTargetPortal -TargetPortalAddress $Portal -TargetPortalPortNumber $Port -Confirm:$false }
    } catch { Write-Log "Removing portal ${Portal}: $($_.Exception.Message)" }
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
    if ($disk.IsReadOnly) { Set-Disk -Number $disk.Number -IsReadOnly $false }
    return $disk
}

# -------------------------------------------------------------- DiskSpd --

function Invoke-DiskSpd {
    param([string]$Name, [int]$DiskNumber, [string[]]$SpdArgs, [int]$Duration = 0)
    if ($Duration -le 0) { $Duration = $Seconds }
    $out = Join-Path $OutDir "$Name.txt"
    $allArgs = @("-d$Duration", "-W$WarmupSeconds", '-L') + $SpdArgs + @("#$DiskNumber")
    Write-Log ("{0}: diskspd {1}" -f $Name, ($allArgs -join ' '))
    $TimeoutSeconds = $Duration + $WarmupSeconds + 120
    $p = Start-Process -FilePath $DiskSpd -ArgumentList $allArgs -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError "$out.err"
    if (-not $p.WaitForExit($TimeoutSeconds * 1000)) {
        $p.Kill()
        throw "$Name timed out after $TimeoutSeconds s"
    }
    $text = Get-Content -LiteralPath $out -Raw
    # The "total:" row of the "Total IO" table: bytes | I/Os | MiB/s | I/O per s | AvgLat | LatStdDev
    $m = [regex]::Match($text, 'Total IO[\s\S]*?total:\s*([\d]+)\s*\|\s*([\d]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)')
    $p99 = [regex]::Match($text, '99th \|[^\r\n]*\|\s*([\d.]+)\s*[\r\n]')
    $row = [pscustomobject]@{
        Test    = $Name
        'MiB/s' = if ($m.Success) { [double]$m.Groups[3].Value } else { $null }
        IOPS    = if ($m.Success) { [double]$m.Groups[4].Value } else { $null }
        'AvgMs' = if ($m.Success) { [double]$m.Groups[5].Value } else { $null }
        'P99Ms' = if ($p99.Success) { [double]$p99.Groups[1].Value } else { $null }
        Exit    = $p.ExitCode
    }
    $results.Add($row)
    Write-Log ('{0}: {1} MiB/s, {2} IOPS, avg {3} ms, p99 {4} ms, exit {5}' -f $row.Test, $row.'MiB/s', $row.IOPS,
        $row.AvgMs, $row.P99Ms, $row.Exit)
}

# ----------------------------------------------------------------- NAS ---

function Get-ZvolUsed {
    if (-not ($SshTarget -and $NasZvol)) { return $null }
    $v = & ssh -o BatchMode=yes -o ConnectTimeout=10 $SshTarget "zfs get -Hp -o value used $NasZvol" 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $v) { return $null }
    return [long]($v | Select-Object -First 1)
}

function Test-Trim {
    param([int]$DiskNumber)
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
        Exit = "used $before -> $after bytes" })
    Clear-Disk -Number $DiskNumber -RemoveData -RemoveOEM -Confirm:$false
}

# ---------------------------------------------------------------- runs ---

function Invoke-Loopback {
    $listening = Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort 3260 -State Listen -ErrorAction SilentlyContinue
    if (-not $listening) { throw 'Nothing listens on 127.0.0.1:3260; start "nasdisk spike-target" first' }
    try {
        $s = Connect-SpikeTarget -Portal '127.0.0.1' -Port 3260 -Node $LoopTarget
        $d = Get-SessionDisk -Session $s -SizeBytes $LoopSizeBytes -Serial $LoopSerial
        $n = $d.Number
        $f = "-f$LoopSizeBytes"
        Invoke-DiskSpd 'loop-seq-write-1M-qd8'   $n @('-b1M', '-o8', '-t1', '-si', '-w100', '-Su', '-Z1M', $f)
        Invoke-DiskSpd 'loop-seq-read-1M-qd8'    $n @('-b1M', '-o8', '-t1', '-si', '-w0', '-Su', $f)
        Invoke-DiskSpd 'loop-seq-write-1M-qd32'  $n @('-b1M', '-o8', '-t4', '-si', '-w100', '-Su', '-Z1M', $f)
        Invoke-DiskSpd 'loop-seq-read-1M-qd32'   $n @('-b1M', '-o8', '-t4', '-si', '-w0', '-Su', $f)
        Invoke-DiskSpd 'loop-rand-read-4K-qd1'   $n @('-b4K', '-o1', '-t1', '-r', '-w0', '-Su', $f)
        Invoke-DiskSpd 'loop-rand-read-4K-qd32'  $n @('-b4K', '-o32', '-t1', '-r', '-w0', '-Su', $f)
        Invoke-DiskSpd 'loop-rand-write-4K-qd32' $n @('-b4K', '-o32', '-t1', '-r', '-w100', '-Su', '-Z1M', $f)
        Invoke-DiskSpd 'loop-rand-read-4K-qd128' $n @('-b4K', '-o32', '-t4', '-r', '-w0', '-Su', $f)
    } finally {
        Disconnect-SpikeTarget -Portal '127.0.0.1' -Port 3260 -Node $LoopTarget
    }
}

function Invoke-Nas {
    foreach ($p in 'NasPortal', 'NasTarget', 'NasUser', 'NasSizeBytes') {
        if (-not (Get-Variable -Name $p -ValueOnly)) { throw "-$p is required for the NAS tests" }
    }
    if (-not (Test-Path -LiteralPath $ChapFile)) { throw "CHAP secret file not found: $ChapFile" }
    $secret = (Get-Content -LiteralPath $ChapFile -Raw).Trim()
    try {
        $s = Connect-SpikeTarget -Portal $NasPortal -Port $NasPort -Node $NasTarget -User $NasUser -Secret $secret
        $secret = $null
        $d = Get-SessionDisk -Session $s -SizeBytes $NasSizeBytes -Serial $NasSerial
        $n = $d.Number
        $f = "-f$NasTestBytes"
        # Fill the test region with incompressible data first, so the reads
        # that follow read real blocks (unwritten zvol blocks read as holes).
        $fillSeconds = [int][math]::Ceiling($NasTestBytes / 150MB) + 5
        Invoke-DiskSpd 'nas-seq-write-1M-qd8' $n @('-b1M', '-o8', '-t1', '-si', '-w100', '-Su', '-Z1M', $f) -Duration $fillSeconds
        Invoke-DiskSpd 'nas-seq-read-1M-qd8'          $n @('-b1M', '-o8', '-t1', '-si', '-w0', '-Su', $f)
        Invoke-DiskSpd 'nas-rand-read-4K-qd1'         $n @('-b4K', '-o1', '-t1', '-r', '-w0', '-Su', $f)
        Invoke-DiskSpd 'nas-rand-read-4K-qd32'        $n @('-b4K', '-o32', '-t1', '-r', '-w0', '-Su', $f)
        Invoke-DiskSpd 'nas-rand-write-4K-qd32'       $n @('-b4K', '-o32', '-t1', '-r', '-w100', '-Su', '-Z1M', $f)
        Invoke-DiskSpd 'nas-rand-write-4K-qd1-fua'    $n @('-b4K', '-o1', '-t1', '-r', '-w100', '-Sh', '-Z1M', $f)
        Invoke-DiskSpd 'nas-seq-write-1M-qd8-fua'     $n @('-b1M', '-o8', '-t1', '-si', '-w100', '-Sh', '-Z1M', $f)
        if (-not $SkipTrimTest) { Test-Trim -DiskNumber $n }
    } finally {
        $secret = $null
        Disconnect-SpikeTarget -Portal $NasPortal -Port $NasPort -Node $NasTarget
    }
}

$failed = $null
try {
    Write-Log "nasdisk spike benchmark, mode $Mode, results in $OutDir"
    Write-Log ("DiskSpd: " + (Get-Item -LiteralPath $DiskSpd).VersionInfo.FileVersion)
    if ($Mode -in 'Loopback', 'All') { Invoke-Loopback }
    if ($Mode -in 'Nas', 'All') { Invoke-Nas }
} catch {
    $failed = $_
    Write-Log "FAILED: $($_.Exception.Message)"
} finally {
    $results | Format-Table -AutoSize | Out-String -Width 200 | Set-Content -LiteralPath $summaryPath
    Get-Content -LiteralPath $summaryPath | Write-Host
}
if ($failed) { exit 1 }
