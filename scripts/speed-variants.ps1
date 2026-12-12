<#
.SYNOPSIS
    Measures a nasdisk drive's cached reads under each of several sets of
    settings (tcp_send_buffer, tcp_coalesce_us, tcp_send_chunk, workers,
    iscsi_connections): a test build of nasdisk serves the drive with one
    set at a time while DiskSpd reads a file on the drive that the cache
    holds.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1. The drive is only
    read, but its service restarts for each set of switches, which a program
    holding a file on the drive would block: close Steam and Task Manager
    first.

    Checks first, changing nothing: the service nasdisk-<Name> is installed
    and running, Steam is not running, -TestFile exists, and -Exe knows the
    switches.

    1. Saves the installed nasdisk.exe and <Name>.conf in -OutDir, and the
       configuration beside itself as <Name>.conf.bak-<time>.
    2. INSTALLS THE TEST BUILD: stops the service (it refuses while a
       program has the drive open; the script asks again for a minute),
       sets the first variant's switches in <Name>.conf, and -Exe's
       service install copies it to Program Files and starts the service.
    3. For each variant: sets its switches, with stats_interval =
       -StatsInterval, in <Name>.conf, restarts the service, and runs the
       DiskSpd tests on -TestFile, once the drive's session has the
       connections the variant asks for (iscsi_connections; the service
       adds them after the start). Records each test's totals and latency
       percentiles, the Windows timer resolution while it ran, the
       system's TCP retransmissions, and the service's log lines, which
       say where the loopback connection's time went.
    4. PUTS EVERYTHING BACK, also when a step failed: stops the service,
       restores <Name>.conf, and the saved nasdisk.exe's service install
       copies it back to Program Files and starts the service. With
       -KeepTestBuild, and only if every step passed, the test build stays
       installed and just <Name>.conf goes back (with a restart). With
       -KeepBest, and only if every step passed, the test build stays
       installed with the switches of the fastest variant that beat the
       installed build (-Beat) on every test, with 4 KiB p99 latencies
       within -MaxP99Ms, added to <Name>.conf; if none did, everything
       goes back.

    With -Alternate N, step 3 runs N rounds instead, each of them the
    installed build with its own configuration and then each variant, all
    after a restart. The same build measures several percent apart from
    one restart to the next, so the variants are judged by their averages
    over the rounds against the installed build's average (with the
    highest p99 of the rounds).

    With -CacheBench, -Exe's bench-read also reads the cache file itself
    (random 4K reads, 1 and then 8 threads, 5 s each): while the installed
    build serves, while the service is stopped, and after each start. It
    only reads, and works beside the running service. If 8 threads are no
    faster than 1, Windows is running the file's reads one at a time.

    Results: log.txt, summary.txt and results.csv, and for each test the
    DiskSpd output and the service's log lines, in -OutDir.

.EXAMPLE
    .\speed-variants.ps1 -Exe .\target\release\nasdisk.exe -TestFile 'G:\Games\big.pak' -DiskSpd C:\Tools\DiskSpd\amd64\diskspd.exe
