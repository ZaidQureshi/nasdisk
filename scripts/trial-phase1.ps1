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
       then checks the SHA-256 of every file three times: after logging
       out and in again (cold SSD cache), after a clean restart of serve
       (warm cache), each pass timed.
    5. Runs DiskSpd on a test file on the volume, unbuffered: first reads
       (from the NAS), repeated reads (from the SSD), random 4 KiB reads,
       and writes (which go through to the NAS).
    6. With serve stopped, times random reads of the cache file itself
       (DiskSpd and nasdisk bench-read; reads only), to tell the SSD's
       speed apart from the rest of the stack.
    7. Restarts serve with io = overlapped (step 3 to 5 use io = handles):
       checks every file again, copies the test folder a second time and
       checks the copy after logging out and in, and repeats the DiskSpd
       reads.
    8. Deletes the second copy and the DiskSpd file, retrims the volume,
       and checks that the zvol on the NAS shrank (over SSH, if beast's key
       works), then logs out and stops serve (unless -KeepRunning). The
       volume's data stays on the NAS.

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

# ------------------------------------------------------------- helpers --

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

function Add-Result([string]$Test, $MiBs, $Iops, $AvgMs, $P99Ms, [string]$Note) {
    $results.Add([pscustomobject]@{ Test = $Test; 'MiB/s' = $MiBs; IOPS = $Iops; AvgMs = $AvgMs; P99Ms = $P99Ms; Note = $Note })
}

# Runs a console program and returns its output lines (stderr included) and
# exit code. Windows PowerShell turns redirected stderr into errors, which
# 'Stop' would make fatal, so the preference is relaxed around the call.
function Invoke-Native([string]$Exe, [string[]]$ArgList) {
    $eap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = -1
    try {
        $out = @(& $Exe @ArgList 2>&1 | ForEach-Object { "$_" })
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $eap
    }
    return [pscustomobject]@{ Output = $out; ExitCode = $code }
}

# Runs nasdisk; logs its output; throws if it fails.
function Invoke-Nasdisk([string[]]$ArgList, [switch]$AllowFailure) {
    Write-Log ('nasdisk ' + ($ArgList -join ' '))
    $r = Invoke-Native $Nasdisk $ArgList
    foreach ($l in $r.Output) { Write-Log "  $l" }
    if ($r.ExitCode -ne 0 -and -not $AllowFailure) { throw "nasdisk $($ArgList[0]) failed (exit $($r.ExitCode))" }
    return $r
}

# Keeps a click in the console window from pausing the script.
function Disable-QuickEdit {
    try {
        Add-Type -Namespace NasdiskTrial -Name ConsoleMode -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern IntPtr GetStdHandle(int nStdHandle);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GetConsoleMode(IntPtr h, out uint mode);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleMode(IntPtr h, uint mode);
'@
        $h = [NasdiskTrial.ConsoleMode]::GetStdHandle(-10)
        [uint32]$mode = 0
        if ([NasdiskTrial.ConsoleMode]::GetConsoleMode($h, [ref]$mode)) {
            $null = [NasdiskTrial.ConsoleMode]::SetConsoleMode($h, [uint32](($mode -band 0xFFBF) -bor 0x80))
        }
    } catch {
        Write-Log "Could not turn QuickEdit off: $($_.Exception.Message)"
    }
}

function Format-GiB([long]$b) { return '{0:N1} GiB' -f ($b / 1GB) }

# Reads a file that another process still has open for writing, such as
# serve's log ([IO.File]::ReadAllText would fail with a sharing violation).
function Read-SharedText([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return '' }
    $fs = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
    try {
        return (New-Object IO.StreamReader($fs)).ReadToEnd()
    } finally {
        $fs.Dispose()
    }
}

# Parses sizes the way nasdisk does: 512, 64K, 48G, 2T (powers of 2).
function ConvertFrom-Size([string]$Size) {
    $m = [regex]::Match($Size.Trim(), '^(\d+)\s*([KMGT]?)(i?B)?$', 'IgnoreCase')
    if (-not $m.Success) { throw "Bad size '$Size'" }
    $mult = @{ '' = 1L; 'K' = 1KB; 'M' = 1MB; 'G' = 1GB; 'T' = 1TB }[$m.Groups[2].Value.ToUpper()]
    return [long]$m.Groups[1].Value * $mult
}

# ---------------------------------------------------------------- iSCSI --

