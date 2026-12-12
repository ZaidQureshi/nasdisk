<#
.SYNOPSIS
    Sets up a nasdisk drive for daily use: a new zvol and iSCSI target on
    the TrueNAS, a cache file on this PC, the service nasdisk-<Name>, and an
    NTFS volume with a fixed drive letter.

.DESCRIPTION
    Must run elevated. Written for Windows PowerShell 5.1.

    Checks first, changing nothing: the service does not exist yet, the
    drive letter is free, the cache fits on its drive with -MinFreeAfterCache
    to spare, -RemoveCache is not in use, midclt works on the NAS over SSH,
    and the NAS has the -TemplateTarget whose iSCSI settings are copied.

    On the NAS (midclt over SSH as -NasSsh):
    1. Creates the sparse zvol <NasParent>/<Name> of -VolumeSize, with 64K
       blocks (compression and sync inherited from its parent).
    2. Creates a DISK extent and the iSCSI target nasdisk-<Name> with it as
       LUN 0, with the template target's portal, initiator group, CHAP and
       allowed networks, and its extent's block size and settings.
    Objects that already exist under these names are checked and reused, so
    the script can run again after a failure.

    On this PC:
    3. Deletes -RemoveCache, a cache file no longer needed, if given.
    4. Logs in to the new target (not persistently: the service logs in
       itself at boot) and checks the new disk: iSCSI, its size, and the
       LUN's serial number.
    5. Writes <ConfigDir>\<Name>.conf, makes the loopback CHAP secret,
       FORMATS THE NEW NAS VOLUME FOR NASDISK (refused if it already holds a
       nasdisk volume, unless -Reformat), and creates the cache file
       (-CacheSize, with a write log of -LogSize).
    6. INSTALLS THE SERVICE nasdisk-<Name> (automatic start; nasdisk.exe is
       copied to %ProgramFiles%\nasdisk) and starts it, then makes one NTFS
       volume with 16 KiB clusters on the drive, labelled -Label, as
       -Letter.

    With -CheckOnly it stops after the checks and reading the NAS's
    settings, changing nothing.

    Results: log.txt and summary.txt in -OutDir (by default
    target\setup\<Name>-<time> in this repository).

    The NAS settings (-NasSsh, -NasPortal, -NasUser, -NasParent and
    -TemplateTarget) have no built-in defaults. Pass them, or keep them in
    scripts\trial.local.psd1 (git-ignored; see trial.local.example.psd1),
    where the trial scripts find theirs: there -TemplateTarget is the name
    part of NasTarget (the test target), and NasParent is a key of its own.

.EXAMPLE
    .\setup-drive.ps1 -Name games -Letter G -RemoveCache C:\ProgramData\nasdisk\trial-cache.bin
.EXAMPLE
    .\setup-drive.ps1 -Name games -Letter G -NasSsh admin@192.0.2.10 -NasPortal 192.0.2.10 -NasUser mypc -NasParent tank/nasdisk -TemplateTarget nasdisk-test -CheckOnly
