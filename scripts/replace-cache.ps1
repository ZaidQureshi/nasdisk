<#
.SYNOPSIS
    Gives a nasdisk drive a new cache of another size: the drive is
    detached (everything written back to the NAS and the volume released),
    the cache file is made again, and the service starts with it, cold.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1.

    Checks first, changing nothing: the service nasdisk-<Name> is installed
    and running, and the new cache fits on its drive with
    -MinFreeAfterCache to spare (the old cache file counts as free).

    1. DETACHES THE DRIVE: the service writes everything in its write log
       back to the NAS, releases the volume, logs the drive out and stops.
       It refuses while a program has a file open on the drive, and names
       the program; the script asks again for a minute, then gives up,
       having changed nothing. Task Manager holds every disk open: the
       script waits up to 10 minutes for it to be closed.
    2. Sets cache_size and log_size in <ConfigDir>\<Name>.conf (the old
       file is kept beside it as <Name>.conf.bak-<time>).
    3. DELETES THE OLD CACHE FILE AND CREATES THE NEW ONE (cache-create
       --replace). After the detach, everything the old cache held is on
       the NAS.
    4. Starts the service. The drive comes back with its letter and an
       empty cache, which fills again as the drive is read. The volume's
       used space and its top folders are compared before and after.

    Growing a cache in place, keeping what it holds, is not supported yet.

    Results: log.txt and summary.txt in -OutDir.

.EXAMPLE
    .\replace-cache.ps1 -Name games -CacheSize 1T -LogSize 32G
#>
[CmdletBinding()]
param(
    [string]$Name = 'games',
    # The new cache's size, such as 500G or 1T (binary units, as nasdisk
    # reads them).
    [Parameter(Mandatory = $true)][string]$CacheSize,
    # The new write log's size; by default the one in the configuration.
    [string]$LogSize,
    [long]$MinFreeAfterCache = 15GB,
    # The nasdisk.exe the service runs.
    [string]$Exe = "$env:ProgramFiles\nasdisk\nasdisk.exe",
    [string]$ConfigDir = "$env:ProgramData\nasdisk",
    [string]$OutDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not $OutDir) { $OutDir = Join-Path $ConfigDir "results\replace-cache-$Name-$(Get-Date -Format 'yyyyMMdd-HHmmss')" }
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$notes = New-Object System.Collections.Generic.List[string]
$failures = New-Object System.Collections.Generic.List[string]
$ConfPath = Join-Path $ConfigDir "$Name.conf"
$ServiceName = "nasdisk-$Name"
$script:Detached = $false
$script:CacheGone = $false

function Write-Log([string]$Msg) {
    $line = '{0}  {1}' -f (Get-Date -Format 'HH:mm:ss'), $Msg
    Write-Host $line
    Add-Content -LiteralPath (Join-Path $OutDir 'log.txt') -Value $line
}

function Add-Note([string]$Msg) {
    $notes.Add($Msg)
    Write-Log $Msg
}

function Format-GiB([long]$Bytes) { return '{0:N1} GiB' -f ($Bytes / 1GB) }

# A click in the console window starts a QuickEdit selection, which pauses
# the script at its next output until the selection ends; turn it off.
function Disable-QuickEdit {
    try {
        Add-Type -Namespace NasdiskReplace -Name ConsoleMode -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)] public static extern IntPtr GetStdHandle(int nStdHandle);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool GetConsoleMode(IntPtr h, out uint mode);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool SetConsoleMode(IntPtr h, uint mode);
'@
        $h = [NasdiskReplace.ConsoleMode]::GetStdHandle(-10)
        [uint32]$mode = 0
        if ([NasdiskReplace.ConsoleMode]::GetConsoleMode($h, [ref]$mode)) {
            $null = [NasdiskReplace.ConsoleMode]::SetConsoleMode($h, [uint32](($mode -band 0xFFBF) -bor 0x80))
        }
    } catch {
        Write-Log "Could not turn QuickEdit off: $($_.Exception.Message)"
    }
}

