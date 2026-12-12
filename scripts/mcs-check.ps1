<#
.SYNOPSIS
    Checks whether the Windows iSCSI initiator adds connections to a session
    (MC/S) when nasdisk allows them, and compares reads over one connection,
    added connections, and two sessions.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1.

    It works only with its own RAM disk targets: `nasdisk ram-target` on
    127.0.0.1 ports -Port and -Port + 1 (never 3260), named
    iqn.2026-12.local.nasdisk:mcs-check1 and :mcs-check2. It refuses to
    start when something listens on those ports, logs in only to those
    names, and checks each disk (iSCSI bus, not boot or system, size and
    serial number) before DiskSpd reads it. Every test only reads. Logins
    are not persistent; at the end the script logs out of its sessions,
    removes its two discovery portals and stops the targets it started.

    1. One connection: target 1 allows -MaxConnections connections per
       session. The script logs in with Connect-IscsiTarget (Windows'
       defaults; target 1's log shows the MaxConnections Windows offers)
       and runs the tests.
    2. Added connections: `iscsicli AddConnection` on that session. If no
       connection was added, the script logs in again with
       `iscsicli LoginTarget`, asking for -MaxConnections connections, and
       tries again, up to -MaxConnections connections. With more than one
       connection, it runs the tests again.
    3. Two sessions: target 2 on -Port + 1; one connection to each, the
       tests on both disks at once (as many reads in flight on each disk).

    -FollowUp replaces steps 1 to 3: one session to target 1 that grows to
    each connection count in -Steps (default 1, 2, 4) with
    `iscsicli AddConnection`, and at each count, tests with one and with
    four reading threads, 64 KiB reads and single reads. It shows whether
    the slower small reads over several connections come from the thread
    that issues them.

    The targets log each connection's TCP counters every 2 seconds, so
    their logs show how the initiator spread the reads over connections.

    Results go to -OutDir: summary.txt (written last), log.txt, the
    targets' logs, the iscsicli output and the DiskSpd output.

.EXAMPLE
    .\mcs-check.ps1 -Nasdisk .\target\release\nasdisk.exe -DiskSpd C:\Tools\DiskSpd\amd64\diskspd.exe
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Nasdisk,
    [Parameter(Mandatory = $true)][string]$DiskSpd,
    [string]$OutDir = "$PSScriptRoot\..\target\trials\mcs-$(Get-Date -Format 'yyyyMMdd-HHmmss')",
    [int]$Port = 3262,
    [ValidateRange(2, 16)][int]$MaxConnections = 4,
    [long]$SizeBytes = 2GB,
    [int]$Seconds = 10,
    [int]$WarmupSeconds = 2,
    [switch]$FollowUp,
    [int[]]$Steps = @(1, 2, 4)
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
if ($Port -le 3260 -or $Port -ge 65535) { throw '-Port must be above 3260 (3260 is the drive the computer uses)' }
if ($FollowUp -and (@($Steps | Where-Object { $_ -lt 1 -or $_ -gt $MaxConnections }).Count -gt 0)) {
    throw "-Steps must be connection counts from 1 to -MaxConnections ($MaxConnections)"
}
foreach ($f in @($Nasdisk, $DiskSpd)) {
    if (-not (Test-Path -LiteralPath $f)) { throw "Not found: $f" }
}
$Nasdisk = (Resolve-Path -LiteralPath $Nasdisk).Path
$DiskSpd = (Resolve-Path -LiteralPath $DiskSpd).Path
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path
$summaryPath = Join-Path $OutDir 'summary.txt'
$results = New-Object System.Collections.Generic.List[object]
$notes = New-Object System.Collections.Generic.List[string]
$failures = New-Object System.Collections.Generic.List[string]
$started = New-Object System.Collections.Generic.List[object]

$Portal = '127.0.0.1'
$Targets = @(
    [pscustomobject]@{ Name = 'target1'; Port = $Port; Iqn = 'iqn.2026-12.local.nasdisk:mcs-check1'; Serial = 'NASDISKMCS0001' }
    [pscustomobject]@{ Name = 'target2'; Port = $Port + 1; Iqn = 'iqn.2026-12.local.nasdisk:mcs-check2'; Serial = 'NASDISKMCS0002' }
)
# Reads in flight are per disk.
$OneDiskTests = @(
    [pscustomobject]@{ Name = '1M sequential, 8 in flight'; Args = @('-b1M', '-s', '-o8', '-t1', '-w0') }
    [pscustomobject]@{ Name = '1M sequential, 16 in flight'; Args = @('-b1M', '-s', '-o16', '-t1', '-w0') }
    [pscustomobject]@{ Name = '4K random, 32 in flight'; Args = @('-b4K', '-r', '-o32', '-t1', '-w0') }
    [pscustomobject]@{ Name = '4K random, 64 in flight'; Args = @('-b4K', '-r', '-o64', '-t1', '-w0') }
)
# -FollowUp: one and four reading threads (-t4 with -o8 keeps 32 in flight).
$FollowUpTests = @(
    [pscustomobject]@{ Name = '4K random, 1 in flight'; Args = @('-b4K', '-r', '-o1', '-t1', '-w0') }
    [pscustomobject]@{ Name = '4K random, 32 in flight, 1 thread'; Args = @('-b4K', '-r', '-o32', '-t1', '-w0') }
    [pscustomobject]@{ Name = '4K random, 32 in flight, 4 threads'; Args = @('-b4K', '-r', '-o8', '-t4', '-w0') }
    [pscustomobject]@{ Name = '64K random, 32 in flight, 1 thread'; Args = @('-b64K', '-r', '-o32', '-t1', '-w0') }
    [pscustomobject]@{ Name = '64K random, 32 in flight, 4 threads'; Args = @('-b64K', '-r', '-o8', '-t4', '-w0') }
    [pscustomobject]@{ Name = '1M sequential, 16 in flight'; Args = @('-b1M', '-s', '-o16', '-t1', '-w0') }
)
$TwoDiskTests = @(
    [pscustomobject]@{ Name = '1M sequential, 8 in flight on each (16)'; Args = @('-b1M', '-s', '-o8', '-t1', '-w0') }
    [pscustomobject]@{ Name = '4K random, 32 in flight on each (64)'; Args = @('-b4K', '-r', '-o32', '-t1', '-w0') }
)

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

# Runs iscsicli, saves its output, and returns it.
function Invoke-Iscsicli([string]$Label, [string[]]$ArgList) {
    Write-Log ('{0}: iscsicli {1}' -f $Label, ($ArgList -join ' '))
    $r = Invoke-Native 'iscsicli.exe' $ArgList
    $text = ($r.Output | Where-Object { $_ -and $_.Trim() }) -join "`r`n"
    Add-Content -LiteralPath (Join-Path $OutDir 'iscsicli.txt') -Value ("=== {0}: iscsicli {1} (exit {2})`r`n{3}`r`n" -f $Label, ($ArgList -join ' '), $r.ExitCode, $text)
    $last = @($r.Output | Where-Object { $_ -and $_.Trim() } | Select-Object -Last 1)
    Add-Note ('{0}: exit {1}, "{2}"' -f $Label, $r.ExitCode, ($(if ($last.Count) { $last[0].Trim() } else { '' })))
    return $r
}

# Keeps a click in the console window from pausing the script (QuickEdit
# selection blocks console output, and with it the script).
function Disable-QuickEdit {
    try {
        Add-Type -Namespace NasdiskMcs -Name ConsoleMode -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern IntPtr GetStdHandle(int nStdHandle);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GetConsoleMode(IntPtr h, out uint mode);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleMode(IntPtr h, uint mode);
'@
        $h = [NasdiskMcs.ConsoleMode]::GetStdHandle(-10)
        [uint32]$mode = 0
        if ([NasdiskMcs.ConsoleMode]::GetConsoleMode($h, [ref]$mode)) {
            $new = [uint32](($mode -band 0xFFBF) -bor 0x80)
            if ([NasdiskMcs.ConsoleMode]::SetConsoleMode($h, $new)) { Write-Log 'QuickEdit is off for this window' }
        }
    } catch {
        Write-Log "Could not turn QuickEdit off: $($_.Exception.Message)"
    }
}

# The other iSCSI sessions (the computer's own drives), to show they were
# left alone.
function Get-OtherSessions {
    $mine = @($Targets | ForEach-Object { $_.Iqn })
    $s = @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $mine -notcontains $_.TargetNodeAddress })
    if ($s.Count -eq 0) { return 'none' }
    return (($s | ForEach-Object { '{0} connected {1}' -f $_.TargetNodeAddress, $_.IsConnected }) -join '; ')
}