#>
[CmdletBinding()]
param(
    [string]$Name = 'games',
    [string]$Letter = 'G',
    [string]$Label = 'Games',
    [string]$VolumeSize = '8T',
    [string]$CacheSize = '32G',
    [string]$LogSize = '8G',
    # A cache file to delete first, to make room (such as a trial's).
    [string]$RemoveCache,
    [long]$MinFreeAfterCache = 15GB,
    # Default: the release build of the worktree this script is in.
    [string]$Nasdisk,
    [string]$ConfigDir = "$env:ProgramData\nasdisk",
    [string]$OutDir,

    # The NAS (see the description for their defaults). An SSH login on the
    # NAS that may run midclt.
    [string]$NasSsh,
    # The NAS's iSCSI portal address.
    [string]$NasPortal,
    [int]$NasPort = 3260,
    # The dataset under which the zvol <NasParent>/<Name> is made.
    [string]$NasParent,
    # The existing target whose iSCSI settings the new one copies.
    [string]$TemplateTarget,
    # The CHAP user name the NAS expects from this PC.
    [string]$NasUser,
    [string]$NasChapFile = "$env:USERPROFILE\.nasdisk\nas-chap.txt",

    # Format the NAS volume even if it already holds a nasdisk volume.
    [switch]$Reformat,
    # Only the checks and the NAS's settings, changing nothing (needs no
    # elevation).
    [switch]$CheckOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Defaults that use $PSScriptRoot are set here, not in param() (see
# trial-service.ps1).
if (-not $Nasdisk) { $Nasdisk = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\target\release\nasdisk.exe')) }
if (-not $OutDir) {
    $OutDir = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot "..\target\setup\$Name-$(Get-Date -Format 'yyyyMMdd-HHmmss')"))
}

# A NAS setting from scripts\trial.local.psd1, through trial-defaults.ps1
# ($null if either is missing or the file lacks it).
function Get-LocalDefault([string]$Key) {
    $f = Join-Path $PSScriptRoot 'trial-defaults.ps1'
    if (-not (Test-Path -LiteralPath $f)) { return $null }
    return (& $f $Key)
}
if (-not $NasSsh) { $NasSsh = Get-LocalDefault 'NasSsh' }
if (-not $NasPortal) { $NasPortal = Get-LocalDefault 'NasPortal' }
if (-not $NasUser) { $NasUser = Get-LocalDefault 'NasUser' }
if (-not $NasParent) { $NasParent = Get-LocalDefault 'NasParent' }
if (-not $TemplateTarget) {
    $tplIqn = [string](Get-LocalDefault 'NasTarget')
    if ($tplIqn) { $TemplateTarget = $tplIqn.Substring($tplIqn.LastIndexOf(':') + 1) }
}
$missing = @(foreach ($k in @('NasSsh', 'NasPortal', 'NasUser', 'NasParent', 'TemplateTarget')) {
        if (-not (Get-Variable -Name $k -ValueOnly)) { "-$k" }
    })
if ($missing.Count -gt 0) {
    throw ('No value for {0}: pass it, or set it in {1} (see trial.local.example.psd1 and this script''s help)' -f
        ($missing -join ', '), (Join-Path $PSScriptRoot 'trial.local.psd1'))
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $CheckOnly -and -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script elevated (as administrator).'
}
if (-not (Test-Path -LiteralPath $Nasdisk)) { throw "Not found: $Nasdisk" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$results = New-Object System.Collections.Generic.List[object]
$notes = New-Object System.Collections.Generic.List[string]
$failures = New-Object System.Collections.Generic.List[string]

$ConfPath = Join-Path $ConfigDir "$Name.conf"
$CachePath = Join-Path $ConfigDir "$Name-cache.bin"
$LoopChapFile = Join-Path $ConfigDir "$Name-chap.txt"
$StatusPath = Join-Path $ConfigDir "$Name.status"
$ServiceLog = Join-Path $ConfigDir "$Name.log"
$ServiceName = "nasdisk-$Name"
$LoopIqn = "iqn.2026-12.local.nasdisk:$Name"
$Zvol = "$NasParent/$Name"
$TargetName = "nasdisk-$Name"
$NasTarget = $null
$NasSerial = $null
$NasSizeBytes = 0L
$script:Midclt = $null
$script:Drive = $null
$script:Installed = $false

. (Join-Path $PSScriptRoot 'trial-common.ps1')

# --------------------------------------------------------------- the NAS --

# Runs a shell script on the NAS over SSH, base64-encoded so that Windows
# PowerShell's quoting of native arguments cannot mangle it.
function Invoke-NasShell([string]$Script) {
    $text = "PATH=`$PATH:/usr/bin:/usr/sbin:/usr/local/bin`n$Script`n"
    $b64 = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($text))
    return Invoke-Native 'ssh.exe' @('-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', '-o', 'ServerAliveInterval=5',
        '-o', 'ServerAliveCountMax=6', $NasSsh, "echo $b64 | base64 -d | sh")
}

function ConvertTo-ShArg([string]$s) { return "'" + ($s -replace "'", "'\''") + "'" }

# Calls a middleware method with midclt on the NAS and returns its result
# (parsed JSON, a number, $true/$false, or the text). Throws if the call
# fails.
function Invoke-NasCall([string]$Method, [string[]]$CallArgs = @(), [int]$TimeoutSec = 120, [switch]$Quiet) {
    $quoted = @($CallArgs | ForEach-Object { ConvertTo-ShArg $_ })
    if (-not $Quiet) { Write-Log ('NAS: midclt call {0} {1}' -f $Method, ($CallArgs -join ' ')) }
    $r = Invoke-NasShell ('timeout {0} {1} call {2} {3}' -f $TimeoutSec, $script:Midclt, $Method, ($quoted -join ' '))
    if ($r.ExitCode -ne 0) {
        foreach ($l in $r.Output) { Write-Log "  $l" }
        throw "midclt call $Method failed on the NAS (exit $($r.ExitCode)): $((@($r.Output) | Select-Object -Last 3) -join ' ')"
    }
    $last = @($r.Output | Where-Object { $_ -match '\S' } | Select-Object -Last 1)
    if ($last.Count -eq 0) { return $null }
    $t = $last[0].Trim()
    if ($t -ceq 'True') { return $true }
    if ($t -ceq 'False') { return $false }
    if ($t -match '^-?\d+$') { return [long]$t }
    if ($t -match '^(\{|\[|null$)') { return (ConvertFrom-Json -InputObject $t) }
    return $t
}

# The first object a query method returns for "$Field = $Value", or $null.
function Get-NasOne([string]$Method, [string]$Field, $Value) {
    $filter = '[["{0}", "=", {1}]]' -f $Field, (ConvertTo-Json -Compress -InputObject $Value)
    $v = Invoke-NasCall $Method @($filter) -Quiet
    foreach ($o in @($v)) { if ($null -ne $o) { return $o } }
    return $null
}

# A property of an object from midclt, or $null if it has none (strict
# mode throws on a missing property).
function Get-Prop($Obj, [string]$Prop) {
    if ($null -eq $Obj) { return $null }
    $p = $Obj.PSObject.Properties[$Prop]
    if ($p) { return $p.Value }
    return $null
}

# A ZFS property as the middleware reports it ({parsed, rawvalue, value}),
# as its parsed value when it has one.
function Get-ZfsProp($Dataset, [string]$Prop) {
    $p = Get-Prop $Dataset $Prop
    if ($null -eq $p) { return $null }
    $parsed = Get-Prop $p 'parsed'
    if ($null -ne $parsed) { return $parsed }
    return Get-Prop $p 'value'
}

function Initialize-Midclt {
    foreach ($m in @('midclt', 'sudo -n midclt')) {
        $r = Invoke-NasShell "timeout 60 $m call system.version"
        $last = @($r.Output | Where-Object { $_ -match '\S' } | Select-Object -Last 1)
        if ($r.ExitCode -eq 0 -and $last.Count -eq 1) {
            $script:Midclt = $m
            Add-Note "NAS: $($last[0].Trim()); midclt runs as '$m' over SSH as $NasSsh"
            return
        }
        Write-Log ("NAS: '{0} call system.version' failed (exit {1}): {2}" -f $m, $r.ExitCode, (@($r.Output | Select-Object -Last 2) -join ' '))
    }
    throw "midclt does not work over SSH as $NasSsh, with or without sudo -n"
}

# Logs in to the new target (not persistently: the service logs in itself
# at boot), trying for a minute, since the NAS may take a moment to offer
# it; returns its disk once checked.
function Connect-NasTarget {
    $chap = @{ AuthenticationType = 'ONEWAYCHAP'; ChapUsername = $NasUser; ChapSecret = (Get-Content -LiteralPath $NasChapFile -Raw).Trim() }
    for ($try = 1; @(Get-ConnectedSession $NasTarget).Count -eq 0; $try++) {
        try {
            $portal = @(Get-IscsiTargetPortal -ErrorAction SilentlyContinue | Where-Object { $_.TargetPortalAddress -eq $NasPortal })
            if ($portal.Count -eq 0) {
                try {
                    New-IscsiTargetPortal -TargetPortalAddress $NasPortal -TargetPortalPortNumber $NasPort | Out-Null
                } catch {
                    New-IscsiTargetPortal -TargetPortalAddress $NasPortal -TargetPortalPortNumber $NasPort @chap | Out-Null
                }
            } else {
                $portal | Update-IscsiTargetPortal | Out-Null
            }
            Connect-IscsiTarget -NodeAddress $NasTarget -TargetPortalAddress $NasPortal -TargetPortalPortNumber $NasPort `
                -IsPersistent $false @chap | Out-Null
        } catch {
            if ($try -ge 12) { throw "Cannot log in to ${NasTarget}: $($_.Exception.Message)" }
            Write-Log "Login to $NasTarget not possible yet ($($_.Exception.Message)); trying again in 5 s"
            Start-Sleep -Seconds 5
        }
    }
    $s = @(Get-ConnectedSession $NasTarget)
    return Get-CheckedDisk -Session $s[0] -SizeBytes $NasSizeBytes -Serial $NasSerial -Vendor ''
}

# ------------------------------------------------------------ the service --

function Read-Status {
    $map = @{}
    $text = ''
    for ($i = 0; $i -lt 5; $i++) {
        try { $text = Read-SharedText $StatusPath; break } catch { Start-Sleep -Milliseconds 100 }
    }
    foreach ($l in ($text -split "`r?`n")) {
        $at = $l.IndexOf(' = ')
        if ($l.TrimStart().StartsWith('#') -or $at -lt 1) { continue }
        $map[$l.Substring(0, $at).Trim()] = $l.Substring($at + 3).Trim()
    }
    return $map
}

function Get-ServicePid {
    $s = Get-CimInstance Win32_Service -Filter "Name='$ServiceName'" -ErrorAction SilentlyContinue
    if ($s) { return [int]$s.ProcessId }
    return 0
}

# Waits until the service serves the drive with the initiator logged in.
function Wait-Serving([int]$TimeoutSec) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $st = @{}
    while ($sw.Elapsed.TotalSeconds -lt $TimeoutSec) {
        $svcPid = Get-ServicePid
        $st = Read-Status
        if ($svcPid -ne 0 -and [string]$st['pid'] -eq "$svcPid" -and $st['state'] -eq 'serving' -and
            ([string]$st['drive']) -like 'logged in, disk *') {
            return $st
        }
        Start-Sleep -Milliseconds 250
    }
    throw ('The service did not serve the drive within {0} s (status: state {1}, drive {2}, error {3})' -f
        $TimeoutSec, $st['state'], $st['drive'], $st['error'])
}

# The drive's serial number, from the service's newest "serving" line.
function Get-DriveSerial {
    $m = [regex]::Matches((Read-SharedText $ServiceLog), 'serving \S+ \(serial (NASDISK[0-9A-F]+)\)')
    if ($m.Count -eq 0) { throw 'The service log does not say the drive serial number' }
    return $m[$m.Count - 1].Groups[1].Value
}

function Write-Summary {
    $lines = @("nasdisk drive setup '$Name' $(Get-Date -Format s)", '') + @($notes)
    if ($failures.Count -gt 0) { $lines += @('', 'FAILED:') + @($failures) }
    Set-Content -LiteralPath (Join-Path $OutDir 'summary.txt') -Value $lines -Encoding UTF8
}

# ------------------------------------------------------------------ main --

try {
    Write-Log "nasdisk drive setup '$Name', results in $OutDir"
    Disable-QuickEdit
    Add-Note ('nasdisk: ' + ((Invoke-Native $Nasdisk @('--version')).Output -join ' ') + " ($Nasdisk)")
    $repo = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $Nasdisk))
    try { Add-Note ('nasdisk commit: ' + ((Invoke-Native 'git.exe' @('-C', $repo, 'log', '-1', '--format=%h %s')).Output -join ' ')) } catch { }
    $sig = Get-AuthenticodeSignature -FilePath $Nasdisk
    $signer = if ($sig.SignerCertificate) { $sig.SignerCertificate.GetNameInfo('SimpleName', $false) } else { 'none' }
    Add-Note "Signature: $($sig.Status), signer $signer"
    Write-Log ('PowerShell {0}, Windows {1}' -f $PSVersionTable.PSVersion, [Environment]::OSVersion.Version)

    # 0. Checks before anything is changed.
    if ($Letter -notmatch '^[A-Za-z]:?$') { throw "-Letter must be a drive letter, not '$Letter'" }
    $Letter = $Letter.Substring(0, 1).ToUpper()
    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        throw "The service $ServiceName exists already: this drive is set up (nasdisk status -c $ConfPath)"
    }
    if ((Test-Path -LiteralPath "${Letter}:\") -or
        @(Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='${Letter}:'" -ErrorAction SilentlyContinue).Count -gt 0 -or
        @(Get-Partition -ErrorAction SilentlyContinue | Where-Object { [string]$_.DriveLetter -eq $Letter }).Count -gt 0) {
        throw "Drive letter ${Letter}: is in use"
    }
    if (-not (Test-Path -LiteralPath $NasChapFile)) { throw "NAS CHAP secret file not found: $NasChapFile" }
    $volBytes = ConvertFrom-Size $VolumeSize
    if ($volBytes % 64KB -ne 0) { throw "-VolumeSize must be a multiple of 64 KiB" }
    $cacheBytes = ConvertFrom-Size $CacheSize
    $free = (Get-PSDrive -Name ($ConfigDir.Substring(0, 1))).Free
    if ($RemoveCache) {
        if ([IO.Path]::GetFullPath($RemoveCache) -eq [IO.Path]::GetFullPath($CachePath)) { throw '-RemoveCache is the new cache itself' }
        if ((Test-Path -LiteralPath $RemoveCache) -and $CheckOnly) {
            Add-Note "Check only: not testing whether $RemoveCache is in use"
            $free += (Get-Item -LiteralPath $RemoveCache).Length
        } elseif (Test-Path -LiteralPath $RemoveCache) {
            # Refuse now, before the NAS is changed, if something still has
            # it open (a serve or a service using it).
            try {
                $fs = [IO.File]::Open($RemoveCache, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
                $fs.Dispose()
            } catch {
                throw "Cannot delete ${RemoveCache}: it is in use ($($_.Exception.Message))"
            }
            $free += (Get-Item -LiteralPath $RemoveCache).Length
        }
    }
    if (Test-Path -LiteralPath $CachePath) { $free += (Get-Item -LiteralPath $CachePath).Length }
    if ($free - $cacheBytes -lt $MinFreeAfterCache) {
        throw "Not enough room for a $CacheSize cache: $(Format-GiB $free) free, and $(Format-GiB $MinFreeAfterCache) must stay free"
    }
    Add-Note ('Room for the cache: {0} free once it is made' -f (Format-GiB ($free - $cacheBytes)))

    Initialize-Midclt
    $tpl = Get-NasOne 'iscsi.target.query' 'name' $TemplateTarget
    if (-not $tpl) { throw "The NAS has no iSCSI target $TemplateTarget to copy settings from" }
    $tplTe = Get-NasOne 'iscsi.targetextent.query' 'target' $tpl.id
    if (-not $tplTe) { throw "The NAS's target $TemplateTarget has no LUN" }
    $tplExt = Get-NasOne 'iscsi.extent.query' 'id' $tplTe.extent
    if (-not $tplExt) { throw "The NAS's target $TemplateTarget has no extent" }
    $groups = @(Get-Prop $tpl 'groups')
    $networks = @(Get-Prop $tpl 'auth_networks')
    Add-Note ('NAS template {0}: groups {1}; allowed networks {2}; extent block size {3}, rpm {4}' -f $TemplateTarget,
        (ConvertTo-Json -Compress -Depth 4 -InputObject $groups), ($networks -join ', '), (Get-Prop $tplExt 'blocksize'),
        (Get-Prop $tplExt 'rpm'))
    if ($groups.Count -eq 0) { throw "The template target $TemplateTarget has no portal group" }
    $global = Invoke-NasCall 'iscsi.global.config' -Quiet
    $NasTarget = '{0}:{1}' -f (Get-Prop $global 'basename'), $TargetName
    $NasSizeBytes = $volBytes

    # 1. The zvol.
    $ds = Get-NasOne 'pool.dataset.query' 'id' $Zvol
    if ($CheckOnly) {
        $have = @()
        if ($ds) { $have += "zvol $Zvol" }
        if (Get-NasOne 'iscsi.extent.query' 'name' $TargetName) { $have += "extent $TargetName" }
        if (Get-NasOne 'iscsi.target.query' 'name' $TargetName) { $have += "target $TargetName" }
        if (-not (Get-NasOne 'pool.dataset.query' 'id' $NasParent)) { throw "The NAS has no dataset $NasParent" }
        $what = if ($have.Count -gt 0) { 'has already: ' + ($have -join ', ') } else { 'has none of them yet' }
        Add-Note "Check only: the NAS $what. A run would make the sparse zvol $Zvol ($VolumeSize, 64K blocks) and the target $NasTarget with it as LUN 0, then set up ${Letter}: on this PC. Nothing was changed."
        return
    }
    if ($ds) {
        $type = Get-Prop $ds 'type'
        $size = Get-ZfsProp $ds 'volsize'
        if ($type -ne 'VOLUME' -or [long]$size -ne $volBytes) {
            throw "The NAS has $Zvol already, but it is not a $VolumeSize volume (type $type, size $size)"
        }
        Add-Note "NAS: $Zvol exists already ($VolumeSize); reusing it"
    } else {
        if (-not (Get-NasOne 'pool.dataset.query' 'id' $NasParent)) { throw "The NAS has no dataset $NasParent" }
        $body = [ordered]@{ name = $Zvol; type = 'VOLUME'; volsize = $volBytes; volblocksize = '64K'; sparse = $true }
        $null = Invoke-NasCall 'pool.dataset.create' @((ConvertTo-Json -Compress -InputObject $body))
        Add-Note "NAS: made the sparse zvol $Zvol ($VolumeSize, 64K blocks)"
    }
    $zr = Invoke-NasShell "zfs get -H -o property,value volsize,volblocksize,refreservation,compression,sync,used $Zvol"
    Add-Note ('NAS: ' + ((@($zr.Output | Where-Object { $_ -match '\S' }) | ForEach-Object { ($_ -split "`t") -join ' ' }) -join ', '))

    # 2. The extent, the target and its LUN.
    $disk = "zvol/$Zvol"
    $ext = Get-NasOne 'iscsi.extent.query' 'name' $TargetName
    if ($ext) {
        if ((Get-Prop $ext 'disk') -ne $disk) { throw "The NAS has an extent $TargetName already, for $(Get-Prop $ext 'disk'), not $disk" }
        Add-Note "NAS: extent $TargetName exists already; reusing it"
    } else {
        $body = [ordered]@{ name = $TargetName; type = 'DISK'; disk = $disk; comment = "nasdisk drive $Name"; enabled = $true; ro = $false }
        foreach ($k in @('blocksize', 'pblocksize', 'insecure_tpc', 'xen', 'rpm', 'avail_threshold')) {
            if ($tplExt.PSObject.Properties[$k]) { $body[$k] = $tplExt.$k }
        }
        $ext = Invoke-NasCall 'iscsi.extent.create' @((ConvertTo-Json -Compress -Depth 4 -InputObject $body))
        Add-Note "NAS: made the extent $TargetName for $disk"
    }
    $NasSerial = [string](Get-Prop $ext 'serial')
    if (-not $NasSerial) { throw "The extent $TargetName has no serial number" }
    $tgt = Get-NasOne 'iscsi.target.query' 'name' $TargetName
    if ($tgt) {
        Add-Note "NAS: target $TargetName exists already; reusing it"
    } else {
        $body = [ordered]@{ name = $TargetName; alias = "nasdisk $Name"; mode = (Get-Prop $tpl 'mode'); groups = $groups
            auth_networks = $networks }
        $tgt = Invoke-NasCall 'iscsi.target.create' @((ConvertTo-Json -Compress -Depth 6 -InputObject $body))
        Add-Note "NAS: made the target $NasTarget"
    }
    $te = Get-NasOne 'iscsi.targetextent.query' 'target' $tgt.id
    if ($te) {
        if ($te.extent -ne $ext.id) { throw "The NAS's target $TargetName has another extent (id $($te.extent)) as its LUN" }
        Add-Note "NAS: the extent is LUN $($te.lunid) of the target already"
    } else {
        $body = [ordered]@{ target = $tgt.id; extent = $ext.id; lunid = 0 }
        $null = Invoke-NasCall 'iscsi.targetextent.create' @((ConvertTo-Json -Compress -InputObject $body))
        Add-Note "NAS: the extent is LUN 0 of $TargetName (serial $NasSerial)"
    }

    # 3. The old cache file.
    if ($RemoveCache -and (Test-Path -LiteralPath $RemoveCache)) {
        $len = (Get-Item -LiteralPath $RemoveCache).Length
        Remove-Item -LiteralPath $RemoveCache -Force
        Add-Note "Deleted $RemoveCache ($(Format-GiB $len))"
    }

    # 4. Log in to the new LUN.
    $nasLun = Connect-NasTarget
    Add-Note "Logged in to $NasTarget (not persistently): disk $($nasLun.Number), $(Format-GiB $nasLun.Size), serial $NasSerial"
    $null = Invoke-Nasdisk @('list-disks')

    # 5. Configuration, secret, format, cache.
    New-Item -ItemType Directory -Force -Path $ConfigDir | Out-Null
    if (Test-Path -LiteralPath $ConfPath) { Add-Note "Replacing $ConfPath (left by an earlier run)" }
    Set-Content -LiteralPath $ConfPath -Encoding ASCII -Value @(
        "# nasdisk drive '$Name', written by setup-drive.ps1 on $(Get-Date -Format s)",
        "name = $Name",
        "nas_serial = $NasSerial",
        "cache_path = $CachePath",
        "cache_size = $CacheSize",
        "log_size = $LogSize",
        'chap_user = nasdisk',
        "chap_secret_file = $LoopChapFile",
        '# The NAS login the service makes itself at boot.',
        "nas_target = $NasTarget",
        "nas_portal = ${NasPortal}:$NasPort",
        "nas_chap_user = $NasUser",
        "nas_chap_secret_file = $NasChapFile"
    )
    Copy-Item -LiteralPath $ConfPath -Destination (Join-Path $OutDir "$Name.conf") -Force
    $null = Invoke-Nasdisk @('chap-create', '-c', $ConfPath)
    $info = (Invoke-Nasdisk @('image-info', '-c', $ConfPath)).Output -join "`n"
    if ($info -notmatch 'blank \(not formatted\)') {
        if (-not $Reformat) { throw "The NAS volume holds a nasdisk volume already; nothing was formatted (-Reformat formats it anyway)" }
        Add-Note 'The NAS volume held a nasdisk volume already; formatting it again (-Reformat)'
    }
    Add-Note "Formatting the NAS volume (disk $($nasLun.Number), serial $NasSerial) for nasdisk"
    $null = Invoke-Nasdisk @('image-format', '-c', $ConfPath, '--yes-destroy-data', '--label', $Name)
    $info = (Invoke-Nasdisk @('image-info', '-c', $ConfPath)).Output -join "`n"
    $m = [regex]::Match($info, 'virtual disk:\s+.*\((\d+) bytes\)')
    if (-not $m.Success) { throw 'image-info does not show the virtual disk size' }
    $VirtualBytes = [long]$m.Groups[1].Value
    $create = @('cache-create', '-c', $ConfPath)
    if (Test-Path -LiteralPath $CachePath) { $create += '--replace' }
    $null = Invoke-Nasdisk $create
    $ci = Invoke-Nasdisk @('cache-info', '-c', $ConfPath)
    if (-not ($ci.Output -match 'writes:\s+write-back')) { throw 'The new cache is not in write-back mode' }
    Add-Note "Cache $CachePath ($CacheSize, write log $LogSize)"

    # 6. The service and the volume.
    $t = Get-Date
    $script:Installed = $true
    $null = Invoke-Nasdisk @('service', 'install', '-c', $ConfPath, '--start')
    $st = Wait-Serving 120
    Add-Note ('Installed and started {0} in {1:N1} s; drive: {2}' -f $ServiceName, ((Get-Date) - $t).TotalSeconds, $st['drive'])
    $svc = Get-CimInstance Win32_Service -Filter "Name='$ServiceName'"
    Add-Note ('Service {0}: start {1}, account {2}, path {3}' -f $ServiceName, $svc.StartMode, $svc.StartName, $svc.PathName)
    $s = @(Get-ConnectedSession $LoopIqn)
    if ($s.Count -eq 0) { throw "The initiator has no session to $LoopIqn" }
    $d = Get-CheckedDisk -Session $s[0] -SizeBytes $VirtualBytes -Serial (Get-DriveSerial) -Vendor 'NASDISK'
    for ($i = 0; $i -lt 40 -and ($d.IsOffline -or $d.IsReadOnly); $i++) {
        Start-Sleep -Milliseconds 250
        $d = Get-Disk -Number $d.Number
    }
    if ($d.IsOffline -or $d.IsReadOnly) { throw "The drive (disk $($d.Number)) is not online and writable" }
    $n = $d.Number
    if ($d.PartitionStyle -eq 'RAW') {
        Write-Log "Disk $n is new: GPT, one NTFS volume with 16 KiB clusters, '$Label', ${Letter}:"
        Initialize-Disk -Number $n -PartitionStyle GPT
        $p = New-Partition -DiskNumber $n -UseMaximumSize
        # Formatted before it gets a letter, so Explorer does not offer to
        # format a raw volume. The format trims the whole volume, which a
        # fresh zvol answers quickly.
        $t = Get-Date
        Format-Volume -Partition $p -FileSystem NTFS -AllocationUnitSize 16384 -NewFileSystemLabel $Label -Confirm:$false | Out-Null
        Add-Note ('Formatted NTFS in {0:N1} s' -f ((Get-Date) - $t).TotalSeconds)
        # Windows may have given the new volume a letter of its own.
        $p = Get-Partition -DiskNumber $n -PartitionNumber $p.PartitionNumber
        $other = [string]$p.DriveLetter
        if ($other -match '^[A-Z]$' -and $other -ne $Letter) {
            Write-Log "Windows gave the volume ${other}:; moving it to ${Letter}:"
            $p | Remove-PartitionAccessPath -AccessPath "${other}:\"
        }
        if ($other -ne $Letter) { $p | Add-PartitionAccessPath -AccessPath "${Letter}:\" }
    } else {
        throw "Disk $n is not empty (partition style $($d.PartitionStyle)); nothing was formatted"
    }
    $vol = $null
    for ($i = 0; $i -lt 40 -and -not $vol; $i++) {
        $vol = Get-Volume -DriveLetter $Letter -ErrorAction SilentlyContinue
        if (-not $vol) { Start-Sleep -Milliseconds 250 }
    }
    if (-not $vol) { throw "The volume did not appear as ${Letter}:" }
    $script:Drive = $Letter
    $fsi = (Invoke-Native 'fsutil.exe' @('fsinfo', 'ntfsinfo', "${Letter}:")).Output -join ' '
    $cluster = [regex]::Match($fsi, 'Bytes Per Cluster\s*:\s*([\d,]+)').Groups[1].Value
    Add-Note ('Volume {0}: "{1}", {2}, {3} free of {4}, clusters {5} bytes, {6}' -f $Letter, $vol.FileSystemLabel, $vol.FileSystem,
        (Format-GiB $vol.SizeRemaining), (Format-GiB $vol.Size), $cluster, $vol.HealthStatus)
    $r = Invoke-Nasdisk @('status', '-c', $ConfPath)
    foreach ($l in $r.Output) { if ($l -match '^(service|state|nas|drive|log|writeback) = ') { Add-Note "status: $l" } }
    Add-Note "DONE: the drive is ${Letter}: and starts with Windows. nasdisk status -c $ConfPath shows how it is doing."
} catch {
    $failures.Add($_.Exception.Message)
    Write-Log "FAILED: $($_.Exception.Message)"
    Write-Log ($_.ScriptStackTrace)
    if ($script:Installed) {
        Write-Log "The service $ServiceName was installed; it is left as it is (nasdisk service uninstall -c $ConfPath removes it)."
    }
} finally {
    Write-Summary
    Write-Log "Summary: $(Join-Path $OutDir 'summary.txt')"
}
if ($failures.Count -gt 0) { exit 1 }
