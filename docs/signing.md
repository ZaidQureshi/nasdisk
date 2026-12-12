# Signing the Windows binary

`nasdisk.exe` is signed with [Azure Artifact Signing](https://learn.microsoft.com/azure/artifact-signing/quickstart)
(formerly Trusted Signing). nasdisk has no kernel driver, so the signature only
sets the publisher shown by Windows and helps SmartScreen reputation. It is not
needed for the program to run.

The Linux programs are not signed, and the macOS program is signed ad hoc
(a Developer ID signature and notarization need the paid Apple Developer
Program). Every release download,
on every system, carries a GitHub build provenance attestation; see
[releasing.md](releasing.md).

## Setup (once per machine)

- Windows SDK `signtool.exe` 10.0.22621 or newer.
- .NET 10 runtime (the current signing client needs it; without it signtool
  exits with code 3 without signing or printing an error). The
  .NET 8 runtime is not enough.
- The `Microsoft.ArtifactSigning.Client` NuGet package, extracted. Its dlib is
  `bin\x64\Azure.CodeSigning.Dlib.dll`.
- Azure CLI, signed in with `az login`, set to the subscription that
  holds the signing account. The account needs the
  *Artifact Signing Certificate Profile Signer* role.

## Signing

```
cargo build --release
scripts\sign-windows.ps1 -Path target\release\nasdisk.exe -Dlib <path to Azure.CodeSigning.Dlib.dll>
```

The script signs with SHA-256, adds a Microsoft RFC 3161 timestamp, then checks
the result with `signtool verify /pa` and `Get-AuthenticodeSignature`. It stops
on any error. The defaults name the signing account and certificate profile
(`-Endpoint`, `-Account`, `-CertificateProfile` override them).

Certificates last only 3 days, and every signing run gets a fresh one. The
timestamp keeps a signature valid after its certificate expires, so there is
nothing to renew.

## In GitHub Actions

Releases are signed by `.github/workflows/release.yml` with
`azure/artifact-signing-action`, signed in to Azure through OIDC (a
federated credential, so no key or secret is stored in GitHub). Setup:
[releasing.md](releasing.md).