function Remove-Portal([string]$Address, [int]$Port) {
    $p = @(Get-IscsiTargetPortal -ErrorAction SilentlyContinue |
        Where-Object { $_.TargetPortalAddress -eq $Address -and [int]$_.TargetPortalPortNumber -eq $Port })
    if ($p.Count -gt 0) {
        $p | Remove-IscsiTargetPortal -Confirm:$false | Out-Null
        Write-Log "Removed discovery portal ${Address}:$Port"
    }
}

# Callers wrap this in @(): PowerShell turns an empty array returned from a
# function into $null, and .Count on $null fails under strict mode.
function Get-ConnectedSession([string]$Node) {
    return @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $Node -and $_.IsConnected })
}

# Returns the session's disk after checking what it is. Never changes it.
function Get-CheckedDisk($Session, [long]$SizeBytes, [string]$Serial, [string]$Vendor) {
    $disk = $null
    for ($i = 0; $i -lt 60 -and -not $disk; $i++) {
        $disk = Get-Disk -iSCSISession $Session -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not $disk) { Start-Sleep -Milliseconds 500 }
    }
    if (-not $disk) { throw 'The iSCSI session has no disk' }
    $desc = 'disk {0}: "{1}", serial "{2}", {3} bytes, bus {4}, offline {5}, boot {6}, system {7}, style {8}' -f $disk.Number,
        $disk.FriendlyName, $disk.SerialNumber, $disk.Size, $disk.BusType, $disk.IsOffline, $disk.IsBoot, $disk.IsSystem,
        $disk.PartitionStyle
    Write-Log "Found $desc"
    if ($disk.BusType -ne 'iSCSI') { throw "Refusing: not an iSCSI disk ($desc)" }
    if ($disk.IsBoot -or $disk.IsSystem -or $disk.Number -eq 0) { throw "Refusing: boot or system disk ($desc)" }
    if ($disk.Size -ne $SizeBytes) { throw "Refusing: expected $SizeBytes bytes ($desc)" }
    if (([string]$disk.SerialNumber).Trim() -ne $Serial) { throw "Refusing: expected serial $Serial ($desc)" }
    if ($Vendor -and ([string]$disk.FriendlyName) -notlike "$Vendor*") { throw "Refusing: expected a $Vendor disk ($desc)" }
    return $disk
}