# ---------------------------------------------------------------- iSCSI --

function Get-MySessions($T) {
    return @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $T.Iqn -and $_.IsConnected })
}

function Remove-MyPortal($T) {
    try {
        $p = @(Get-IscsiTargetPortal -ErrorAction SilentlyContinue |
            Where-Object { $_.TargetPortalAddress -eq $Portal -and [int]$_.TargetPortalPortNumber -eq $T.Port })
        if ($p.Count -gt 0) {
            # Piping the portal object avoids the "Type mismatch" that
            # -TargetPortalPortNumber gives.
            $p | Remove-IscsiTargetPortal -Confirm:$false | Out-Null
            Write-Log "Removed discovery portal ${Portal}:$($T.Port)"
        }
    } catch {
        Write-Log "Removing portal ${Portal}:$($T.Port): $($_.Exception.Message)"
    }
}

# Logs out of every session to the target; with -RemovePortal, also forgets
# its discovery portal.
function Disconnect-My($T, [switch]$RemovePortal) {
    if (@(Get-MySessions $T).Count -gt 0) {
        try {
            Disconnect-IscsiTarget -NodeAddress $T.Iqn -Confirm:$false | Out-Null
        } catch {
            Write-Log "Logout from $($T.Iqn): $($_.Exception.Message)"
        }
    }
    foreach ($s in (Get-MySessions $T)) {
        Write-Log "Logging out of $($s.SessionIdentifier) with iscsicli"
        $null = Invoke-Native 'iscsicli.exe' @('LogoutTarget', $s.SessionIdentifier)
    }
    $left = @(Get-MySessions $T)
    if ($left.Count -gt 0) { Add-Note "WARNING: $($left.Count) session(s) to $($T.Iqn) are still connected" }
    if ($RemovePortal) { Remove-MyPortal $T }
}