# Task Manager holds every disk open, so the drive would refuse to detach:
# waits until it is closed.
function Wait-TaskManagerClosed([int]$TimeoutSec = 600) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $told = $false
    while (@(Get-Process -Name Taskmgr -ErrorAction SilentlyContinue).Count -gt 0) {
        if (-not $told) {
            Write-Log 'Task Manager is open. Please close it: it holds every disk open, so the drive would refuse to detach. Waiting...'
            $told = $true
        }
        if ((Get-Date) -gt $deadline) { throw 'Task Manager is still open; nothing was changed. Close it and run this again.' }
        Start-Sleep -Seconds 2
    }
    if ($told) { Add-Note 'Waited for Task Manager to be closed' }
}

# A size as nasdisk reads it: a number and an optional unit K, M, G or T
# (binary).
function ConvertFrom-Size([string]$Text) {
    $m = [regex]::Match($Text.Trim(), '^(\d+)\s*([kmgt]?)(i?b)?$', 'IgnoreCase')
    if (-not $m.Success) { throw "Not a size: '$Text'" }
    $mult = switch ($m.Groups[2].Value.ToLower()) { 'k' { 1KB } 'm' { 1MB } 'g' { 1GB } 't' { 1TB } default { 1 } }
    return [long]$m.Groups[1].Value * $mult
}

# Runs a program; returns its output lines and exit code, and logs both.
function Invoke-Exe([string[]]$ArgList) {
    Write-Log ('nasdisk ' + ($ArgList -join ' '))
    $eap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = -1
    try {
        $out = @(& $Exe @ArgList 2>&1 | ForEach-Object { "$_" })
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $eap
    }
    foreach ($l in $out) { Write-Log "  $l" }
    return [pscustomobject]@{ Output = $out; ExitCode = $code }
}

# The value of a key in the configuration file, or $null.
function Get-ConfValue([string[]]$Lines, [string]$Key) {
    foreach ($l in $Lines) {
        $m = [regex]::Match($l, "^\s*$Key\s*=\s*(.*?)\s*$")
        if ($m.Success) { return $m.Groups[1].Value }
    }
    return $null
}

# The drive's volume (nasdisk's disk, by its vendor), or $null.
function Get-DriveVolume {
    foreach ($d in @(Get-Disk -ErrorAction SilentlyContinue | Where-Object { ([string]$_.FriendlyName) -like 'NASDISK*' })) {
        foreach ($p in @(Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue)) {
            if ([string]$p.DriveLetter -match '^[A-Z]$') {
                $v = Get-Volume -DriveLetter $p.DriveLetter -ErrorAction SilentlyContinue
                if ($v) { return $v }
            }
        }
    }
    return $null
}