#>
[CmdletBinding()]
param(
    [string]$Name = 'games',
    # The test build of nasdisk.exe.
    [Parameter(Mandatory = $true)][string]$Exe,
    # A large file on the drive that the cache holds. It is only read.
    [Parameter(Mandatory = $true)][string]$TestFile,
    [Parameter(Mandatory = $true)][string]$DiskSpd,
    # The variants to run, in order (names from $AllVariants below).
    [string[]]$Variants = @('baseline', 'no_coalesce', 'send_buffer_auto'),
    # Seconds measured, and seconds of warm-up before, for each test.
    [int]$Duration = 20,
    [int]$Warmup = 5,
    # How often the service logs its statistics while the tests run.
    [int]$StatsInterval = 10,
    [string]$ConfigDir = "$env:ProgramData\nasdisk",
    [string]$OutDir,
    # Also read the cache file itself with -Exe's bench-read.
    [switch]$CacheBench,
    # Keep the test build installed at the end, if every step passed.
    [switch]$KeepTestBuild,
    # Keep the test build with the fastest variant's switches, if one beat
    # the installed build on every test and every step passed.
    [switch]$KeepBest,
    # The installed build's results to beat: 4K QD4 IOPS, 4K QD32 IOPS and
    # 1M sequential MiB/s.
    [double[]]$Beat = @(12135, 12194, 1011),
    # The highest p99 latency in ms a kept variant may have: 4K QD4, 4K QD32.
    [double[]]$MaxP99Ms = @(2, 5),
    # Run the tests on the installed build first (round 0, as it serves
    # now); with -KeepBest its results replace -Beat, so that the variants
    # are measured against numbers from the same session.
    [switch]$MeasureInstalled,
    # How much slower than -Beat a kept variant may be on any one test (a
    # fraction: 0.05 allows 5%), and how much faster it must be overall
    # (the geometric mean of the three ratios must exceed 1 + MinGain).
    # Both 0: it must beat every test.
    [double]$MaxLoss = 0,
    [double]$MinGain = 0,
    # Rounds that alternate the installed build and the variants (see
    # .DESCRIPTION); 0: each variant once.
    [int]$Alternate = 0
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# The switches of each variant, as configuration settings.
$AllVariants = [ordered]@{
    baseline         = [ordered]@{}
    workers1         = [ordered]@{ workers = '1' }
    workers16        = [ordered]@{ workers = '16' }
    workers32        = [ordered]@{ workers = '32' }
    send_buffer_auto = [ordered]@{ tcp_send_buffer = 'auto' }
    coalesce50       = [ordered]@{ tcp_coalesce_us = '50' }
    coalesce200      = [ordered]@{ tcp_coalesce_us = '200' }
    no_coalesce      = [ordered]@{ tcp_coalesce_us = '0' }
    chunk64k         = [ordered]@{ tcp_send_chunk = '64K' }
    chunk1m          = [ordered]@{ tcp_send_chunk = '1M' }
    chunk16m         = [ordered]@{ tcp_send_chunk = '16M' }
    conn2            = [ordered]@{ iscsi_connections = '2' }
    conn4            = [ordered]@{ iscsi_connections = '4' }
}
# The tests each variant runs: reads only.
$Tests = @(
    [pscustomobject]@{ Name = '4K random QD4'; Args = @('-b4K', '-r', '-o4', '-t1', '-w0') }
    [pscustomobject]@{ Name = '4K random QD32'; Args = @('-b4K', '-r', '-o32', '-t1', '-w0') }
    [pscustomobject]@{ Name = '1M sequential QD8'; Args = @('-b1M', '-s', '-o8', '-t1', '-w0') }
)

foreach ($v in $Variants) {
    if (-not $AllVariants.Contains($v)) { throw "Unknown variant '$v'; known: $($AllVariants.Keys -join ', ')" }
}
if ($KeepTestBuild -and $KeepBest) { throw 'Use only one of -KeepTestBuild and -KeepBest' }
if ($Beat.Count -ne 3 -or $MaxP99Ms.Count -ne 2) { throw '-Beat takes 3 numbers and -MaxP99Ms 2' }
if ($MaxLoss -lt 0 -or $MaxLoss -ge 1 -or $MinGain -lt 0) { throw '-MaxLoss must be from 0 to below 1, and -MinGain 0 or more' }
if ($Alternate -lt 0) { throw '-Alternate must be 0 or more' }
if ($Alternate -gt 0) {
    if ($MeasureInstalled) { throw 'Use only one of -Alternate and -MeasureInstalled: -Alternate measures the installed build in every round' }
    if (@($Variants | Select-Object -Unique).Count -ne $Variants.Count) { throw 'With -Alternate, name each variant once' }
}
if (-not $OutDir) { $OutDir = Join-Path $ConfigDir "results\speed-variants-$Name-$(Get-Date -Format 'yyyyMMdd-HHmmss')" }
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$notes = New-Object System.Collections.Generic.List[string]
$failures = New-Object System.Collections.Generic.List[string]
$results = New-Object System.Collections.Generic.List[object]
$ConfPath = Join-Path $ConfigDir "$Name.conf"
$ServiceName = "nasdisk-$Name"
$Installed = Join-Path $env:ProgramFiles 'nasdisk\nasdisk.exe'
$script:OrigConf = $null
$script:ConfBackup = $null
$script:SavedExe = $null
$script:SavedHash = $null
$script:Changed = $false
$script:LogPath = $null
$script:CachePath = $null
$script:Best = $null
$script:BenchedStopped = $false

function Write-Log([string]$Msg) {
    $line = '{0}  {1}' -f (Get-Date -Format 'HH:mm:ss'), $Msg
    Write-Host $line
    Add-Content -LiteralPath (Join-Path $OutDir 'log.txt') -Value $line
}

function Add-Note([string]$Msg) {
    $notes.Add($Msg)
    Write-Log $Msg
}

# A click in the console window starts a QuickEdit selection, which pauses
# the script at its next output until the selection ends; turn it off.
function Disable-QuickEdit {
    try {
        Add-Type -Namespace NasdiskSpeed -Name ConsoleMode -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern IntPtr GetStdHandle(int nStdHandle);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GetConsoleMode(IntPtr h, out uint mode);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleMode(IntPtr h, uint mode);
'@
        $h = [NasdiskSpeed.ConsoleMode]::GetStdHandle(-10)
        [uint32]$mode = 0
        if ([NasdiskSpeed.ConsoleMode]::GetConsoleMode($h, [ref]$mode)) {
            $null = [NasdiskSpeed.ConsoleMode]::SetConsoleMode($h, [uint32](($mode -band 0xFFBF) -bor 0x80))
        }
    } catch {
        Write-Log "Could not turn QuickEdit off: $($_.Exception.Message)"
    }
}

Add-Type -Namespace NasdiskSpeed -Name Timer -MemberDefinition @'
[DllImport("ntdll.dll")] public static extern int NtQueryTimerResolution(out uint MinimumResolution, out uint MaximumResolution, out uint CurrentResolution);
'@

# The timer resolution Windows runs at just now, in milliseconds: 15.625
# by default, finer while some program asks for it.
function Get-TimerMs {
    [uint32]$coarsest = 0
    [uint32]$finest = 0
    [uint32]$current = 0
    $null = [NasdiskSpeed.Timer]::NtQueryTimerResolution([ref]$coarsest, [ref]$finest, [ref]$current)
    return $current / 10000.0
}

# The system's count of retransmitted TCP segments (IPv4), or $null.
# (Not netstat -s -p tcp: it also lists the connections, looking up each
# address's name, which can take a minute.)
function Get-TcpRetransmits {
    try {
        return [long][System.Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetTcpIPv4Statistics().SegmentsResent
    } catch {
        return $null
    }
}

# Task Manager holds every disk open, so the service would refuse to stop:
# waits until it is closed.
function Wait-TaskManagerClosed([int]$TimeoutSec = 600) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $told = $false
    while (@(Get-Process -Name Taskmgr -ErrorAction SilentlyContinue).Count -gt 0) {
        if (-not $told) {
            Write-Log 'Task Manager is open. Please close it: it holds every disk open, so the service would refuse to stop. Waiting...'
            $told = $true
        }
        if ((Get-Date) -gt $deadline) { throw 'Task Manager is still open.' }
        Start-Sleep -Seconds 2
    }
}

# Runs a nasdisk.exe; returns its output lines and exit code, and logs both.
function Invoke-Exe([string]$Path, [string[]]$ArgList) {
    Write-Log ("$Path " + ($ArgList -join ' '))
    $eap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = -1
    try {
        $out = @(& $Path @ArgList 2>&1 | ForEach-Object { "$_" })
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $eap
    }
    foreach ($l in $out) { Write-Log "  $l" }
    return [pscustomobject]@{ Output = $out; ExitCode = $code }
}

# The value of a setting in configuration lines, or $null.
function Get-ConfValue([string[]]$Lines, [string]$Key) {
    foreach ($l in $Lines) {
        $m = [regex]::Match(($l -split '#')[0], "^\s*$Key\s*=\s*(.*?)\s*$")
        if ($m.Success) { return $m.Groups[1].Value }
    }
    return $null
}

function Get-LogLength {
    if (Test-Path -LiteralPath $script:LogPath) { return (Get-Item -LiteralPath $script:LogPath).Length }
    return 0L
}

# What the service logged after $Offset bytes (from the start if the log
# was rotated meanwhile).
function Read-LogSince([long]$Offset) {
    if (-not (Test-Path -LiteralPath $script:LogPath)) { return '' }
    $fs = [IO.File]::Open($script:LogPath, 'Open', 'Read', 'ReadWrite')
    try {
        if ($fs.Length -lt $Offset) { $Offset = 0 }
        $null = $fs.Seek($Offset, 'Begin')
        $buf = New-Object byte[] ($fs.Length - $Offset)
        $n = $fs.Read($buf, 0, $buf.Length)
        return [Text.Encoding]::UTF8.GetString($buf, 0, $n)
    } finally {
        $fs.Dispose()
    }
}

# Stops the service. It refuses while a program has the drive open: asks
# again every 10 s for a minute.
function Stop-Drive {
    for ($try = 1; ; $try++) {
        if ((Get-Service -Name $ServiceName).Status -eq 'Stopped') { return }
        Wait-TaskManagerClosed
        $r = Invoke-Exe $Installed @('stop', '-c', $ConfPath)
        if ($r.ExitCode -eq 0) { return }
        $out = $r.Output -join ' '
        if ($out -notmatch 'refused to stop' -or $try -ge 7) { throw "The service did not stop: $out" }
        Add-Note "Stop refused (try $try of 7): $out"
        Start-Sleep -Seconds 10
    }
}

# Starts the service (installing $From first, if given) and waits until
# -TestFile can be read again.
function Start-Drive([string]$From) {
    $t = Get-Date
    if ($From) {
        $r = Invoke-Exe $From @('service', 'install', '-c', $ConfPath, '--start')
    } else {
        $r = Invoke-Exe $Installed @('service', 'start', '-c', $ConfPath)
    }
    if ($r.ExitCode -ne 0) { throw "The service did not start serving the drive (exit $($r.ExitCode))" }
    while (-not (Test-Path -LiteralPath $TestFile)) {
        if (((Get-Date) - $t).TotalSeconds -gt 90) { throw "$TestFile did not come back within 90 s of the start" }
        Start-Sleep -Milliseconds 250
    }
    Write-Log ('The drive is back {0:N1} s after the start' -f ((Get-Date) - $t).TotalSeconds)
}

# The name of the drive's target, from <Name>.conf.
function Get-DriveIqn {
    $iqn = Get-ConfValue $script:OrigConf 'iqn'
    if ($iqn) { return $iqn }
    $n = Get-ConfValue $script:OrigConf 'name'
    if (-not $n) { $n = 'nasdisk' }
    return "iqn.2026-12.local.nasdisk:$($n.ToLower())"
}

# How many connections the drive's session has now (0 without one).
function Get-DriveConnections {
    $iqn = Get-DriveIqn
    $s = @(Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $iqn -and $_.IsConnected })
    if ($s.Count -eq 0) { return 0 }
    if ($s[0].PSObject.Properties['NumberOfConnections']) { return [int]$s[0].NumberOfConnections }
    return @($s[0] | Get-IscsiConnection -ErrorAction SilentlyContinue).Count
}

