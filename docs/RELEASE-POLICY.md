# DualLink version and release policy

DualLink separates development history from public distribution. A tag is a checkpoint; a GitHub Release is a supported product milestone.

## Commits

- Commit each coherent feature, fix, security change, or build-system update.
- Keep `main` buildable. Do not combine unrelated changes merely to make a larger commit.
- A commit does not imply that an installer is ready for users.

## Development checkpoints

- Keep preview work on a matching major-version branch: `v5/dev` for development checkpoints, `v5/alpha` for alpha work and `v5/beta` for beta or release-candidate work. Stable work lands on `main`.
- Use annotated tags in the form `vMAJOR.MINOR.PATCH-alpha.N`, `vMAJOR.MINOR.PATCH-beta.N`, or `vMAJOR.MINOR.PATCH-dev.N`, for example `v5.1.0-dev.1`.
- The `[workspace.package]` version in `Cargo.toml` must match the tag without the leading `v`.
- Development tags do **not** receive a GitHub Release, release notes page, or “latest” status.
- Preview update checks may discover these tags, but DualLink never installs them silently.
- The manual **Build candidate** workflow may produce an attested artifact for evaluation. It has read-only repository contents permission and cannot publish a Release.

Use `tools\Set-Version.ps1` to update `VERSION`, `Cargo.toml` and `Cargo.lock` together. Use `tools\Package-Native.ps1` to make a local, fully packaged build. The scripts never create tags, push commits, or publish a Release.

## Stable releases

A stable tag uses `vMAJOR.MINOR.PATCH`. Create a GitHub Release only for a substantial, user-ready milestone after every gate below is satisfied:

1. The worktree is clean and the stable tag points to the reviewed commit.
2. Version metadata, changelog, release notes, screenshots, and installer identity agree.
3. Integration, failure-recovery, limiter, authentication, and application-matching tests pass.
4. The main window, Details, Settings, network picker, and tray menu pass visual review at the minimum and reference sizes.
5. Sleep/wake, cable removal, hotspot loss, address changes, one-link continuity, and restoration are exercised on Windows.
6. The complete offline installer builds, installs the app, the service, and the network driver, upgrades, launches, disarms, exits, and uninstalls without leaving filtering active.
7. The SBOM, third-party notices, licenses, privacy statement, security policy, and SHA-256 checksums are current.
8. GitHub Windows CI and CodeQL pass, with no unresolved security alert accepted silently.
9. The installed executable matches the tagged build by hash and embedded informational version.

### Public assets

Each GitHub Release uploads exactly three project-owned assets from `dist\release`:

1. `DualLink-VERSION-Setup-x64.exe` — the complete offline installer and the only download intended for normal users.
2. `SHA256SUMS.txt` — SHA-256 entries for the installer and SBOM.
3. `DualLink.spdx.json` — the software bill of materials for security and compliance review.

Do not upload the standalone app or service executables. They are internal installer components and presenting them separately is confusing. GitHub additionally generates its own source-code `.zip` and `.tar.gz` links; those are not project-uploaded assets.

If any gate is incomplete, use another commit and development tag. Do not create a small GitHub Release as a workaround.

## Version files

- `VERSION`: numeric installer/stable target such as `2.3.0`.
- `Cargo.toml` `[workspace.package]` `version`: exact stable or preview identity such as `5.1.0-dev.1`, reported by the app and the service.
- `CHANGELOG.md`: one section for every development checkpoint or stable release.

The `Tag policy` workflow rejects malformed tags and tags whose version does not match the repository metadata. It validates identity only; it never creates a Release.

Local evaluation builds may use `tools\Package-Native.ps1 -SkipTests`, but those outputs are not eligible for a stable GitHub Release. A packaged preview or stable build runs the complete test suite and places exactly three project-owned files in `dist\release`. Stable release builds must run the complete build without either skip switch.