function Add-MyPortal($T) {
    $known = @(Get-IscsiTargetPortal -ErrorAction SilentlyContinue |
        Where-Object { $_.TargetPortalAddress -eq $Portal -and [int]$_.TargetPortalPortNumber -eq $T.Port })
    if ($known.Count -eq 0) {
        New-IscsiTargetPortal -TargetPortalAddress $Portal -TargetPortalPortNumber $T.Port | Out-Null
    }
    $found = @(Get-IscsiTarget | Where-Object { $_.NodeAddress -eq $T.Iqn })
    if ($found.Count -eq 0) { throw "$($T.Iqn) was not discovered at ${Portal}:$($T.Port)" }
}

# Logs in with Windows' defaults.
function Connect-Default($T) {
    Add-MyPortal $T
    Connect-IscsiTarget -NodeAddress $T.Iqn -TargetPortalAddress $Portal -TargetPortalPortNumber $T.Port `
        -IsPersistent $false | Out-Null
    return Get-OneSession $T
}

# Logs in asking for $Max connections per session.
function Connect-WithMax($T, [int]$Max) {
    Add-MyPortal $T
    $null = Invoke-Iscsicli "LoginTarget asking for $Max connections" @('LoginTarget', $T.Iqn, 'T', $Portal, "$($T.Port)",
        '*', '*', '*', '*', '*', '*', "$Max", '*', '*', '*', '*', '*', '*', '0')
    return Get-OneSession $T
}

function Get-OneSession($T) {
    for ($i = 0; $i -lt 20; $i++) {
        $s = @(Get-MySessions $T)
        if ($s.Count -gt 0) { return $s[0] }
        Start-Sleep -Milliseconds 500
    }
    throw "No connected session to $($T.Iqn)"
}

function Get-ConnectionCount($Session) {
    $now = @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.SessionIdentifier -eq $Session.SessionIdentifier })
    if ($now.Count -gt 0 -and $now[0].PSObject.Properties['NumberOfConnections']) { return [int]$now[0].NumberOfConnections }
    return @($Session | Get-IscsiConnection -ErrorAction SilentlyContinue).Count
}

# What the initiator's WMI provider reports about the session's connections
# (best effort: bytes and PDUs per connection).
function Save-SessionStatistics([string]$Label) {
    try {
        $stats = @(Get-CimInstance -Namespace root\wmi -ClassName MSiSCSI_SessionStatistics -ErrorAction Stop)
        $text = ($stats | Format-List * | Out-String -Width 200)
        foreach ($s in $stats) {
            if ($s.PSObject.Properties['ConnectionsStatistics'] -and $s.ConnectionsStatistics) {
                $text += ($s.ConnectionsStatistics | Format-List * | Out-String -Width 200)
            }
        }
    } catch {
        $text = "MSiSCSI_SessionStatistics: $($_.Exception.Message)"
    }
    Add-Content -LiteralPath (Join-Path $OutDir 'session-statistics.txt') -Value "=== $Label`r`n$text"
}

function Get-SessionDisk($Session, $T) {
    $disk = $null
    for ($i = 0; $i -lt 30 -and -not $disk; $i++) {
        $disk = Get-Disk -iSCSISession $Session -ErrorAction SilentlyContinue | Select-Object -First 1
        if (-not $disk) { Start-Sleep -Milliseconds 500 }
    }
    if (-not $disk) { throw "The session to $($T.Iqn) has no disk" }
    $desc = 'disk {0}: {1}, serial "{2}", {3} bytes, bus {4}, boot {5}, system {6}' -f $disk.Number,
        $disk.FriendlyName, $disk.SerialNumber, $disk.Size, $disk.BusType, $disk.IsBoot, $disk.IsSystem
    Write-Log "$($T.Name) is $desc"
    if ($disk.BusType -ne 'iSCSI') { throw "Refusing: not an iSCSI disk ($desc)" }
    if ($disk.IsBoot -or $disk.IsSystem -or $disk.Number -eq 0) { throw "Refusing: boot or system disk ($desc)" }
    if ($disk.Size -ne $SizeBytes) { throw "Refusing: expected $SizeBytes bytes ($desc)" }
    if (([string]$disk.SerialNumber).Trim() -ne $T.Serial) { throw "Refusing: expected serial $($T.Serial) ($desc)" }
    if ($disk.IsOffline) { Set-Disk -Number $disk.Number -IsOffline $false }
    return $disk
}

# ------------------------------------------------------- RAM disk target

function Start-Target($T, [string[]]$Extra) {
    if (Get-NetTCPConnection -LocalPort $T.Port -State Listen -ErrorAction SilentlyContinue) {
        throw "Something already listens on port $($T.Port); not starting $($T.Name)"
    }
    $log = Join-Path $OutDir "$($T.Name)-$($started.Count + 1).log"
    $argList = @('ram-target', '--listen', "${Portal}:$($T.Port)", '--iqn', $T.Iqn, '--serial', $T.Serial,
        '--size', "$SizeBytes", '--prefault', '--stats', '2') + $Extra
    Write-Log ('{0}: nasdisk {1}' -f $T.Name, ($argList -join ' '))
    $p = Start-Process -FilePath $Nasdisk -ArgumentList $argList -NoNewWindow -PassThru `
        -RedirectStandardError $log -RedirectStandardOutput "$log.out"
    $null = $p.Handle # keeps ExitCode readable after the process ends
    $run = [pscustomobject]@{ T = $T; Process = $p; Log = $log }
    $started.Add($run)
    $deadline = (Get-Date).AddSeconds(120)
    while (-not (Get-NetTCPConnection -LocalAddress $Portal -LocalPort $T.Port -State Listen -ErrorAction SilentlyContinue)) {
        if ($p.HasExited) { throw "$($T.Name) exited with code $($p.ExitCode); see $log" }
        if ((Get-Date) -gt $deadline) { throw "$($T.Name) did not listen within 120 s; see $log" }
        Start-Sleep -Milliseconds 250
    }
    return $run
}

