<#
.SYNOPSIS
    Returns a default for one of the trial scripts' NAS settings.

.DESCRIPTION
    The trial scripts (trial-phase*.ps1) take the NAS test LUN's address,
    target, CHAP user, serial number and SSH login as parameters. So that
    these need not be typed on every run, nor kept in the repository, they
    default to the values in scripts\trial.local.psd1 if that file exists
    (it is git-ignored). Copy trial.local.example.psd1 to start one.

    Returns $null for a setting the file does not have; pass it as a
    parameter instead.
#>
param([Parameter(Mandatory = $true)][string]$Key)

$file = Join-Path $PSScriptRoot 'trial.local.psd1'
if (Test-Path -LiteralPath $file) {
    $values = Import-PowerShellDataFile -LiteralPath $file
    if ($values.ContainsKey($Key)) { return [string]$values[$Key] }
}
Write-Warning "No default for -$Key: pass it, or set it in $file (see trial.local.example.psd1)."
return $null
