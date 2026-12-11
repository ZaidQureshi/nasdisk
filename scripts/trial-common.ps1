<#
.SYNOPSIS
    Helpers shared by the nasdisk trial scripts (trial-read-cache.ps1 and
    others). Dot-sourced; defines functions only.

.DESCRIPTION
    The functions use the calling script's settings and state: $OutDir,
    $Nasdisk, $DiskSpd, $ConfigDir, $ConfPath, $CachePath, $Name, $CacheSize,
    the NAS and loopback settings ($Nas*, $Loop*, $VirtualBytes, $Zvol,
    $NasSsh), the $results, $notes and $failures lists, and $script:Io,
    $script:LogSize, $script:TrialName, $script:AllowAnyPid, $script:Serve,
    $script:Drive and $script:StatsSeen; the write-back helpers also use
    $script:Copies (a list), $script:WbLog and $script:WbSeen.
#>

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

# Task Manager's Performance tab holds every disk it graphs open, and
# Windows then refuses to log out of the loopback disk ("a device on that
# session is currently being used"; Kernel-PnP event 225 names
# Taskmgr.exe). Asks for it to be closed and waits.
function Wait-TaskManagerClosed([int]$TimeoutSec = 600) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $told = $false
    while (@(Get-Process -Name Taskmgr -ErrorAction SilentlyContinue).Count -gt 0) {
        if (-not $told) {
            Write-Log ('Task Manager is open. Please close it: it holds every disk open, so Windows would refuse to ' +
                'log out of the nasdisk drive. Waiting for it to close...')
            $told = $true
        }
        if ((Get-Date) -gt $deadline) { throw 'Task Manager is still open; close it and run this again' }
        Start-Sleep -Seconds 2
    }
    if ($told) { Add-Note 'Waited for Task Manager to be closed' }
}

# The program that Windows says kept a device from being removed since
# $Since (Kernel-PnP event 225), such as "Taskmgr.exe (process 5768)", or
# $null.
function Get-RemovalVeto([datetime]$Since) {
    $e = @(Get-WinEvent -FilterHashtable @{ LogName = 'System'; ProviderName = 'Microsoft-Windows-Kernel-PnP'; Id = 225;
            StartTime = $Since } -MaxEvents 1 -ErrorAction SilentlyContinue)
    if ($e.Count -eq 0) { return $null }
    $m = [regex]::Match([string]$e[0].Message, 'application (.+?) with process id (\d+)')
    if ($m.Success) { return '{0} (process {1})' -f (Split-Path -Leaf $m.Groups[1].Value), $m.Groups[2].Value }
    return ([string]$e[0].Message -split "`r?`n")[0]
}

# Logs the initiator out of the loopback target. The disk is taken offline
# first, which dismounts its volume and ends every handle on it; if Windows
# still says the disk is in use, the logout is retried for up to a minute,
# and the program Windows names is reported (Task Manager: wait for it to
# be closed).
function Disconnect-Loop {
    $s = @(Get-ConnectedSession $LoopIqn)
    if ($s.Count -gt 0) {
        Wait-TaskManagerClosed
        if ($script:Drive) { try { Write-VolumeCache -DriveLetter $script:Drive } catch { } }
        $loopDisk = Get-Disk -iSCSISession $s[0] -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($loopDisk -and -not $loopDisk.IsOffline -and ([string]$loopDisk.FriendlyName) -like 'NASDISK*') {
            Set-Disk -Number $loopDisk.Number -IsOffline $true
        }
    }
    $started = Get-Date
    $deadline = $started.AddSeconds(60)
    $tries = 0
    $veto = $null
    while (@(Get-ConnectedSession $LoopIqn).Count -gt 0) {
        $tries++
        try {
            Disconnect-IscsiTarget -NodeAddress $LoopIqn -Confirm:$false | Out-Null
        } catch {
            $msg = $_.Exception.Message
            if ($tries -eq 1) { Write-Log "Logout failed: $msg; retrying for up to a minute" }
            if (-not $veto) {
                $veto = Get-RemovalVeto $started
                if ($veto) {
                    Add-Note "Logout refused: Windows says $veto has the nasdisk drive open"
                    if ($veto -match '^Taskmgr') {
                        Wait-TaskManagerClosed
                        $deadline = (Get-Date).AddSeconds(60)
                    }
                }
            }
            if ((Get-Date) -gt $deadline) {
                $who = if ($veto) { " ($veto has it open)" } else { '' }
                throw "Could not log out of $LoopIqn after $tries tries$who`: $msg"
            }
            Start-Sleep -Seconds 3
        }
    }
    if ($tries -gt 1) { Add-Note "Logout of $LoopIqn took $tries tries" }
    $script:Drive = $null
    Remove-Portal $LoopPortal $LoopPort
}