function Stop-Target($Run) {
    if (-not $Run.Process.HasExited) {
        Start-Sleep -Seconds 1
        Stop-Process -Id $Run.Process.Id -Force
        $null = $Run.Process.WaitForExit(15000)
    }
    if (Test-Path -LiteralPath $Run.Log) {
        $pattern = 'MaxConnections|adds connection|joins session|may have|session from|refused|refusing|WARN|ERROR'
        foreach ($m in @(Select-String -LiteralPath $Run.Log -Pattern $pattern)) {
            Add-Note ('{0}: {1}' -f $Run.T.Name, $m.Line.Trim())
        }
    }
}

# -------------------------------------------------------------- DiskSpd --

function Invoke-DiskSpd([string]$Config, $Test, [int[]]$Disks, [int]$Connections) {
    $safe = ('{0} {1}' -f $Config, $Test.Name) -replace '[^\w.-]+', '_'
    $out = Join-Path $OutDir "diskspd-$safe.txt"
    $allArgs = @("-d$Seconds", "-W$WarmupSeconds", '-L', '-Sh') + $Test.Args + @($Disks | ForEach-Object { "#$_" })
    Write-Log ('{0}, {1}: diskspd {2}' -f $Config, $Test.Name, ($allArgs -join ' '))
    $timeout = $Seconds + $WarmupSeconds + 120
    $p = Start-Process -FilePath $DiskSpd -ArgumentList $allArgs -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError "$out.err"
    $null = $p.Handle
    if (-not $p.WaitForExit($timeout * 1000)) {
        $p.Kill()
        throw "DiskSpd did not finish within $timeout s"
    }
    $p.WaitForExit()
    $text = [IO.File]::ReadAllText($out)
    $m = [regex]::Match($text, 'Total IO[\s\S]*?total:\s*([\d]+)\s*\|\s*([\d]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)')
    $p99 = [regex]::Match($text, '(?m)^\s*99th \|[^\r\n]*\|\s*([\d.]+)\s*$')
    # The "avg." row of DiskSpd's CPU table: all cores, kernel time included.
    $cpu = [regex]::Match($text, 'avg\.\|\s*([\d.]+)%')
    if ($p.ExitCode -ne 0 -or -not $m.Success) { throw "DiskSpd failed (exit $($p.ExitCode)); see $out" }
    $row = [pscustomobject]@{
        Config      = $Config
        Test        = $Test.Name
        Connections = $Connections
        'MiB/s'     = [double]$m.Groups[3].Value
        IOPS        = [double]$m.Groups[4].Value
        AvgMs       = [double]$m.Groups[5].Value
        P99Ms       = if ($p99.Success) { [double]$p99.Groups[1].Value } else { $null }
        'CPU%'      = if ($cpu.Success) { [double]$cpu.Groups[1].Value } else { $null }
    }
    $results.Add($row)
    Write-Log ('{0}, {1}: {2} MiB/s, {3} IOPS, avg {4} ms, p99 {5} ms, CPU {6}%' -f $Config, $Test.Name, $row.'MiB/s',
        $row.IOPS, $row.AvgMs, $row.P99Ms, $row.'CPU%')
}