function Connect-Nas {
    $session = @(Get-ConnectedSession $NasTarget)
    if ($session.Count -eq 0) {
        Write-Log "Logging in to the NAS LUN $NasTarget at ${NasPortal}:$NasPort"
        if (-not (Test-Path -LiteralPath $NasChapFile)) { throw "NAS CHAP secret file not found: $NasChapFile" }
        $chap = @{ AuthenticationType = 'ONEWAYCHAP'; ChapUsername = $NasUser; ChapSecret = (Get-Content -LiteralPath $NasChapFile -Raw).Trim() }
        $portal = @(Get-IscsiTargetPortal -ErrorAction SilentlyContinue | Where-Object { $_.TargetPortalAddress -eq $NasPortal })
        if ($portal.Count -eq 0) {
            try {
                New-IscsiTargetPortal -TargetPortalAddress $NasPortal -TargetPortalPortNumber $NasPort | Out-Null
            } catch {
                Write-Log "Discovery without CHAP failed ($($_.Exception.Message)); retrying with CHAP"
                New-IscsiTargetPortal -TargetPortalAddress $NasPortal -TargetPortalPortNumber $NasPort @chap | Out-Null
            }
        } else {
            try { $portal | Update-IscsiTargetPortal | Out-Null } catch { Write-Log "Portal refresh: $($_.Exception.Message)" }
        }
        Connect-IscsiTarget -NodeAddress $NasTarget -TargetPortalAddress $NasPortal -TargetPortalPortNumber $NasPort `
            -IsPersistent $false @chap | Out-Null
        $session = @(Get-ConnectedSession $NasTarget)
        if ($session.Count -eq 0) { throw "No session to $NasTarget after login" }
    } else {
        Write-Log "Already logged in to the NAS LUN $NasTarget"
    }
    return Get-CheckedDisk -Session $session[0] -SizeBytes $NasSizeBytes -Serial $NasSerial -Vendor ''
}

# Logs the initiator in to our loopback target and returns its disk,
# online and writable.
function Connect-Loop {
    $secret = (Get-Content -LiteralPath $LoopChapFile -Raw).Trim()
    Remove-Portal $LoopPortal $LoopPort
    New-IscsiTargetPortal -TargetPortalAddress $LoopPortal -TargetPortalPortNumber $LoopPort | Out-Null
    $t = @(Get-IscsiTarget | Where-Object { $_.NodeAddress -eq $LoopIqn })
    if ($t.Count -eq 0) { throw "Target $LoopIqn was not discovered at ${LoopPortal}:$LoopPort" }
    Connect-IscsiTarget -NodeAddress $LoopIqn -TargetPortalAddress $LoopPortal -TargetPortalPortNumber $LoopPort `
        -AuthenticationType ONEWAYCHAP -ChapUsername $LoopUser -ChapSecret $secret -IsPersistent $false | Out-Null
    $session = @(Get-ConnectedSession $LoopIqn)
    if ($session.Count -eq 0) { throw "No session to $LoopIqn after login" }
    $disk = Get-CheckedDisk -Session $session[0] -SizeBytes $VirtualBytes -Serial $script:Serve.Serial -Vendor 'NASDISK'
    if ($disk.IsOffline) { Set-Disk -Number $disk.Number -IsOffline $false }
    if ($disk.IsReadOnly) { Set-Disk -Number $disk.Number -IsReadOnly $false }
    return Get-Disk -Number $disk.Number
}

# Logs the initiator out of the loopback target. If Windows refuses because
# the volume is in use, the disk is taken offline (which dismounts it) and
# the logout retried.
function Disconnect-Loop {
    for ($i = 0; $i -lt 6; $i++) {
        $s = @(Get-ConnectedSession $LoopIqn)
        if ($s.Count -eq 0) { break }
        if ($script:Drive) { try { Write-VolumeCache -DriveLetter $script:Drive } catch { } }
        try {
            Disconnect-IscsiTarget -NodeAddress $LoopIqn -Confirm:$false | Out-Null
        } catch {
            Write-Log "Logout failed: $($_.Exception.Message)"
            if ($i -ge 2) {
                $loopDisk = Get-Disk -iSCSISession $s[0] -ErrorAction SilentlyContinue | Select-Object -First 1
                if ($loopDisk -and -not $loopDisk.IsOffline -and ([string]$loopDisk.FriendlyName) -like 'NASDISK*') {
                    Write-Log "Taking disk $($loopDisk.Number) offline to dismount its volume"
                    Set-Disk -Number $loopDisk.Number -IsOffline $true
                }
            }
            Start-Sleep -Seconds 2
        }
    }
    if (@(Get-ConnectedSession $LoopIqn).Count -gt 0) { throw "Could not log out of $LoopIqn" }
    Remove-Portal $LoopPortal $LoopPort
}

# -------------------------------------------------------------- serve --

$script:Io = 'handles'
function Write-Config {
    $lines = @(
        "# nasdisk Phase 1 trial, written by trial-phase1.ps1 on $(Get-Date -Format s)",
        "nas_serial = $NasSerial",
        "cache_path = $CachePath",
        "cache_size = $CacheSize",
        "name = $Name",
        "chap_user = $LoopUser",
        "chap_secret_file = $LoopChapFile",
        "io = $($script:Io)",
        'stats_interval = 1'
    )
    if ($script:AllowAnyPid) { $lines += 'allowed_pids = any' }
    New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
    Set-Content -LiteralPath $ConfPath -Value $lines -Encoding ASCII
    Copy-Item -LiteralPath $ConfPath -Destination (Join-Path $OutDir "$Name-$($script:Io).conf") -Force
}

function Start-Serve([string]$Tag) {
    if (Get-NetTCPConnection -LocalAddress $LoopPortal -LocalPort $LoopPort -State Listen -ErrorAction SilentlyContinue) {
        throw "Something already listens on ${LoopPortal}:$LoopPort (a spike target or another serve?); stop it first"
    }
    $log = Join-Path $OutDir "serve-$Tag.log"
    Write-Log "Starting nasdisk serve ($Tag), log $log"
    $script:StatsSeen = 0
    $p = Start-Process -FilePath $Nasdisk -ArgumentList @('serve', '-c', $ConfPath) -WindowStyle Hidden -PassThru `
        -RedirectStandardError $log -RedirectStandardOutput "$log.out"
    $null = $p.Handle # keeps ExitCode readable after the process ends
    # Known at once, so that a failure from here on still stops it.
    $script:Serve = [pscustomobject]@{ Tag = $Tag; Process = $p; Log = $log; Serial = $null }
    try {
        $deadline = (Get-Date).AddSeconds(120)
        $serial = $null
        while (-not $serial) {
            Start-Sleep -Milliseconds 250
            $text = Read-SharedText $log
            $m = [regex]::Match($text, 'serving \S+ \(serial (NASDISK[0-9A-F]+)\)')
            if ($m.Success) { $serial = $m.Groups[1].Value; break }
            if ($p.HasExited) { throw "serve exited with code $($p.ExitCode):`r`n$text" }
            if ((Get-Date) -gt $deadline) { throw "serve did not start within 120 s:`r`n$text" }
        }
    } catch {
        if (-not $p.HasExited) {
            Write-Log 'Killing serve, which did not start (the next start will be cold)'
            Stop-Process -Id $p.Id -Force
            $null = $p.WaitForExit(15000)
        }
        $script:Serve = $null
        throw
    }
    $script:Serve.Serial = $serial
    foreach ($l in @(Select-String -LiteralPath $log -Pattern 'NAS volume|cache:|I/O to|volume |warm start|cold start|serving')) {
        Add-Note ('serve {0}: {1}' -f $Tag, ($l.Line -replace '^\s*[\d.]+\s+\w+\s+', ''))
    }
}

function Stop-Serve {
    $s = $script:Serve
    if (-not $s) { return }
    $script:Serve = $null
    if (-not $s.Process.HasExited) {
        $null = Invoke-Nasdisk @('stop', '-c', $ConfPath) -AllowFailure
        if (-not $s.Process.WaitForExit(90000)) {
            Write-Log 'serve did not stop within 90 s; killing it (the next start will be cold)'
            Stop-Process -Id $s.Process.Id -Force
        }
    }
    Write-Log "serve ($($s.Tag)) exited with code $($s.Process.ExitCode)"
    if ($s.Process.ExitCode -ne 0) { $failures.Add("serve $($s.Tag) exited with code $($s.Process.ExitCode)") }
    $pattern = 'connection from|refusing|WARN|ERROR|totals:|closed'
    foreach ($l in @(Select-String -LiteralPath $s.Log -Pattern $pattern)) {
        Add-Note ('serve {0}: {1}' -f $s.Tag, ($l.Line -replace '^\s*[\d.]+\s+', ''))
    }
}

# Starts serve and logs in. If the initiator's connections are refused by
# the connection-owner check, turns the check off and tries again.
function Start-Disk([string]$Tag) {
    Start-Serve $Tag
    try {
        return Connect-Loop
    } catch {
        $err = $_.Exception.Message
        $refused = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'refusing the connection')
        if ($refused.Count -eq 0 -or $script:AllowAnyPid) { throw }
        Add-Note "The connection-owner check refused the initiator ($err): $($refused[0].Line.Trim())"
        Add-Note 'Turning the check off (allowed_pids = any) and trying again'
        try { Disconnect-Loop } catch { }
        Stop-Serve
        $script:AllowAnyPid = $true
        Write-Config
        Start-Serve "$Tag-anypid"
        return Connect-Loop
    }
}

function Stop-Disk {
    try { Disconnect-Loop } catch { $failures.Add("logout: $($_.Exception.Message)"); Write-Log "Logout: $($_.Exception.Message)" }
    Stop-Serve
}

# Creates the GPT layout and NTFS volume on a new disk; returns the drive
# letter of its volume.
function Mount-TrialVolume($Disk) {
    $n = $Disk.Number
    if ($Disk.PartitionStyle -eq 'RAW') {
        Write-Log "Disk $n is new: GPT, one NTFS volume with 16 KiB clusters"
        Initialize-Disk -Number $n -PartitionStyle GPT
        # Format before assigning a letter, so Explorer does not offer to
        # format a raw volume.
        $p = New-Partition -DiskNumber $n -UseMaximumSize
        Format-Volume -Partition $p -FileSystem NTFS -AllocationUnitSize 16384 -NewFileSystemLabel 'nasdisk-trial' `
            -Confirm:$false | Out-Null
        $p | Add-PartitionAccessPath -AssignDriveLetter
    }
    for ($i = 0; $i -lt 60; $i++) {
        $part = @(Get-Partition -DiskNumber $n | Where-Object { $_.Type -eq 'Basic' })
        if ($part.Count -ne 1) { throw "Disk $n has $($part.Count) data partitions; expected 1" }
        $letter = [string]$part[0].DriveLetter
        if ($letter -match '^[A-Z]$') {
            $vol = Get-Volume -DriveLetter $letter
            Write-Log ('Volume {0}: "{1}", {2}, {3} free, {4}' -f $letter, $vol.FileSystemLabel, $vol.FileSystem,
                (Format-GiB $vol.SizeRemaining), $vol.HealthStatus)
            if ($vol.FileSystem -ne 'NTFS') { throw "Volume $letter is $($vol.FileSystem), not NTFS" }
            $script:Drive = $letter
            return $letter
        }
        if ($i -eq 10) { $part[0] | Add-PartitionAccessPath -AssignDriveLetter }
        Start-Sleep -Milliseconds 500
    }
    throw "The volume on disk $n got no drive letter"
}