# Waits until the drive's session has the connections $Variant asks for
# (iscsi_connections, else the saved configuration's; the service adds
# them within seconds of the start), and notes how many it has.
function Wait-Connections([string]$Variant) {
    $want = $AllVariants[$Variant]['iscsi_connections']
    if (-not $want) { $want = Get-ConfValue $script:OrigConf 'iscsi_connections' }
    $want = if ($want) { [int]$want } else { 1 }
    $t = Get-Date
    while (($n = Get-DriveConnections) -lt $want) {
        if (((Get-Date) - $t).TotalSeconds -gt 60) {
            throw "The drive's session has $n connection(s), not $want, a minute after the start"
        }
        Start-Sleep -Milliseconds 500
    }
    Add-Note ('  the drive''s session has {0} connection(s), {1:N1} s after the drive came back' -f $n, ((Get-Date) - $t).TotalSeconds)
}

# Writes the configuration with a variant's switches: the original, less
# the settings the variant sets, plus those.
function Write-VariantConf([string]$Variant) {
    $set = $AllVariants[$Variant]
    $keys = @('stats_interval') + @($set.Keys)
    $lines = @(foreach ($l in $script:OrigConf) {
            $m = [regex]::Match($l, '^\s*([A-Za-z_]+)\s*=')
            if ($m.Success -and $keys -contains $m.Groups[1].Value) { continue }
            $l
        })
    $lines += "# speed-variants.ps1, variant $Variant. Temporary: the original is $($script:ConfBackup)"
    $lines += "stats_interval = $StatsInterval"
    foreach ($k in $set.Keys) { $lines += "$k = $($set[$k])" }
    Set-Content -LiteralPath $ConfPath -Value $lines -Encoding ASCII
}