# A session to our loopback target left over from an earlier run (after a
# failed logout, say) would reconnect to the new serve and bring back a disk
# of the old volume. Logs such sessions out, or stops before anything is
# changed if one stays. A session that is not connected can refuse the
# logout ("The parameter is incorrect") and still go away once its portal
# is removed, so what counts is whether one is left afterwards.
function Clear-StaleLoopSession {
    # Wrapped in @() where used: a script block's empty result is $null.
    $find = { Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $LoopIqn } }
    $stale = @(& $find)
    foreach ($s in $stale) {
        Add-Note "Logging out a leftover session to $LoopIqn (connected: $($s.IsConnected))"
        $d = Get-Disk -iSCSISession $s -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($d -and -not $d.IsOffline -and ([string]$d.FriendlyName) -like 'NASDISK*') {
            Set-Disk -Number $d.Number -IsOffline $true
        }
        try {
            Disconnect-IscsiTarget -SessionIdentifier $s.SessionIdentifier -Confirm:$false | Out-Null
        } catch {
            Write-Log "Logout of the leftover session failed ($($_.Exception.Message)); checking whether it is gone"
        }
    }
    Remove-Portal $LoopPortal $LoopPort
    if ($stale.Count -eq 0) { return }
    for ($i = 0; $i -lt 10 -and @(& $find).Count -gt 0; $i++) { Start-Sleep -Seconds 1 }
    if (@(& $find).Count -gt 0) {
        try { Disconnect-IscsiTarget -NodeAddress $LoopIqn -Confirm:$false | Out-Null } catch { }
    }
    $left = @(& $find)
    if ($left.Count -gt 0) {
        throw ("A leftover session to $LoopIqn could not be logged out (connected: $($left[0].IsConnected)). " +
            'Log it out in iSCSI Initiator (Targets, Disconnect) or restart Windows, then run this again.')
    }
    Add-Note "No session to $LoopIqn is left"
}

# -------------------------------------------------------------- serve --

# The configuration for the next serve. $script:Io is 'handles' or
# 'overlapped'; $script:LogSize, if set, gives the cache a write log
# (write-back) when cache-create makes it.
function Write-Config {
    $lines = @(
        "# nasdisk trial, written by $($script:TrialName) on $(Get-Date -Format s)",
        "nas_serial = $NasSerial",
        "cache_path = $CachePath",
        "cache_size = $CacheSize",
        "name = $Name",
        "chap_user = $LoopUser",
        "chap_secret_file = $LoopChapFile",
        "io = $($script:Io)",
        'stats_interval = 1'
    )
    if ($script:LogSize) { $lines += "log_size = $($script:LogSize)" }
    if ($script:AllowAnyPid) { $lines += 'allowed_pids = any' }
    New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
    Set-Content -LiteralPath $ConfPath -Value $lines -Encoding ASCII
    Copy-Item -LiteralPath $ConfPath -Destination (Join-Path $OutDir "$Name-$($script:Io).conf") -Force
}

