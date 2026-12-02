# Local release workflow

This workflow keeps development, preview and stable packaging reproducible on Windows. It does not create Git tags, push to a remote, or publish a GitHub Release.

## Version and branch map

| Work | Branch | Version | Tag when reviewed |
| --- | --- | --- | --- |
| Development checkpoint | `v5/dev` | `5.1.0-dev.N` | `v5.1.0-dev.N` |
| Alpha | `v5/alpha` | `5.1.0-alpha.N` | `v5.1.0-alpha.N` |
| Beta or release candidate | `v5/beta` | `5.1.0-beta.N` or `5.1.0-rc.N` | matching `v5.1.0-...` |
| Stable | `main` | `5.1.0` | `v5.1.0` |

`VERSION` holds the numeric version the installer gives Windows. The `[workspace.package]` version in `Cargo.toml` holds the exact identity, which the app and the service report and the installer is named after.

## Prepare a checkpoint

From the repository root:

```powershell
pwsh -NoProfile -File .\tools\Set-Version.ps1 -Version 5.1.0 -Stage Development -Number 1 -EnforceBranch
```

Use `-Stage Alpha`, `-Stage Beta`, `-Stage ReleaseCandidate`, or `-Stage Stable` on the matching branch. Add `-WhatIf` to preview the change without writing anything.

## Build the installer

```powershell
pwsh -NoProfile -File .\tools\Package-Native.ps1
```

The script lints and tests the workspace, builds the release executables, refreshes the Rust crate list in `THIRD-PARTY-NOTICES.md`, and builds the offline installer with Inno Setup 6. `-SkipTests` is for local evaluation only.

`dist\release` then holds exactly three files:

1. `DualLink-VERSION-Setup-x64.exe`
2. `SHA256SUMS.txt`
3. `DualLink.spdx.json`

The executables stay under `target\release` and reach users only through the installer.

## Installer maintenance

The installer keeps one AppId and its install folder. Running a newer installer stops the DualLink service, replaces the files, and registers and starts the service again. Install, upgrade, and uninstall still need a manual Windows test before a stable release.