# ---------------------------------------------------------- data tests --

function Find-SteamGame {
    $apps = Join-Path ${env:ProgramFiles(x86)} 'Steam\steamapps'
    $best = $null
    foreach ($acf in @(Get-ChildItem -LiteralPath $apps -Filter 'appmanifest_*.acf' -ErrorAction SilentlyContinue)) {
        $t = Read-SharedText $acf.FullName
        $dir = [regex]::Match($t, '"installdir"\s+"([^"]+)"')
        $size = [regex]::Match($t, '"SizeOnDisk"\s+"(\d+)"')
        if (-not $dir.Success -or -not $size.Success) { continue }
        $bytes = [long]$size.Groups[1].Value
        $path = Join-Path $apps ('common\' + $dir.Groups[1].Value)
        if ($bytes -ge 1GB -and $bytes -le $MaxSourceBytes -and (Test-Path -LiteralPath $path)) {
            if (-not $best -or $bytes -gt $best.Bytes) { $best = [pscustomobject]@{ Path = $path; Bytes = $bytes } }
        }
    }
    if (-not $best) { throw "No Steam game between 1 GiB and $(Format-GiB $MaxSourceBytes) found; pass -SourceDir" }
    return $best.Path
}

# SHA-256 of every file under $Root, keyed by relative path, with the time
# the pass took.
function Get-TreeHashes([string]$Root) {
    $sha = New-Object System.Security.Cryptography.SHA256Cng
    $map = @{}
    [long]$bytes = 0
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $files = @(Get-ChildItem -LiteralPath $Root -Recurse -File -Force)
    foreach ($f in $files) {
        $rel = $f.FullName.Substring($Root.Length).TrimStart('\')
        $fs = New-Object IO.FileStream($f.FullName, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite,
            1MB, [IO.FileOptions]::SequentialScan)
        try { $map[$rel] = [BitConverter]::ToString($sha.ComputeHash($fs)) } finally { $fs.Dispose() }
        $bytes += $f.Length
    }
    $sw.Stop()
    $sha.Dispose()
    return [pscustomobject]@{ Map = $map; Files = $files.Count; Bytes = $bytes; Seconds = $sw.Elapsed.TotalSeconds }
}

function Compare-Hashes($Expected, $Actual, [string]$Label) {
    $missing = 0
    $bad = 0
    foreach ($k in $Expected.Map.Keys) {
        if (-not $Actual.Map.ContainsKey($k)) {
            $missing++
            if ($missing -le 5) { Write-Log "MISSING: $k" }
        } elseif ($Actual.Map[$k] -ne $Expected.Map[$k]) {
            $bad++
            if ($bad -le 5) { Write-Log "DIFFERS: $k" }
        }
    }
    $mibs = [math]::Round($Actual.Bytes / 1MB / [math]::Max($Actual.Seconds, 0.001), 0)
    $note = '{0} files, {1}, {2} differ, {3} missing' -f $Actual.Files, (Format-GiB $Actual.Bytes), $bad, $missing
    Add-Note ('{0}: {1} in {2:N1} s ({3} MiB/s)' -f $Label, $note, $Actual.Seconds, $mibs)
    Add-Result $Label $mibs $null $null $null $note
    if ($bad + $missing -gt 0) { $failures.Add("${Label}: $bad files differ, $missing missing") }
}

# The serve log's statistics lines since the last call.
$script:StatsSeen = 0
function Get-NewStats([string]$Label) {
    if (-not $script:Serve) { return }
    $lines = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'last \d+ s:')
    for ($i = $script:StatsSeen; $i -lt $lines.Count; $i++) {
        Write-Log ("  serve: " + ($lines[$i].Line -replace '^\s*[\d.]+\s+\w+\s+', ''))
    }
    $script:StatsSeen = $lines.Count
}

# serve's per-second statistics lines logged between two times (callers
# wrap this in @()).
function Get-StatsDuring([datetime]$From, [datetime]$To) {
    if (-not $script:Serve) { return @() }
    $base = $script:Serve.Process.StartTime
    $lo = ($From - $base).TotalSeconds
    $hi = ($To - $base).TotalSeconds
    $found = New-Object System.Collections.Generic.List[string]
    foreach ($l in @(Select-String -LiteralPath $script:Serve.Log -Pattern 'last \d+ s:')) {
        $m = [regex]::Match($l.Line, '^\s*([\d.]+)\s')
        if (-not $m.Success) { continue }
        $t = [double]::Parse($m.Groups[1].Value, [Globalization.CultureInfo]::InvariantCulture)
        if ($t -gt $lo -and $t -le $hi) { $found.Add(($l.Line -replace '^\s*[\d.]+\s+\w+\s+', '')) }
    }
    return $found.ToArray()
}

function Invoke-DiskSpdFile([string]$Name, [string]$File, [string[]]$SpdArgs, [int]$Duration, [int]$Warmup = 0) {
    $safe = $Name -replace '[^\w.-]+', '_'
    $out = Join-Path $OutDir "diskspd-$safe.txt"
    $allArgs = @("-d$Duration", "-W$Warmup", '-L', '-Sh') + $SpdArgs + @($File)
    Write-Log ('{0}: diskspd {1}' -f $Name, ($allArgs -join ' '))
    $started = Get-Date
    $p = Start-Process -FilePath $DiskSpd -ArgumentList $allArgs -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError "$out.err"
    $null = $p.Handle
    if (-not $p.WaitForExit(($Duration + $Warmup + 600) * 1000)) { $p.Kill(); throw "$Name timed out" }
    $p.WaitForExit()
    $ended = Get-Date
    # The serve lines of the measured part: after the warm-up, and whole
    # seconds only (a line covers the second before it).
    $steady = @(Get-StatsDuring $started.AddSeconds($Warmup + 1.2) $ended.AddSeconds(-0.2))
    if ($steady.Count -gt 0) {
        Add-Note ('serve during {0} ({1} lines; the middle one): {2}' -f $Name, $steady.Count, $steady[[int][math]::Floor($steady.Count / 2)])
    }
    $text = Read-SharedText $out
    $m = [regex]::Match($text, 'Total IO[\s\S]*?total:\s*([\d]+)\s*\|\s*([\d]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)')
    $p99 = [regex]::Match($text, '99th \|[^\r\n]*\|\s*([\d.]+)\s*[\r\n]')
    if (-not $m.Success -or $p.ExitCode -ne 0) { throw "$Name failed (exit $($p.ExitCode)); see $out" }
    $row = @{ MiBs = [double]$m.Groups[3].Value; Iops = [double]$m.Groups[4].Value; Avg = [double]$m.Groups[5].Value }
    $p99v = if ($p99.Success) { [double]$p99.Groups[1].Value } else { $null }
    Add-Result $Name $row.MiBs $row.Iops $row.Avg $p99v ''
    Write-Log ('{0}: {1} MiB/s, {2} IOPS, avg {3} ms, p99 {4} ms' -f $Name, $row.MiBs, $row.Iops, $row.Avg, $p99v)
    Get-NewStats $Name
}

# The zvol's referenced bytes on the NAS, over SSH; $null if that fails.
function Get-ZvolBytes {
    try {
        $r = Invoke-Native 'ssh.exe' @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', $NasSsh,
            "/usr/sbin/zfs get -Hp -o value referenced $Zvol")
        $last = @($r.Output | Where-Object { $_ -match '^\s*\d+\s*$' } | Select-Object -Last 1)
        if ($r.ExitCode -eq 0 -and $last.Count -eq 1) { return [long]$last[0].Trim() }
        Write-Log "zfs get over SSH failed (exit $($r.ExitCode)): $($r.Output -join ' ')"
    } catch {
        Write-Log "zfs get over SSH failed: $($_.Exception.Message)"
    }
    return $null
}