# A DiskSpd latency percentile of the reads, in ms, or $null.
function Get-Percentile([string]$Text, [string]$Row) {
    $m = [regex]::Match($Text, "(?m)^\s*$Row \|\s*([\d.]+)")
    if ($m.Success) { return [double]$m.Groups[1].Value }
    return $null
}

# Runs one DiskSpd test, sampling the timer resolution while it runs, and
# records what the service logged about it.
function Invoke-Test([string]$Label, $Test) {
    $safe = $Label -replace '[^\w.-]+', '_'
    $out = Join-Path $OutDir "diskspd-$safe.txt"
    $allArgs = @("-d$Duration", "-W$Warmup", '-L', '-Sh') + $Test.Args + @('"' + $TestFile + '"')
    Write-Log ('{0}: diskspd {1}' -f $Label, ($allArgs -join ' '))
    $offset = Get-LogLength
    $retrans = Get-TcpRetransmits
    $started = (Get-Date).ToUniversalTime()
    $p = Start-Process -FilePath $DiskSpd -ArgumentList $allArgs -NoNewWindow -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError "$out.err"
    $null = $p.Handle
    $timer = New-Object System.Collections.Generic.List[double]
    $deadline = (Get-Date).AddSeconds($Duration + $Warmup + 120)
    while (-not $p.HasExited) {
        $timer.Add((Get-TimerMs))
        if ((Get-Date) -gt $deadline) {
            $p.Kill()
            throw "${Label}: DiskSpd did not finish"
        }
        Start-Sleep -Milliseconds 200
    }
    $p.WaitForExit()
    $ended = (Get-Date).ToUniversalTime()
    $retransAfter = Get-TcpRetransmits
    # The service's statistics line that covers the end of the test.
    Start-Sleep -Seconds ($StatsInterval + 1)
    $log = Read-LogSince $offset
    Set-Content -LiteralPath (Join-Path $OutDir "service-$safe.txt") -Value $log -Encoding UTF8

    $text = [IO.File]::ReadAllText($out)
    $m = [regex]::Match($text, 'Total IO[\s\S]*?total:\s*([\d]+)\s*\|\s*([\d]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)')
    if ($p.ExitCode -ne 0 -or -not $m.Success) { throw "${Label}: DiskSpd failed (exit $($p.ExitCode)); see $out" }
    $fine = @($timer | Where-Object { $_ -le 1.01 }).Count
    $row = [pscustomobject]@{
        Test       = $Label
        'MiB/s'    = [double]$m.Groups[3].Value
        IOPS       = [double]$m.Groups[4].Value
        AvgMs      = [double]$m.Groups[5].Value
        P50Ms      = Get-Percentile $text '50th'
        P90Ms      = Get-Percentile $text '90th'
        P99Ms      = Get-Percentile $text '99th'
        P999Ms     = Get-Percentile $text '3-nines'
        MaxMs      = Get-Percentile $text 'max'
        TimerMs    = $(if ($timer.Count) { '{0}-{1}' -f ($timer | Measure-Object -Minimum).Minimum, ($timer | Measure-Object -Maximum).Maximum } else { '' })
        'Timer1ms%' = $(if ($timer.Count) { [math]::Round(100.0 * $fine / $timer.Count) } else { $null })
        Retransmits = $(if ($null -ne $retrans -and $null -ne $retransAfter) { $retransAfter - $retrans } else { $null })
    }
    $results.Add($row)
    Write-Log ('{0}: {1} MiB/s, {2} IOPS, p50 {3}, p90 {4}, p99 {5}, p99.9 {6}, max {7} ms; timer {8} ms ({9}% of the time at 1 ms or finer); {10} TCP segments retransmitted' -f
        $Label, $row.'MiB/s', $row.IOPS, $row.P50Ms, $row.P90Ms, $row.P99Ms, $row.P999Ms, $row.MaxMs, $row.TimerMs, $row.'Timer1ms%', $row.Retransmits)

    # The statistics lines whose whole window lies in the measured part.
    $from = $started.AddSeconds($Warmup)
    foreach ($l in ($log -split "`r?`n")) {
        $lm = [regex]::Match($l, '^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3})Z\s+\S+\s+\S+\s+(last \d+ s( connection)?: .*)$')
        if (-not $lm.Success) { continue }
        $at = [datetime]::ParseExact($lm.Groups[1].Value, 'yyyy-MM-dd HH:mm:ss.fff', [Globalization.CultureInfo]::InvariantCulture,
            [Globalization.DateTimeStyles]'AssumeUniversal, AdjustToUniversal')
        if ($at.AddSeconds(-$StatsInterval) -ge $from -and $at -le $ended) { Add-Note "  ${Label}: $($lm.Groups[2].Value)" }
    }
}

