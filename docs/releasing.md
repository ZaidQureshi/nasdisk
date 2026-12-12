# Releasing

Pushing a tag `vX.Y.Z` runs `.github/workflows/release.yml`. It:

1. checks that the tag matches `version` in `Cargo.toml` and in
   `app/Cargo.toml` (bump both together);
2. on a GitHub Windows runner, runs the tests and builds `nasdisk.exe` and
   the app, `nasdisk-app.exe` (from `app/`, a workspace of its own);
3. signs both with Azure Artifact Signing, timestamped, and checks the
   signatures;
4. packages `nasdisk-vX.Y.Z-windows-x64.zip` (the program, the app,
   README, INSTALL.md, licences, changelog, and THIRD-PARTY-NOTICES.txt:
   the licences of the crates and the font the app is built from, written
   by `scripts/third-party-notices.py`), the bare `nasdisk.exe` and its
   `.pdb`, with a GitHub build provenance attestation;
5. on GitHub Linux runners (x86_64 and arm64), in an Ubuntu 22.04
   container, runs the tests, builds `nasdisk`, checks that it needs no
   glibc newer than 2.34 (`scripts/check-glibc.sh`), and packages
   `nasdisk-vX.Y.Z-linux-x86_64.tar.gz` and `nasdisk-vX.Y.Z-linux-arm64.tar.gz`
   (the program, README, INSTALL.md from `docs/linux.md`, licences,
   changelog), attested the same way;
6. on a GitHub macOS runner, runs the tests, builds `nasdisk` for Apple
   silicon and Intel, joins the two into one program (`lipo`, signed ad
   hoc; there is no Apple Developer ID) and packages
   `nasdisk-vX.Y.Z-macos-universal.tar.gz` (INSTALL.md from
   `docs/macos.md`), attested the same way;
7. creates a **draft** release with all of those and `SHA256SUMS.txt`.

CI builds the Linux and macOS programs the same way on every pull request,
so a release does not find a glibc or linking problem first.

A maintainer then reads the draft, edits its notes and publishes it.

## Making a release

```
# Cargo.toml: bump version; CHANGELOG.md: add the section. Merge to main.
git tag -s vX.Y.Z -m "nasdisk vX.Y.Z"   # or -a if you do not sign tags
git push origin vX.Y.Z
```

If the `release` environment requires a reviewer, approve the run in the
Actions tab. Then publish the draft under Releases.

## One-time setup

The workflow signs in to Azure as an app registration that trusts only
this repository's `release` environment (OpenID Connect; no secret is
stored). Reference: [Microsoft: connect GitHub Actions to Azure with
OIDC](https://learn.microsoft.com/azure/developer/github/connect-from-azure-openid-connect)
and [the signing action's OIDC notes](https://github.com/Azure/artifact-signing-action/blob/main/docs/OIDC.md).

### GitHub: the `release` environment

Settings → Environments → New environment `release`:

- Deployment branches and tags: **Selected branches and tags**, add the
  tag rule `v*`.
- Required reviewers: yourself (recommended: nothing is signed without
  your click).

### Azure: an app registration for GitHub

1. Microsoft Entra ID → App registrations → New registration, name
   `nasdisk-github-release`, single tenant. Note its **Application
   (client) ID** and **Directory (tenant) ID**.
2. In it: Certificates & secrets → Federated credentials → Add credential
   → *GitHub Actions deploying Azure resources*:
   - Organization: the repository's owner; Repository: `nasdisk`
   - Entity type: **Environment**, name `release`
   - (Subject shown: `repo:<owner>/nasdisk:environment:release`)
3. On the Artifact Signing account (resource group, then the account) →
   Access control (IAM) → Add role assignment → **Artifact Signing
   Certificate Profile Signer** → select the app `nasdisk-github-release`.
   Give it no other role.

### GitHub: secrets

In the `release` environment (not the repository, so other workflows
cannot read them), add:

| Secret | Value |
| --- | --- |
| `AZURE_CLIENT_ID` | the app's Application (client) ID |
| `AZURE_TENANT_ID` | the Directory (tenant) ID |
| `AZURE_SUBSCRIPTION_ID` | the subscription that holds the signing account |

The signing endpoint, account and certificate profile names are in the
workflow's `env` block.

## Checking a release

```
gh attestation verify nasdisk.exe --repo ZaidQureshi/nasdisk
Get-AuthenticodeSignature nasdisk.exe
```

On Linux:

```
sha256sum --ignore-missing -c SHA256SUMS.txt
gh attestation verify nasdisk-vX.Y.Z-linux-arm64.tar.gz --repo ZaidQureshi/nasdisk
```

On macOS:

```
grep macos-universal SHA256SUMS.txt | shasum -a 256 -c
gh attestation verify nasdisk-vX.Y.Z-macos-universal.tar.gz --repo ZaidQureshi/nasdisk
```