function Format-Zvol($b) { if ($null -eq $b) { return 'unknown' } else { return Format-GiB $b } }

# Read-only facts about this PC that bear on the SSD's speed.
function Write-Environment {
    try {
        $bl = Get-BitLockerVolume -MountPoint 'C:' -ErrorAction Stop
        Add-Note ('C: BitLocker: {0}, protection {1}, method {2}' -f $bl.VolumeStatus, $bl.ProtectionStatus, $bl.EncryptionMethod)
    } catch { Add-Note "C: BitLocker: unknown ($($_.Exception.Message))" }
    try {
        foreach ($pd in @(Get-PhysicalDisk | Sort-Object DeviceId)) {
            Write-Log ('Physical disk {0}: {1}, {2}, {3}' -f $pd.DeviceId, $pd.FriendlyName, $pd.BusType, $pd.MediaType)
        }
    } catch { Write-Log "Get-PhysicalDisk: $($_.Exception.Message)" }
    $r = Invoke-Native 'powercfg.exe' @('/getactivescheme')
    Write-Log ('Power plan: ' + ($r.Output -join ' '))
    $r = Invoke-Native 'fltmc.exe' @('instances', '-v', 'C:')
    Write-Log 'File system filters on C: (fltmc instances -v C:):'
    foreach ($l in $r.Output) { if ($l -match '\S') { Write-Log "  $l" } }
}