# Stops the service, puts the saved configuration and nasdisk.exe back,
# and starts it again.
function Restore-Drive {
    Add-Note 'Putting the saved configuration and nasdisk.exe back'
    try {
        Stop-Drive
    } catch {
        $failures.Add("Could not stop the service to put things back: $($_.Exception.Message)")
        Write-Log ("To put things back: close what holds the drive, then run '$Installed' stop -c $ConfPath; " +
            "copy $($script:ConfBackup) to $ConfPath; then run $($script:SavedExe) service install -c $ConfPath --start")
        return
    }
    Copy-Item -LiteralPath $script:ConfBackup -Destination $ConfPath -Force
    $r = Invoke-Exe $script:SavedExe @('service', 'install', '-c', $ConfPath, '--start')
    if ($r.ExitCode -ne 0) { $failures.Add("The saved nasdisk.exe did not start the service (exit $($r.ExitCode))") }
    $hash = (Get-FileHash -LiteralPath $Installed -Algorithm SHA256).Hash
    $sig = (Get-AuthenticodeSignature -LiteralPath $Installed).Status
    if ($hash -ne $script:SavedHash) {
        $failures.Add("$Installed is not the saved nasdisk.exe (SHA256 $hash)")
    } else {
        Add-Note "$Installed is the saved nasdisk.exe again (signature: $sig)"
    }
    $t = Get-Date
    while (-not (Test-Path -LiteralPath $TestFile) -and ((Get-Date) - $t).TotalSeconds -lt 90) { Start-Sleep -Milliseconds 250 }
    Add-Note ('Service {0}; {1} {2}' -f (Get-Service -Name $ServiceName).Status, $TestFile,
        $(if (Test-Path -LiteralPath $TestFile) { 'can be read' } else { 'is NOT back' }))
}

# Reads the cache file with -Exe's bench-read, with 1 and then 8 threads,
# and records the results.
function Invoke-CacheBench([string]$When) {
    foreach ($threads in 1, 8) {
        $label = "cache file, $When, $threads thread$(if ($threads -gt 1) { 's' })"
        $r = Invoke-Exe $Exe @('bench-read', $script:CachePath, '--threads', "$threads", '--mode', 'overlapped',
            '--span', '4G', '--seconds', '5')
        $line = "$(@($r.Output | Where-Object { $_ -match ' IOPS, ' }) | Select-Object -First 1)".Trim()
        $m = [regex]::Match($line, '([\d.]+) IOPS, ([\d.]+) MiB/s; latency avg ([\d.]+) ms, p50 ([\d.]+) ms, p99 ([\d.]+) ms, max ([\d.]+) ms')
        if ($r.ExitCode -ne 0 -or -not $m.Success) { throw "${label}: bench-read failed (exit $($r.ExitCode)): $($r.Output -join ' ')" }
        $results.Add([pscustomobject]@{
                Test        = $label
                'MiB/s'     = [double]$m.Groups[2].Value
                IOPS        = [double]$m.Groups[1].Value
                AvgMs       = [double]$m.Groups[3].Value
                P50Ms       = [double]$m.Groups[4].Value
                P90Ms       = $null
                P99Ms       = [double]$m.Groups[5].Value
                P999Ms      = $null
                MaxMs       = [double]$m.Groups[6].Value
                TimerMs     = ''
                'Timer1ms%' = $null
                Retransmits = $null
            })
        Add-Note "${label}: $line"
    }
}

