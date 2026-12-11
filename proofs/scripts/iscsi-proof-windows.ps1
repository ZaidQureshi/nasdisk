<#
.SYNOPSIS
    Runs the Phase 0 iSCSI initiator proof from Windows against the NAS
    test volume.

.DESCRIPTION
    Builds proofs\iscsi-proof and runs it. The NAS settings default to the
    values in scripts\trial.local.psd1 (git-ignored; see
    trial.local.example.psd1), as for the trial scripts, and the CHAP
    secret comes from the same file the trial scripts read.

    The proof writes only with a matching volume serial number (NasSerial),
    and only to a scratch range of the volume, which it saves first and
    writes back at the end. -NoWrite runs the read-only steps alone.

    The initiator name defaults to this PC's Microsoft iSCSI initiator
    name, so that a NAS that admits only known initiators admits the proof.
    Its sessions use their own ISIDs, so they never touch the sessions of
    the Windows initiator.
#>
param(
    [string]$NasPortal = (& "$PSScriptRoot\..\..\scripts\trial-defaults.ps1" -Key NasPortal),
    [string]$NasTarget = (& "$PSScriptRoot\..\..\scripts\trial-defaults.ps1" -Key NasTarget),
    [string]$NasUser = (& "$PSScriptRoot\..\..\scripts\trial-defaults.ps1" -Key NasUser),
    [string]$NasSerial = (& "$PSScriptRoot\..\..\scripts\trial-defaults.ps1" -Key NasSerial),
    [string]$NasChapFile = "$env:USERPROFILE\.nasdisk\nas-chap.txt",
    [string]$Initiator,
    [string]$Results,
    [int]$SpeedSecs = 10,
    [int]$IdleSecs = 70,
    [switch]$NoWrite
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path "$PSScriptRoot\..\..").Path
foreach ($p in 'NasPortal', 'NasTarget', 'NasUser') {
    if (-not (Get-Variable $p -ValueOnly)) { throw "-$p is not set (pass it, or set it in scripts\trial.local.psd1)" }
}
if (-not (Test-Path -LiteralPath $NasChapFile)) { throw "NAS CHAP secret file not found: $NasChapFile" }
if (-not $NoWrite -and -not $NasSerial) { throw "-NasSerial is needed for the write steps (or pass -NoWrite)" }
if (-not $Initiator) {
    $port = Get-InitiatorPort -ErrorAction SilentlyContinue | Where-Object { $_.ConnectionType -eq 'iSCSI' } | Select-Object -First 1
    if ($port) { $Initiator = $port.NodeAddress }
}
if (-not $Initiator) {
    # Get-InitiatorPort returns nothing in a shell that isn't elevated. The
    # Microsoft initiator's default name is this prefix plus the computer's
    # full DNS name (host name and primary DNS suffix) in lower case; a NAS
    # that admits only known initiators answers "target not found" to others.
    $ip = [System.Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties()
    $name = $ip.HostName
    if ($ip.DomainName) { $name += '.' + $ip.DomainName }
    $Initiator = 'iqn.1991-05.com.microsoft:' + $name.ToLowerInvariant()
    Write-Host "Initiator name: $Initiator (the Microsoft default; pass -Initiator if it was changed)"
}
if (-not $Results) {
    $Results = Join-Path $root ('target\proofs\iscsi-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
}

Push-Location (Join-Path $root 'proofs')
try {
    cargo build --release -p iscsi-proof
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
} finally {
    Pop-Location
}

$exe = Join-Path $root 'proofs\target\release\iscsi-proof.exe'
$a = @('run', '--portal', $NasPortal, '--target', $NasTarget, '--chap-user', $NasUser, '--chap-file', $NasChapFile,
    '--results', $Results, '--speed-secs', $SpeedSecs, '--idle-secs', $IdleSecs)
if ($Initiator) { $a += @('--initiator', $Initiator) }
if (-not $NoWrite) { $a += @('--expect-serial', $NasSerial, '--write', 'yes') }
& $exe @a
$code = $LASTEXITCODE
Write-Host "Results: $Results (exit code $code)"
exit $code