# What the drive holds, to compare before and after: used bytes and the
# top-level folders.
function Get-DriveShape($Volume) {
    $top = @(Get-ChildItem -LiteralPath "$($Volume.DriveLetter):\" -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.Name } | Sort-Object)
    return [pscustomobject]@{ Used = [long]($Volume.Size - $Volume.SizeRemaining); Top = ($top -join ', ') }
}

function Write-Summary {
    $lines = @("nasdisk cache replacement for '$Name' $(Get-Date -Format s)", '') + @($notes)
    if ($failures.Count -gt 0) { $lines += @('', 'FAILED:') + @($failures) }
    Set-Content -LiteralPath (Join-Path $OutDir 'summary.txt') -Value $lines -Encoding UTF8
}

try {
    Write-Log "nasdisk cache replacement for '$Name', results in $OutDir"
    Disable-QuickEdit
    Add-Note ('nasdisk: ' + ((Invoke-Exe @('--version')).Output -join ' ') + " ($Exe)")

    # 0. Checks before anything is changed.
    if (-not (Test-Path -LiteralPath $ConfPath)) { throw "Not found: $ConfPath" }
    $svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if (-not $svc) { throw "The service $ServiceName is not installed" }
    if ($svc.Status -ne 'Running') { throw "The service $ServiceName is $($svc.Status), not running; start it first (nasdisk service start -c $ConfPath)" }
    $conf = @(Get-Content -LiteralPath $ConfPath)
    $cachePath = Get-ConfValue $conf 'cache_path'
    if (-not $cachePath) { throw "$ConfPath has no cache_path" }
    if (-not $LogSize) { $LogSize = Get-ConfValue $conf 'log_size' }
    if (-not $LogSize) { throw "Pass -LogSize: $ConfPath has no log_size" }
    $newBytes = ConvertFrom-Size $CacheSize
    $logBytes = ConvertFrom-Size $LogSize
    if ($logBytes -lt 64MB -or $logBytes % 1MB -ne 0) { throw '-LogSize must be a whole number of MiB, at least 64M' }
    if ($logBytes * 2 -gt $newBytes) { throw "A $LogSize write log is too big for a $CacheSize cache" }
    $oldBytes = if (Test-Path -LiteralPath $cachePath) { (Get-Item -LiteralPath $cachePath).Length } else { 0L }
    $free = (Get-PSDrive -Name $cachePath.Substring(0, 1)).Free
    $after = $free + $oldBytes - $newBytes
    Add-Note ('Cache {0}: now {1} (config: cache_size {2}, log_size {3}); new: {4}, write log {5}' -f $cachePath,
        (Format-GiB $oldBytes), (Get-ConfValue $conf 'cache_size'), (Get-ConfValue $conf 'log_size'), $CacheSize, $LogSize)
    if ($after -lt $MinFreeAfterCache) {
        throw ('Not enough room: {0} free on {1}:, so {2} would be left once the new cache is made, and {3} must stay free' -f
            (Format-GiB $free), $cachePath.Substring(0, 1), (Format-GiB $after), (Format-GiB $MinFreeAfterCache))
    }
    Add-Note ('Room: {0} free on {1}: now, {2} once the new cache is made' -f (Format-GiB $free), $cachePath.Substring(0, 1), (Format-GiB $after))
    $null = Invoke-Exe @('status', '-c', $ConfPath)
    $vol = Get-DriveVolume
    $before = $null
    if ($vol) {
        $before = Get-DriveShape $vol
        Add-Note ('Drive {0}: "{1}", {2} used; top folders: {3}' -f $vol.DriveLetter, $vol.FileSystemLabel, (Format-GiB $before.Used), $before.Top)
    } else {
        Add-Note 'The drive has no volume with a letter just now'
    }

    # 1. Detach. Refused while a program holds a file on the drive.
    $t = Get-Date
    for ($try = 1; ; $try++) {
        Wait-TaskManagerClosed
        $r = Invoke-Exe @('detach', '-c', $ConfPath)
        if ($r.ExitCode -eq 0) { break }
        $out = $r.Output -join ' '
        if ($out -notmatch 'refused to detach' -or $try -ge 7) {
            if ((Get-Service -Name $ServiceName).Status -eq 'Running') {
                throw "The detach did not happen, so nothing was changed; the drive is still served: $out"
            }
            throw "The detach failed: $out"
        }
        Add-Note "Detach refused (try $try of 7): $out"
        Start-Sleep -Seconds 10
    }
    $script:Detached = $true
    Add-Note ('Detached in {0:N1} s: everything is on the NAS and the volume is released; the service is {1}' -f
        ((Get-Date) - $t).TotalSeconds, (Get-Service -Name $ServiceName).Status)

    # 2. The configuration.
    $bak = "$ConfPath.bak-$(Get-Date -Format 'yyyyMMdd-HHmmss')"
    Copy-Item -LiteralPath $ConfPath -Destination $bak
    $seen = @{ cache_size = $false; log_size = $false }
    $new = @(foreach ($l in $conf) {
            if ($l -match '^\s*cache_size\s*=') { "cache_size = $CacheSize"; $seen.cache_size = $true }
            elseif ($l -match '^\s*log_size\s*=') { "log_size = $LogSize"; $seen.log_size = $true }
            else { $l }
        })
    if (-not $seen.cache_size) { $new += "cache_size = $CacheSize" }
    if (-not $seen.log_size) { $new += "log_size = $LogSize" }
    Set-Content -LiteralPath $ConfPath -Value $new -Encoding ASCII
    Copy-Item -LiteralPath $ConfPath -Destination (Join-Path $OutDir "$Name.conf") -Force
    Add-Note "Configuration: cache_size = $CacheSize, log_size = $LogSize (the old one is $bak)"

    # 3. The new cache.
    $t = Get-Date
    $script:CacheGone = $true
    $r = Invoke-Exe @('cache-create', '-c', $ConfPath, '--replace')
    if ($r.ExitCode -ne 0) { throw "cache-create failed (exit $($r.ExitCode))" }
    $script:CacheGone = $false
    $ci = Invoke-Exe @('cache-info', '-c', $ConfPath)
    if (-not ($ci.Output -match 'writes:\s+write-back')) { throw 'The new cache is not in write-back mode' }
    Add-Note ('Made the new cache in {0:N1} s: {1}, {2}' -f ((Get-Date) - $t).TotalSeconds,
        (Format-GiB (Get-Item -LiteralPath $cachePath).Length), (@($ci.Output | Where-Object { $_ -match 'writes:' }) -join ' ').Trim())

    # 4. Start, and check the drive.
    $t = Get-Date
    $r = Invoke-Exe @('service', 'start', '-c', $ConfPath)
    if ($r.ExitCode -ne 0) { throw "The service did not start serving the drive (exit $($r.ExitCode))" }
    Add-Note ('The service serves the drive again, {0:N1} s after the start' -f ((Get-Date) - $t).TotalSeconds)
    $vol = $null
    for ($i = 0; $i -lt 80 -and -not $vol; $i++) {
        $vol = Get-DriveVolume
        if (-not $vol) { Start-Sleep -Milliseconds 250 }
    }
    if (-not $vol) { throw 'The drive is served, but its volume did not appear with a letter within 20 s' }
    $shape = Get-DriveShape $vol
    Add-Note ('Drive {0}: "{1}", {2}, {3} used; top folders: {4}' -f $vol.DriveLetter, $vol.FileSystemLabel, $vol.HealthStatus,
        (Format-GiB $shape.Used), $shape.Top)
    if ($before) {
        # Windows may write a few files of its own (System Volume
        # Information) when it mounts the volume again.
        $diff = $shape.Used - $before.Used
        if ([math]::Abs($diff) -gt 64MB -or $shape.Top -ne $before.Top) {
            $failures.Add(('The drive differs from before: used {0} bytes (was {1}); top folders: {2} (were: {3})' -f
                    $shape.Used, $before.Used, $shape.Top, $before.Top))
        } else {
            Add-Note ('The drive holds what it did before: the same top folders, and used space {0:N0} bytes apart' -f $diff)
        }
    }
    $r = Invoke-Exe @('status', '-c', $ConfPath)
    foreach ($l in $r.Output) { if ($l -match '^(service|state|nas|drive|log|reads) = ') { Add-Note "status: $l" } }
    Add-Note ('{0}: free once the new cache is in place: {1}' -f $cachePath.Substring(0, 1),
        (Format-GiB (Get-PSDrive -Name $cachePath.Substring(0, 1)).Free))
    Add-Note "DONE: the drive's cache is $CacheSize with a $LogSize write log. It starts empty and fills as the drive is read."
} catch {
    $failures.Add($_.Exception.Message)
    Write-Log "FAILED: $($_.Exception.Message)"
    Write-Log ($_.ScriptStackTrace)
    if ($script:CacheGone) {
        Write-Log "The drive is detached (everything is on the NAS) but has no usable cache: run nasdisk cache-create -c $ConfPath --replace, then nasdisk service start -c $ConfPath."
    } elseif ($script:Detached) {
        Write-Log "The drive is detached (everything is on the NAS); nasdisk service start -c $ConfPath serves it again."
    }
} finally {
    Write-Summary
    Write-Log "Summary: $(Join-Path $OutDir 'summary.txt')"
}
if ($failures.Count -gt 0) { exit 1 }