# Keeps the test build: stops the service, puts the saved configuration
# back, and starts the service again.
function Restore-Conf {
    Add-Note 'Keeping the test build; putting the saved configuration back'
    Stop-Drive
    Copy-Item -LiteralPath $script:ConfBackup -Destination $ConfPath -Force
    Start-Drive $Exe
    Add-Note ('{0} is the test build (SHA256 {1}, signature: {2}); service {3}' -f $Installed,
        (Get-FileHash -LiteralPath $Installed -Algorithm SHA256).Hash, (Get-AuthenticodeSignature -LiteralPath $Installed).Status,
        (Get-Service -Name $ServiceName).Status)
}

# The fastest variant that beat the installed build (on every test, or
# within -MaxLoss on each and by -MinGain overall), within the p99 limits,
# or $null. Notes each variant's verdict.
function Select-Best {
    $best = $null
    $bestScore = 0.0
    $i = 0
    foreach ($v in $Variants) {
        $i++
        if ($Alternate -gt 0) {
            $name = $v
            $rows = @(Get-Average $v)
        } else {
            $name = "$i $v"
            $rows = @($results | Where-Object { $_.Test -like "$i $v, *" -and $_.Test -notlike '*cache file*' })
        }
        if ($rows.Count -ne $Tests.Count) { Add-Note "  ${name}: incomplete, not a candidate"; continue }
        $q4, $q32, $seq = $rows[0], $rows[1], $rows[2]
        $score = [math]::Pow(($q4.IOPS / $Beat[0]) * ($q32.IOPS / $Beat[1]) * ($seq.'MiB/s' / $Beat[2]), 1.0 / 3)
        $why = @()
        $floor = 1.0 - $MaxLoss
        if ($q4.IOPS -le $Beat[0] * $floor) { $why += "4K QD4 $($q4.IOPS) IOPS is not above $($Beat[0] * $floor)" }
        if ($q32.IOPS -le $Beat[1] * $floor) { $why += "4K QD32 $($q32.IOPS) IOPS is not above $($Beat[1] * $floor)" }
        if ($seq.'MiB/s' -le $Beat[2] * $floor) { $why += "1M $($seq.'MiB/s') MiB/s is not above $($Beat[2] * $floor)" }
        if ($score -le 1.0 + $MinGain) { $why += ('overall {0:N3}x is not above {1:N3}x' -f $score, (1.0 + $MinGain)) }
        if ($null -eq $q4.P99Ms -or $q4.P99Ms -gt $MaxP99Ms[0]) { $why += "4K QD4 p99 $($q4.P99Ms) ms is above $($MaxP99Ms[0])" }
        if ($null -eq $q32.P99Ms -or $q32.P99Ms -gt $MaxP99Ms[1]) { $why += "4K QD32 p99 $($q32.P99Ms) ms is above $($MaxP99Ms[1])" }
        if ($why.Count) {
            Add-Note ('  {0}: {1:N2}x the installed build overall; not a candidate: {2}' -f $name, $score, ($why -join '; '))
        } else {
            Add-Note ('  {0}: {1:N2}x the installed build overall; a candidate' -f $name, $score)
            if ($score -gt $bestScore) { $best = $v; $bestScore = $score }
        }
    }
    return $best
}

# With -Alternate: for 'installed' or a variant, one row per test with the
# average IOPS and MiB/s over the rounds, and the highest p99 of the
# rounds ($null if a round lacks one). Nothing if a round is missing.
function Get-Average([string]$Who) {
    foreach ($t in $Tests) {
        $pattern = '^r\d+ {0}, {1}$' -f [regex]::Escape($Who), [regex]::Escape($t.Name)
        $rows = @($results | Where-Object { $_.Test -match $pattern })
        if ($rows.Count -ne $Alternate) { return }
        $p99 = @($rows | ForEach-Object { $_.P99Ms })
        [pscustomobject]@{
            Test    = "$Who, $($t.Name)"
            IOPS    = ($rows | Measure-Object -Property IOPS -Average).Average
            'MiB/s' = (@($rows | ForEach-Object { $_.'MiB/s' }) | Measure-Object -Average).Average
            P99Ms   = $(if (@($p99 | Where-Object { $null -eq $_ }).Count) { $null } else { ($p99 | Measure-Object -Maximum).Maximum })
        }
    }
}

# Notes the averages of 'installed' or a variant over the -Alternate rounds.
function Add-AverageNote([string]$Who) {
    $avg = @(Get-Average $Who)
    if ($avg.Count -ne $Tests.Count) { Add-Note "  ${Who}: incomplete"; return }
    Add-Note ('  {0}: {1}' -f $Who, (($avg | ForEach-Object {
                    '{0} {1:N0} IOPS, {2:N0} MiB/s, p99 at most {3} ms' -f ($_.Test -replace '^[^,]+, ', ''), $_.IOPS, $_.'MiB/s', $_.P99Ms
                }) -join '; '))
}

