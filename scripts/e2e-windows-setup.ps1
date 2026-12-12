<#
.SYNOPSIS
    nasdisk setup and remove end to end on Windows: a drive set up in one
    go, used, unmounted and mounted, removed, and set up again on the same
    volume, with `nasdisk ram-target` standing in for the NAS.

.DESCRIPTION
    The NAS is a RAM disk iSCSI target on the loopback address that needs
    CHAP, with a vendor of its own so that Windows takes it for a NAS disk
    and not for a nasdisk drive. The script checks what the nasdisk app
    relies on: nas-find sees the volume, setup refuses requests it should
    refuse without changing anything, undoes what it did when a step fails,
    makes a drive with an NTFS volume at the letter asked for, drives lists
    it, stop and service start unmount and mount it with its files kept,
    remove writes everything back and deletes what setup made, and setup
    on the same volume again keeps its files.

    Needs administrator rights and the Microsoft iSCSI Initiator. It changes
    the computer: it installs and removes the services nasdisk-e2e and
    nasdisk-e2e-again, copies nasdisk.exe to Program Files\nasdisk, and
    writes to ProgramData\nasdisk. For CI runners and test machines, not a
    PC in use.

.PARAMETER Exe
    nasdisk.exe to test.

.PARAMETER Out
    Folder for the logs and summary.md.
