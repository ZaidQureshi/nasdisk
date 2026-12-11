<#
.SYNOPSIS
  Sign Windows binaries with Azure Artifact Signing (formerly Trusted Signing),
  then verify them.

.DESCRIPTION
  Uses signtool with the Artifact Signing client dlib. Authentication comes from
  the Azure CLI sign-in (`az login`), so no keys or secrets are stored anywhere.
  Each signature is timestamped, so it stays valid after the short-lived
  (3-day) signing certificate expires. See docs/signing.md.

.EXAMPLE
  scripts\sign-windows.ps1 -Path target\release\nasdisk.exe `
      -Dlib C:\tools\signing\bin\x64\Azure.CodeSigning.Dlib.dll
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string[]]$Path,
    [Parameter(Mandatory = $true)][string]$Dlib,
    [string]$Endpoint = 'https://eus.codesigning.azure.net/',
    [string]$Account = 'nasdisk',
    [string]$CertificateProfile = 'nasdisk',
    [string]$SignTool,
    [string]$TimestampUrl = 'http://timestamp.acs.microsoft.com'
)
$ErrorActionPreference = 'Stop'

# The dlib gets its token through the `az` command, so it must be on PATH
# (a shell opened before the Azure CLI was installed won't have it).
if (-not (Get-Command az -ErrorAction SilentlyContinue)) {
    $azDir = 'C:\Program Files\Microsoft SDKs\Azure\CLI2\wbin'
    if (Test-Path (Join-Path $azDir 'az.cmd')) { $env:PATH = "$azDir;$env:PATH" }
    else { throw 'Azure CLI (az) not found; install it and run az login.' }
}

if (-not (Test-Path $Dlib)) { throw "Artifact Signing dlib not found: $Dlib" }
foreach ($p in $Path) { if (-not (Test-Path $p)) { throw "File not found: $p" } }

if (-not $SignTool) {
    $SignTool = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin\*\x64\signtool.exe' -ErrorAction SilentlyContinue |
        Sort-Object { [version]($_.Directory.Parent.Name) } -Descending |
        Select-Object -First 1 -ExpandProperty FullName
    if (-not $SignTool) { throw 'signtool.exe not found; install the Windows SDK signing tools or pass -SignTool.' }
}

# Only the Azure CLI credential is used; the others are excluded so a stray
# environment or cached credential can't be picked up instead.
$metadata = [ordered]@{
    Endpoint               = $Endpoint
    CodeSigningAccountName = $Account
    CertificateProfileName = $CertificateProfile
    ExcludeCredentials     = @(
        'ManagedIdentityCredential', 'EnvironmentCredential', 'WorkloadIdentityCredential',
        'SharedTokenCacheCredential', 'VisualStudioCredential', 'VisualStudioCodeCredential',
        'AzurePowerShellCredential', 'AzureDeveloperCliCredential', 'InteractiveBrowserCredential')
}
$metaFile = Join-Path ([IO.Path]::GetTempPath()) ("nasdisk-sign-{0}.json" -f [guid]::NewGuid())
# No byte-order mark: the signing client rejects a metadata file that has one
# (Windows PowerShell's Set-Content -Encoding UTF8 writes one).
[IO.File]::WriteAllText($metaFile, ($metadata | ConvertTo-Json), (New-Object Text.UTF8Encoding $false))
try {
    & $SignTool sign /v /fd SHA256 /tr $TimestampUrl /td SHA256 /dlib $Dlib /dmdf $metaFile @Path
    if ($LASTEXITCODE -ne 0) { throw "signtool sign failed (exit $LASTEXITCODE)" }

    & $SignTool verify /pa /v @Path
    if ($LASTEXITCODE -ne 0) { throw "signtool verify failed (exit $LASTEXITCODE)" }

    foreach ($p in $Path) {
        $sig = Get-AuthenticodeSignature -FilePath $p
        if ($sig.Status -ne 'Valid') { throw "$p signature status is $($sig.Status)" }
        "{0}: {1}, signer {2}, timestamped {3}" -f $p, $sig.Status,
            $sig.SignerCertificate.GetNameInfo('SimpleName', $false),
            [bool]$sig.TimeStamperCertificate
    }
} finally {
    Remove-Item $metaFile -ErrorAction SilentlyContinue
}