# One round: restarts the service with $Variant's switches (installing
# $From first, if given), and runs the tests.
function Invoke-Round([string]$Label, [string]$Variant, [string]$From) {
    Stop-Drive
    # From here on, the finally block puts things back.
    $script:Changed = $true
    if ($CacheBench -and -not $script:BenchedStopped) {
        Invoke-CacheBench 'service stopped'
        $script:BenchedStopped = $true
    }
    Write-VariantConf $Variant
    $offset = Get-LogLength
    Start-Drive $From
    Wait-Connections $Variant
    # What the service said about the switches.
    foreach ($l in ((Read-LogSince $offset) -split "`r?`n")) {
        if ($l -match 'TCP send buffer|connection\(s\)|cannot|WARN|ERROR') {
            Add-Note "  service: $(($l -replace '^\S+ \S+\s+', '').Trim())"
        }
    }
    if ($CacheBench) { Invoke-CacheBench "$Label serving" }
    foreach ($t in $Tests) { Invoke-Test "$Label, $($t.Name)" $t }
}

# A variant's switches, for the notes.
function Get-VariantText([string]$Variant) {
    $set = $AllVariants[$Variant]
    if ($set.Count) { return (($set.Keys | ForEach-Object { "$_ = $($set[$_])" }) -join ', ') }
    return 'no switches'
}

# Keeps the test build with variant $Variant's switches added to the saved
# configuration (and its own stats_interval), and starts the service.
function Keep-Variant([string]$Variant) {
    Add-Note "Keeping the test build with the switches of variant $Variant"
    Stop-Drive
    $set = $AllVariants[$Variant]
    $lines = @(foreach ($l in (Get-Content -LiteralPath $script:ConfBackup)) {
            $m = [regex]::Match($l, '^\s*([A-Za-z_]+)\s*=')
            if ($m.Success -and @($set.Keys) -contains $m.Groups[1].Value) { continue }
            $l
        })
    $lines += "# speed-variants.ps1 kept variant $Variant on $(Get-Date -Format s). The configuration before: $($script:ConfBackup)"
    foreach ($k in $set.Keys) { $lines += "$k = $($set[$k])" }
    Set-Content -LiteralPath $ConfPath -Value $lines -Encoding ASCII
    Start-Drive $Exe
    Add-Note ('{0} is the test build (SHA256 {1}, signature: {2}); service {3}; {4} now has: {5}' -f $Installed,
        (Get-FileHash -LiteralPath $Installed -Algorithm SHA256).Hash, (Get-AuthenticodeSignature -LiteralPath $Installed).Status,
        (Get-Service -Name $ServiceName).Status, $ConfPath, (($set.Keys | ForEach-Object { "$_ = $($set[$_])" }) -join ', '))
}

function Write-Summary {
    $lines = @("nasdisk speed variants for '$Name' $(Get-Date -Format s)", '') + @($notes)
    if ($results.Count -gt 0) {
        $lines += @('', ($results | Format-Table -AutoSize | Out-String -Width 400))
        $results | Export-Csv -LiteralPath (Join-Path $OutDir 'results.csv') -NoTypeInformation
    }
    if ($failures.Count -gt 0) { $lines += @('', 'FAILED:') + @($failures) }
    Set-Content -LiteralPath (Join-Path $OutDir 'summary.txt') -Value $lines -Encoding UTF8
}