#>
param(
    [Parameter(Mandatory)] [string] $Exe,
    [Parameter(Mandatory)] [string] $Out
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 1

New-Item -ItemType Directory -Force -Path $Out | Out-Null
$Exe = (Resolve-Path $Exe).Path
$Summary = Join-Path $Out 'summary.md'
"## nasdisk setup and remove (Windows)`n`n| result | check | detail |`n|---|---|---|" | Set-Content $Summary
$script:Failed = 0
$script:Runs = 0

function Result([bool] $Ok, [string] $Check, [string] $Detail = '') {
    $r = if ($Ok) { 'PASS' } else { 'FAIL' }
    if (-not $Ok) { $script:Failed++ }
    $d = ($Detail -replace '\|', '/' -replace "`r?`n", ' ').Trim()
    if ($d.Length -gt 300) { $d = $d.Substring(0, 300) + '...' }
    "| $r | $Check | $d |" | Add-Content $Summary
    Write-Host "$r  $Check  $d"
}

# Runs nasdisk with a request on standard input; keeps its output in $Out.
function Invoke-Nasdisk([string] $Name, [string[]] $Arguments, [string] $InputText = '') {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($Exe)
    foreach ($a in $Arguments) { $psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $p = [System.Diagnostics.Process]::Start($psi)
    $stderr = $p.StandardError.ReadToEndAsync()
    if ($InputText) { $p.StandardInput.Write($InputText) }
    $p.StandardInput.Close()
    $stdout = $p.StandardOutput.ReadToEnd()
    $p.WaitForExit()
    $script:Runs++
    $r = [pscustomobject]@{ Code = $p.ExitCode; Out = $stdout; Err = $stderr.Result }
    $log = Join-Path $Out ('{0:d2}-{1}.txt' -f $script:Runs, $Name)
    "> nasdisk $($Arguments -join ' ') (exit $($r.Code))`n$($r.Out)`n--- stderr`n$($r.Err)" | Set-Content $log
    $r
}

# The line a run ended with: "done: ..." or "error: ...".
function Outcome($Run) {
    $m = [regex]::Matches($Run.Out, '(?m)^(done|error): .*$')
    if ($m.Count -gt 0) { $m[$m.Count - 1].Value.Trim() } else { "(no outcome; exit $($Run.Code)) $($Run.Err)".Trim() }
}

function Request([System.Collections.IDictionary] $Pairs) {
    (($Pairs.GetEnumerator() | ForEach-Object { "$($_.Key) = $($_.Value)" }) -join "`n") + "`nend`n"
}

function Wait-Until([scriptblock] $Test, [int] $Seconds) {
    $t = [Diagnostics.Stopwatch]::StartNew()
    while ($t.Elapsed.TotalSeconds -lt $Seconds) {
        if (& $Test) { return $true }
        Start-Sleep -Milliseconds 500
    }
    & $Test
}

function Get-Drives {
    ((Invoke-Nasdisk 'drives' @('drives', '--json')).Out | ConvertFrom-Json).drives
}

$ProgramData = Join-Path $env:ProgramData 'nasdisk'
$Conf = Join-Path $ProgramData 'e2e.conf'
$NasPort = 3270
$NasTarget = 'iqn.2026-12.test.e2e:nas-volume'
$NasSerial = 'E2ENAS0001'
$NasUser = 'e2e-user'
$NasSecret = 'E2eNasSecret42'
$NasSecretFile = Join-Path $Out 'nas-secret.txt'
$NasSecret | Set-Content -Path $NasSecretFile -NoNewline
$nas = $null

try {
    & $Exe --version
    Write-Host (Get-CimInstance Win32_OperatingSystem).Caption

    # Where the cache goes: the suitable local disk with the most room.
    $disks = ((Invoke-Nasdisk 'local-disks' @('local-disks', '--json')).Out | ConvertFrom-Json).disks
    $disks | Format-Table root, file_system, free_bytes, bus, kind, model, unsuitable -AutoSize | Out-String | Write-Host
    $cacheDisk = $disks | Where-Object { -not $_.unsuitable -and $_.free_bytes -gt 8GB } |
        Sort-Object free_bytes -Descending | Select-Object -First 1
    Result ([bool]$cacheDisk) 'local-disks lists a disk for the cache' $(if ($cacheDisk) { "$($cacheDisk.root) ($($cacheDisk.kind))" } else { 'none suitable' })
    if (-not $cacheDisk) { throw 'no local disk can hold the cache' }

    # Two free drive letters.
    $used = (Get-PSDrive -PSProvider FileSystem).Name
    $letters = [char[]]([int][char]'N'..[int][char]'Y') | Where-Object { $used -notcontains [string]$_ } | Select-Object -First 2
    $L1 = "$($letters[0]):"
    $L2 = "$($letters[1]):"

    # The NAS.
    $nas = Start-Process -FilePath $Exe -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $Out 'ram-target.out') -RedirectStandardError (Join-Path $Out 'ram-target.log') `
        -ArgumentList @('ram-target', '--listen', "127.0.0.1:$NasPort", '--size', '6G', '--block-size', '4096',
            '--vendor', 'TESTNAS', '--serial', $NasSerial, '--iqn', $NasTarget,
            '--chap-user', $NasUser, '--chap-secret-file', "`"$NasSecretFile`"")
    $up = Wait-Until { (Get-Content (Join-Path $Out 'ram-target.log') -Raw -ErrorAction SilentlyContinue) -match 'serving a' } 15
    Result $up 'the stand-in NAS serves'
    if (-not $up) { throw 'ram-target did not start' }

    # nas-find, as the app runs it (no administrator rights needed).
    $r = Invoke-Nasdisk 'nas-find' @('nas-find', '--portal', "127.0.0.1:$NasPort", '--chap-user', $NasUser, '--json') "$NasSecret`n"
    $vol = if ($r.Code -eq 0) { ($r.Out | ConvertFrom-Json).volumes | Where-Object { $_.target -eq $NasTarget } } else { $null }
    Result ($vol -and $vol.serial -eq $NasSerial -and $vol.contents.kind -eq 'blank') 'nas-find shows the blank volume' $(if ($vol) { "$($vol.serial) $($vol.contents.kind) $($vol.size_bytes)" } else { "$($r.Out) $($r.Err)" })

    $req = [ordered]@{
        name            = 'e2e'
        nas_portal      = "127.0.0.1:$NasPort"
        nas_target      = $NasTarget
        nas_serial      = $NasSerial
        nas_chap_user   = $NasUser
        nas_chap_secret = $NasSecret
        cache_dir       = $cacheDisk.root
        cache_size      = '2G'
        log_size        = '256M'
        format          = 'yes'
        mount_at        = $L1
        label           = 'E2E Drive'
    }
    function With([hashtable] $Changes) {
        $c = [ordered]@{}
        foreach ($k in $req.Keys) { $c[$k] = $req[$k] }
        foreach ($k in $Changes.Keys) { if ($null -eq $Changes[$k]) { $c.Remove($k) } else { $c[$k] = $Changes[$k] } }
        $c
    }

    # A step that fails is undone: a wrong CHAP secret fails at the login.
    $r = Invoke-Nasdisk 'setup-wrong-secret' @('setup') (Request (With @{ nas_chap_secret = 'WrongSecret123' }))
    $left = @($Conf, (Join-Path $ProgramData 'e2e-nas-chap.txt')) | Where-Object { Test-Path $_ }
    $session = Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $NasTarget }
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'log in' -and -not $left -and -not $session) 'a setup that fails is undone' "$(Outcome $r); left: $($left -join ', ')"

    # Refused before anything changes.
    $r = Invoke-Nasdisk 'setup-bad-name' @('setup') (Request (With @{ name = 'my drive' }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'drive name') 'a bad name is refused' (Outcome $r)
    $r = Invoke-Nasdisk 'setup-blank-no-format' @('setup') (Request (With @{ format = 'no' }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'needs format = yes' -and -not (Test-Path $Conf)) 'a blank volume needs format = yes' (Outcome $r)

    # The drive.
    $t = [Diagnostics.Stopwatch]::StartNew()
    $r = Invoke-Nasdisk 'setup' @('setup') (Request $req)
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ') 'setup makes a new drive' ("{0} ({1:n0} s)" -f (Outcome $r), $t.Elapsed.TotalSeconds)
    $steps = [regex]::Matches($r.Out, '(?m)^step: (.*)$') | ForEach-Object { $_.Groups[1].Value.Trim() }
    Write-Host ("steps: " + ($steps -join ' / '))
    $v = Get-Volume -DriveLetter $L1[0] -ErrorAction SilentlyContinue
    Result ($v -and $v.FileSystem -eq 'NTFS' -and $v.FileSystemLabel -eq 'E2E Drive' -and $v.AllocationUnitSize -eq 16384) "an NTFS volume is at $L1" $(if ($v) { "$($v.FileSystem) '$($v.FileSystemLabel)' $($v.AllocationUnitSize) $($v.Size)" } else { 'no volume' })
    $d = Get-Drives | Where-Object { $_.name -eq 'e2e' }
    $at = if ($d) { @($d.volumes | ForEach-Object { $_.at }) -join ', ' } else { '' }
    Result ($d -and $d.service_state -eq 'running' -and $d.start_at_boot -eq $true -and $at -match "^$L1") 'drives lists it, running, mounted at startup' "$($d.service_state) at_boot=$($d.start_at_boot) at=$at"
    Result ((Get-Service MSiSCSI).StartType -eq 'Automatic') 'the iSCSI Initiator service starts at boot' (Get-Service MSiSCSI).StartType
    $acl = (Get-Acl (Join-Path $ProgramData 'e2e-nas-chap.txt')).Access | ForEach-Object { $_.IdentityReference.Value }
    Result (-not ($acl -match 'Users|Everyone|Authenticated')) 'the NAS secret file is for administrators only' ($acl -join ', ')

    # Files on it survive an unmount and a mount (what the app's buttons do).
    $data = [byte[]]::new(48MB)
    [System.Random]::new(7).NextBytes($data)
    $file = "$L1\e2e.bin"
    [IO.File]::WriteAllBytes($file, $data)
    $hash = (Get-FileHash $file).Hash
    $r = Invoke-Nasdisk 'stop' @('stop', '-c', $Conf)
    Result ($r.Code -eq 0 -and -not (Test-Path "$L1\")) 'stop unmounts it' "exit $($r.Code)"
    $r = Invoke-Nasdisk 'start' @('service', 'start', '-c', $Conf)
    $back = Wait-Until { Test-Path $file } 60
    Result ($r.Code -eq 0 -and $back -and (Get-FileHash $file).Hash -eq $hash) 'service start mounts it again, with the file' "exit $($r.Code)"

    # Refused while the drive exists, and nothing changes.
    $r = Invoke-Nasdisk 'setup-same-name' @('setup') (Request $req)
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'already') 'a second drive of the same name is refused' (Outcome $r)
    $r = Invoke-Nasdisk 'setup-same-volume' @('setup') (Request (With @{ name = 'e2e-other'; mount_at = $L2 }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'uses this volume' -and -not (Test-Path (Join-Path $ProgramData 'e2e-other.conf'))) 'a second drive on the same volume is refused' (Outcome $r)
    $r = Invoke-Nasdisk 'setup-letter-in-use' @('setup') (Request (With @{ name = 'e2e-other'; nas_serial = 'NOSUCHDISK'; mount_at = $L1 }))
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'in use') 'a letter in use is refused' (Outcome $r)

    # Remove: everything is written back, and what setup made is gone.
    $cachePath = ((Get-Content $Conf | Where-Object { $_ -like 'cache_path = *' } | Select-Object -First 1) -replace '^cache_path = ', '').Trim()
    Copy-Item (Join-Path $ProgramData 'e2e.log') $Out -ErrorAction SilentlyContinue
    $r = Invoke-Nasdisk 'remove' @('remove') "name = e2e`nend`n"
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ') 'remove takes the drive away' (Outcome $r)
    $svc = Get-Service 'nasdisk-e2e' -ErrorAction SilentlyContinue
    $left = @($Conf, $cachePath, (Join-Path $ProgramData 'e2e-chap.txt'), (Join-Path $ProgramData 'e2e-nas-chap.txt'), (Join-Path $ProgramData 'e2e.status')) | Where-Object { Test-Path $_ }
    Result (-not $svc -and -not $left -and -not (Test-Path "$L1\")) 'its service, cache, settings and letter are gone' "left: $($left -join ', ')"
    $session = Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $NasTarget }
    Result (-not $session) 'it is logged out of the NAS' ''
    $r = Invoke-Nasdisk 'remove-again' @('remove') "name = e2e`nend`n"
    Result ($r.Code -ne 0 -and (Outcome $r) -match 'no drive called') 'removing it twice is refused' (Outcome $r)

    # The same volume again, kept as it is: the file is still there.
    $r = Invoke-Nasdisk 'nas-find-again' @('nas-find', '--portal', "127.0.0.1:$NasPort", '--chap-user', $NasUser, '--json') "$NasSecret`n"
    $vol = if ($r.Code -eq 0) { ($r.Out | ConvertFrom-Json).volumes | Where-Object { $_.target -eq $NasTarget } } else { $null }
    Result ($vol -and $vol.contents.kind -eq 'nasdisk' -and -not $vol.contents.dirty) 'nas-find shows a clean nasdisk volume' $(if ($vol) { $vol.contents | ConvertTo-Json -Compress } else { $r.Err })
    $again = With @{ name = 'e2e-again'; format = 'no'; mount_at = $L2; log_size = $null; label = $null; at_startup = 'no' }
    $r = Invoke-Nasdisk 'setup-again' @('setup') (Request $again)
    Result ($r.Code -eq 0 -and (Outcome $r) -match '^done: ') 'setup on the same volume keeps it' (Outcome $r)
    $file2 = "$L2\e2e.bin"
    $found = Wait-Until { Test-Path $file2 } 30
    Result ($found -and (Get-FileHash $file2).Hash -eq $hash) "the file is there at $L2" ''
    $d = Get-Drives | Where-Object { $_.name -eq 'e2e-again' }
    Result ($d -and $d.start_at_boot -eq $false) 'at_startup = no: it mounts only when asked' "at_boot=$(if ($d) { $d.start_at_boot })"
    Copy-Item (Join-Path $ProgramData 'e2e-again.log') $Out -ErrorAction SilentlyContinue
    $r = Invoke-Nasdisk 'remove-keep-cache' @('remove') "name = e2e-again`ndelete_cache = no`nend`n"
    $cache2 = Join-Path $(if ($cacheDisk.root.TrimEnd('\') -eq $env:SystemDrive) { $ProgramData } else { Join-Path $cacheDisk.root 'nasdisk' }) 'e2e-again-cache.bin'
    Result ($r.Code -eq 0 -and (Test-Path $cache2) -and -not (Test-Path (Join-Path $ProgramData 'e2e-again.conf'))) 'delete_cache = no keeps the cache' (Outcome $r)
    Remove-Item $cache2 -ErrorAction SilentlyContinue
} catch {
    Result $false 'the script ran to the end' "$($_.Exception.Message) at line $($_.InvocationInfo.ScriptLineNumber)"
} finally {
    foreach ($n in 'e2e', 'e2e-again', 'e2e-other') {
        if (Get-Service "nasdisk-$n" -ErrorAction SilentlyContinue) {
            Write-Host "cleaning up nasdisk-$n"
            $c = Join-Path $ProgramData "$n.conf"
            & $Exe stop -c $c 2>&1 | Write-Host
            & $Exe service uninstall -c $c 2>&1 | Write-Host
        }
    }
    Get-IscsiSession -ErrorAction SilentlyContinue | Where-Object { $_.TargetNodeAddress -eq $NasTarget } |
        ForEach-Object { Disconnect-IscsiTarget -SessionIdentifier $_.SessionIdentifier -Confirm:$false -ErrorAction SilentlyContinue }
    if ($nas) { Stop-Process -Id $nas.Id -Force -ErrorAction SilentlyContinue }
    Copy-Item (Join-Path $ProgramData '*.log') $Out -ErrorAction SilentlyContinue
}

"`n$script:Failed failed." | Add-Content $Summary
if ($script:Failed -gt 0) { exit 1 }