function Invoke-Suite([string]$Config, $Tests, [int[]]$Disks, [int]$Connections) {
    foreach ($t in $Tests) {
        try {
            Invoke-DiskSpd $Config $t $Disks $Connections
        } catch {
            $failures.Add("$Config, $($t.Name): $($_.Exception.Message)")
            Write-Log "FAILED $Config, $($t.Name): $($_.Exception.Message)"
        }
    }
}

# ------------------------------------------------------------------ main --

Disable-QuickEdit
Add-Note "nasdisk: $((Invoke-Native $Nasdisk @('--version')).Output -join ' ') ($Nasdisk)"
Add-Note "Windows: $([Environment]::OSVersion.VersionString), build $((Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion').CurrentBuild)"
Add-Note "Other iSCSI sessions before: $(Get-OtherSessions)"
$svc = Get-Service -Name 'nasdisk-games' -ErrorAction SilentlyContinue
if ($svc) { Add-Note "nasdisk-games before: $($svc.Status)" }

try {
    foreach ($T in $Targets) {
        if (Get-MySessions $T) { throw "A session to $($T.Iqn) is already connected; log it out first" }
        if (Get-NetTCPConnection -LocalPort $T.Port -State Listen -ErrorAction SilentlyContinue) {
            throw "Something already listens on port $($T.Port)"
        }
        Remove-MyPortal $T # left over from an earlier run
    }
    $t1 = $Targets[0]
    $t2 = $Targets[1]
    $run1 = Start-Target $t1 @('--max-connections', "$MaxConnections")

    if ($FollowUp) {
        Invoke-Phase "One session growing to $($Steps -join ', ') connections" {
            $s = Connect-Default $t1
            $d = Get-SessionDisk $s $t1
            foreach ($want in $Steps) {
                for ($n = (Get-ConnectionCount $s); $n -lt $want; $n++) {
                    $null = Invoke-Iscsicli "AddConnection $($n + 1)" @('AddConnection', $s.SessionIdentifier, '*', '*',
                        $Portal, "$($t1.Port)", '*', '*', '*', '*', '*', '*', '*', '*', '*', '*', '*')
                    Start-Sleep -Seconds 2
                    if ((Get-ConnectionCount $s) -le $n) { throw "Windows did not add connection $($n + 1)" }
                }
                $have = Get-ConnectionCount $s
                Add-Note "Connections in the session: $have"
                Invoke-Suite "$have connection(s)" $FollowUpTests @($d.Number) $have
            }
            $null = Invoke-Iscsicli 'SessionList' @('SessionList')
            Disconnect-My $t1
        }
    } else {
        Invoke-Phase 'One connection (Windows defaults)' {
            $s = Connect-Default $t1
            $n = Get-ConnectionCount $s
            Add-Note "Default login: session $($s.SessionIdentifier), $n connection(s)"
            $d = Get-SessionDisk $s $t1
            Invoke-Suite 'one connection' $OneDiskTests @($d.Number) $n
        }

        Invoke-Phase 'Added connections' {
            $s = Get-OneSession $t1
            $null = Invoke-Iscsicli 'SessionList' @('SessionList')
            $null = Invoke-Iscsicli 'AddConnection to the default session' @('AddConnection', $s.SessionIdentifier, '*', '*',
                $Portal, "$($t1.Port)", '*', '*', '*', '*', '*', '*', '*', '*', '*', '*', '*')
            Start-Sleep -Seconds 2
            $n = Get-ConnectionCount $s
            Add-Note "Default session after AddConnection: $n connection(s)"
            if ($n -lt 2) {
                Disconnect-My $t1
                $s = Connect-WithMax $t1 $MaxConnections
                Add-Note "Login asking for $MaxConnections connections: session $($s.SessionIdentifier), $(Get-ConnectionCount $s) connection(s)"
            }
            for ($i = (Get-ConnectionCount $s); $i -lt $MaxConnections; $i++) {
                $null = Invoke-Iscsicli "AddConnection $i" @('AddConnection', $s.SessionIdentifier, '*', '*',
                    $Portal, "$($t1.Port)", '*', '*', '*', '*', '*', '*', '*', '*', '*', '*', '*')
                Start-Sleep -Seconds 2
                if ((Get-ConnectionCount $s) -le $i) { break }
            }
            $null = Invoke-Iscsicli 'SessionList after adding' @('SessionList')
            $n = Get-ConnectionCount $s
            Add-Note "Connections in the session: $n"
            if ($n -gt 1) {
                $d = Get-SessionDisk $s $t1
                Save-SessionStatistics 'before the tests'
                Invoke-Suite "$n connections" $OneDiskTests @($d.Number) $n
                Save-SessionStatistics 'after the tests'
            } else {
                Add-Note 'Windows did not add a connection; no tests with added connections'
            }
            Disconnect-My $t1
        }

        Invoke-Phase 'Two sessions' {
            $run2 = Start-Target $t2 @()
            $s1 = Connect-Default $t1
            $s2 = Connect-Default $t2
            $d1 = Get-SessionDisk $s1 $t1
            $d2 = Get-SessionDisk $s2 $t2
            Add-Note ('Two sessions: {0} and {1} connection(s)' -f (Get-ConnectionCount $s1), (Get-ConnectionCount $s2))
            Invoke-Suite 'two sessions' $TwoDiskTests @($d1.Number, $d2.Number) 2
        }
    }
} catch {
    $failures.Add("Run: $($_.Exception.Message)")
    Write-Log "FAILED: $($_.Exception.Message)"
} finally {
    foreach ($T in $Targets) { Disconnect-My $T -RemovePortal }
    foreach ($r in $started) { Stop-Target $r }
    Add-Note "Other iSCSI sessions after: $(Get-OtherSessions)"
    $svc = Get-Service -Name 'nasdisk-games' -ErrorAction SilentlyContinue
    if ($svc) { Add-Note "nasdisk-games after: $($svc.Status)" }

    $table = ($results | Format-Table -AutoSize | Out-String -Width 200)
    $body = @('nasdisk MC/S check', "Finished $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')", '', 'Results', $table, 'Notes') +
        @($notes | ForEach-Object { "- $_" }) + @('', 'Failures') +
        $(if ($failures.Count) { @($failures | ForEach-Object { "- $_" }) } else { @('- none') })
    Set-Content -LiteralPath $summaryPath -Value $body -Encoding UTF8
    $results | Export-Csv -LiteralPath (Join-Path $OutDir 'results.csv') -NoTypeInformation
    Write-Log "Summary: $summaryPath"
}