try {
    Write-Log "nasdisk speed variants for '$Name', results in $OutDir"
    Disable-QuickEdit

    # 0. Checks, changing nothing.
    foreach ($f in @($ConfPath, $Exe, $DiskSpd, $Installed)) {
        if (-not (Test-Path -LiteralPath $f)) { throw "Not found: $f" }
    }
    $svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if (-not $svc) { throw "The service $ServiceName is not installed" }
    if ($svc.Status -ne 'Running') { throw "The service $ServiceName is $($svc.Status), not running" }
    if (@(Get-Process -Name steam -ErrorAction SilentlyContinue).Count -gt 0) {
        throw 'Steam is running. Close it (it keeps files on the drive open), then run this again. Nothing was changed.'
    }
    if (-not (Test-Path -LiteralPath $TestFile -PathType Leaf)) { throw "Not found: $TestFile" }
    $help = @(& $Exe --help 2>&1 | ForEach-Object { "$_" }) -join "`n"
    foreach ($v in $Variants) {
        foreach ($k in $AllVariants[$v].Keys) {
            if ($help -notmatch "\b$k\b") { throw "$Exe does not know the setting $k (variant $v); build the branch that has it" }
        }
    }
    $script:OrigConf = @(Get-Content -LiteralPath $ConfPath)
    $logSetting = Get-ConfValue $script:OrigConf 'log_path'
    $script:LogPath = if (-not $logSetting) { Join-Path $ConfigDir "$Name.log" }
    elseif ([IO.Path]::IsPathRooted($logSetting)) { $logSetting }
    else { Join-Path $ConfigDir $logSetting }
    if ($CacheBench) {
        $cacheSetting = Get-ConfValue $script:OrigConf 'cache_path'
        if (-not $cacheSetting) { throw "$ConfPath sets no cache_path" }
        $script:CachePath = if ([IO.Path]::IsPathRooted($cacheSetting)) { $cacheSetting } else { Join-Path $ConfigDir $cacheSetting }
        if (-not (Test-Path -LiteralPath $script:CachePath -PathType Leaf)) { throw "Not found: $($script:CachePath)" }
    }
    Add-Note ('Test file {0}: {1:N2} GiB; tests of {2} s after {3} s of warm-up; variants: {4}{5}' -f $TestFile,
        ((Get-Item -LiteralPath $TestFile).Length / 1GB), $Duration, $Warmup, ($Variants -join ', '),
        $(if ($Alternate -gt 0) { "; $Alternate rounds, each the installed build and then the variants" } else { '' }))
    Add-Note ('Timer resolution now: {0} ms' -f (Get-TimerMs))

    # 1. Save what is installed.
    $script:SavedExe = Join-Path $OutDir 'nasdisk-installed.exe'
    Copy-Item -LiteralPath $Installed -Destination $script:SavedExe
    $script:SavedHash = (Get-FileHash -LiteralPath $script:SavedExe -Algorithm SHA256).Hash
    $script:ConfBackup = "$ConfPath.bak-$(Get-Date -Format 'yyyyMMdd-HHmmss')"
    Copy-Item -LiteralPath $ConfPath -Destination $script:ConfBackup
    Copy-Item -LiteralPath $ConfPath -Destination (Join-Path $OutDir "$Name.conf.orig")
    Add-Note ('Saved the installed nasdisk.exe ({0}, signature: {1}) as {2}, and the configuration as {3}' -f
        ((Invoke-Exe $Installed @('--version')).Output -join ' '), (Get-AuthenticodeSignature -LiteralPath $Installed).Status,
        $script:SavedExe, $script:ConfBackup)
    Add-Note ('Test build: {0} ({1}, SHA256 {2})' -f $Exe, ((Invoke-Exe $Exe @('--version')).Output -join ' '),
        (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash)
    if ($CacheBench) { Invoke-CacheBench 'installed build serving' }
    if ($MeasureInstalled) {
        # Round 0: the installed build as it serves now, nothing changed.
        foreach ($t in $Tests) { Invoke-Test "0 installed, $($t.Name)" $t }
        if ($KeepBest) {
            $r0 = @($results | Where-Object { $_.Test -like '0 installed, *' })
            $script:Beat = @($r0[0].IOPS, $r0[1].IOPS, $r0[2].'MiB/s')
            Add-Note ('The variants must beat the installed build as measured now: {0} / {1} IOPS, {2} MiB/s' -f $Beat[0], $Beat[1], $Beat[2])
        }
    }

    # 2 and 3. Each variant (in each round, after the installed build).
    if ($Alternate -gt 0) {
        for ($r = 1; $r -le $Alternate; $r++) {
            Add-Note "Round ${r}: the installed build, its own configuration"
            Invoke-Round "r$r installed" 'baseline' $script:SavedExe
            foreach ($v in $Variants) {
                Add-Note "Round ${r}: variant ${v}: $(Get-VariantText $v)"
                Invoke-Round "r$r $v" $v $Exe
            }
        }
    } else {
        $i = 0
        foreach ($v in $Variants) {
            $i++
            Add-Note "Variant $i ${v}: $(Get-VariantText $v)"
            # The first round installs the test build; the others restart it.
            Invoke-Round "$i $v" $v $(if ($i -eq 1) { $Exe } else { '' })
        }
    }
    Add-Note 'All variants done'
    if ($Alternate -gt 0) {
        Add-Note "Averages over $Alternate rounds:"
        foreach ($who in @('installed') + @($Variants)) { Add-AverageNote $who }
    }
    if ($KeepBest) {
        if ($Alternate -gt 0) {
            $avg = @(Get-Average 'installed')
            if ($avg.Count -ne $Tests.Count) { throw 'The installed build lacks results of a round' }
            $script:Beat = @($avg[0].IOPS, $avg[1].IOPS, $avg[2].'MiB/s')
        }
        Add-Note ('Against the installed build ({0} / {1} IOPS, {2} MiB/s; p99 limits {3} / {4} ms; each test at most {5:P0} slower, overall more than {6:P0} faster):' -f
            $Beat[0], $Beat[1], $Beat[2], $MaxP99Ms[0], $MaxP99Ms[1], $MaxLoss, $MinGain)
        $script:Best = Select-Best
        Add-Note $(if ($script:Best) { "Fastest candidate: $($script:Best)" } else { 'No variant beat the installed build on every test' })
    }
} catch {
    $failures.Add($_.Exception.Message)
    Write-Log "FAILED: $($_.Exception.Message)"
    Write-Log ($_.ScriptStackTrace)
} finally {
    if ($script:Changed) {
        try {
            if ($KeepTestBuild -and $failures.Count -eq 0) {
                Restore-Conf
            } elseif ($KeepBest -and $failures.Count -eq 0 -and $script:Best) {
                try {
                    Keep-Variant $script:Best
                } catch {
                    $failures.Add("Keeping variant $($script:Best) failed: $($_.Exception.Message)")
                    Restore-Drive
                }
            } else {
                Restore-Drive
            }
        } catch {
            $failures.Add("Putting things back failed: $($_.Exception.Message)")
            Write-Log "FAILED to put things back: $($_.Exception.Message)"
        }
    }
    Write-Summary
    Write-Log "Summary: $(Join-Path $OutDir 'summary.txt')"
}
if ($failures.Count -gt 0) { exit 1 }