function Start-Serve([string]$Tag) {
    if (Get-NetTCPConnection -LocalAddress $LoopPortal -LocalPort $LoopPort -State Listen -ErrorAction SilentlyContinue) {
        throw "Something already listens on ${LoopPortal}:$LoopPort (a RAM disk target or another serve?); stop it first"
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
    foreach ($l in @(Select-String -LiteralPath $log -Pattern 'NAS volume|cache:|I/O to|volume |warm start|cold start|write-back|write-through|serving')) {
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
    $pattern = 'connection from|refusing|WARN|ERROR|totals:|closed|not yet on the NAS'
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

# ZFS frees trimmed blocks over its next transaction groups, so the zvol's
# size lags a TRIM by seconds: reads it every 5 s until it stops changing
# (at most 40 s).
function Wait-ZvolSettled {
    $last = $null
    for ($i = 0; $i -lt 8; $i++) {
        Start-Sleep -Seconds 5
        $z = Get-ZvolBytes
        if ($null -eq $z -or ($null -ne $last -and $z -eq $last)) { return $z }
        $last = $z
    }
    return $last
}

# Reads every file under $Dir with nasdisk read-tree, unbuffered (from the
# drive, not Windows' file cache), $Threads files at a time, and records the
# rate. Unlike the hash checks, it shows what parallel readers such as a
# game loading its files get from the drive.
function Invoke-ReadTree([string]$Label, [string]$Dir, [int]$Threads) {
    $r = Invoke-Nasdisk @('read-tree', '--unbuffered', '--threads', "$Threads", $Dir) -AllowFailure
    $line = @($r.Output | Where-Object { $_ -match '^read-tree ' } | Select-Object -Last 1)
    if ($r.ExitCode -ne 0 -or $line.Count -eq 0) {
        $failures.Add("${Label}: read-tree failed (exit $($r.ExitCode))")
        return
    }
    $m = [regex]::Match($line[0], '([\d.]+) MiB/s, ([\d.]+) files/s; per file p50 ([\d.]+) ms, p99 ([\d.]+) ms')
    if ($m.Success) {
        $note = '{0} threads, {1} files/s, per file p50 {2} ms, p99 {3} ms' -f $Threads, $m.Groups[2].Value,
            $m.Groups[3].Value, $m.Groups[4].Value
        Add-Result $Label ([double]$m.Groups[1].Value) $null $null $null $note
    } else {
        Add-Result $Label $null $null $null $null $line[0]
    }
    Add-Note ('{0}: {1}' -f $Label, ($line[0] -replace '^read-tree ', ''))
    Get-NewStats $Label
}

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
# records how long that took and how fast writeback went while busy. Gives
# up at once if serve exits or stops using the NAS volume (fenced).
function Wait-WrittenBack([string]$Label, [int]$TimeoutSec = 1200) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $start = Get-LogUsedMiB
    while ($true) {
        if ($script:Serve) {
            if ($script:Serve.Process.HasExited) {
                throw "${Label}: serve exited (code $($script:Serve.Process.ExitCode)) while writeback had not caught up"
            }
            $fenced = @(Select-String -LiteralPath $script:Serve.Log -Pattern 'no longer used \(fenced\)' | Select-Object -First 1)
            if ($fenced.Count -gt 0) { throw "${Label}: serve stopped using the NAS volume: $($fenced[0].Line.Trim())" }
        }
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
    # For callers that check the rate.
    $script:LastWbRate = $wb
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
# $Since, into $File (events.txt): how the initiator saw the kill (connection lost,
# reconnected), programs that kept the drive from being removed, retrim
# results and any disk or NTFS errors. Each kind gets a line in the notes.
function Write-SystemEvents([datetime]$Since, [string]$File = 'events.txt') {
    $pattern = '^(iScsiPrt|MSiSCSI|disk|Ntfs|Microsoft-Windows-Ntfs|volmgr|partmgr|storport|Microsoft-Windows-StorPort|' +
        'Microsoft-Windows-Kernel-PnP|Microsoft-Windows-Defrag|Defrag)$'
    $ev = @(Get-WinEvent -FilterHashtable @{ LogName = 'System', 'Application'; StartTime = $Since } -ErrorAction SilentlyContinue |
        Where-Object { $_.ProviderName -match $pattern } | Sort-Object TimeCreated)
    $first = { param($e) if ($e.Message) { ($e.Message -split "`r?`n")[0] } else { '(no message text)' } }
    $lines = foreach ($e in $ev) {
        '{0:HH:mm:ss.fff}  {1} {2} ({3}): {4}' -f $e.TimeCreated, $e.ProviderName, $e.Id, $e.LevelDisplayName, (& $first $e)
    }
    Set-Content -LiteralPath (Join-Path $OutDir $File) -Value ($lines -join "`r`n")
    foreach ($g in @($ev | Group-Object ProviderName, Id)) {
        $e = $g.Group[0]
        Add-Note ('System log: {0} event {1} x{2} ({3}, first at {4:HH:mm:ss}): {5}' -f $e.ProviderName, $e.Id, $g.Count,
            $e.LevelDisplayName, $e.TimeCreated, (& $first $e))
    }
    if ($ev.Count -eq 0) { Add-Note 'System log: no storage or iSCSI events during the trial' }
}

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