# With serve stopped: random reads of the cache file itself, the way serve
# reads it. Reads only.
function Invoke-CacheReadBench {
    foreach ($spec in @(@('-t8', '-o1'), @('-t4', '-o8'), @('-t1', '-o1'))) {
        Invoke-DiskSpdFile ('cache file 4K random reads ' + ($spec -join ' ')) $CachePath (@('-f2G', '-r', '-b4K', '-w0') + $spec) 10 2
    }
    foreach ($benchArgs in @(@('--threads', '8'), @('--threads', '1', '--seconds', '5'), @('--threads', '32', '--mode', 'overlapped'))) {
        $r = Invoke-Nasdisk (@('bench-read', $CachePath) + $benchArgs) -AllowFailure
        foreach ($l in @($r.Output | Where-Object { $_ -match 'IOPS|FAILED' })) {
            Add-Note ('bench-read {0}: {1}' -f ($benchArgs -join ' '), $l.Trim())
        }
    }
}

# ----------------------------------------------------------------- main --

try {
    Write-Log "nasdisk Phase 1 trial, results in $OutDir"
    Disable-QuickEdit
    Write-Log ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' '))
    $repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $Nasdisk))
    try { Add-Note ('nasdisk commit: ' + ((Invoke-Native 'git.exe' @('-C', $repo, 'log', '-1', '--format=%h %s')).Output -join ' ')) } catch { }
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)
    Write-Environment

    # 1. The NAS LUN.
    $nasLun = Connect-Nas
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
        $zAfter = Get-ZvolBytes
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
    Compare-Hashes $src (Get-TreeHashes $dest2) 'read 4 (second copy, io = overlapped)'
    Get-NewStats 'read 4'

    # 8. TRIM: free 15 GiB on the volume and see the zvol shrink.
    $zBefore = Get-ZvolBytes
    $trimsBefore = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'NAS trim of').Count
    Remove-Item -LiteralPath $testFile -Force
    Remove-Item -LiteralPath "${D}:\data2" -Recurse -Force
    Write-VolumeCache -DriveLetter $D
    try { Optimize-Volume -DriveLetter $D -ReTrim -ErrorAction Stop } catch { Add-Note "Optimize-Volume -ReTrim: $($_.Exception.Message)" }
    # ZFS frees the blocks over the next transaction groups.
    $zAfter = $null
    for ($i = 0; $i -lt 8; $i++) {
        Start-Sleep -Seconds 5
        $z = Get-ZvolBytes
        if ($null -eq $z -or ($null -ne $zAfter -and $z -eq $zAfter)) { $zAfter = $z; break }
        $zAfter = $z
    }
    $trimErrors = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'NAS trim of').Count - $trimsBefore
    Add-Note ('TRIM: deleted the second copy and the DiskSpd file and retrimmed; zvol {0} referenced {1} -> {2}; new NAS trim warnings: {3}' -f
        $Zvol, (Format-Zvol $zBefore), (Format-Zvol $zAfter), $trimErrors)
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
