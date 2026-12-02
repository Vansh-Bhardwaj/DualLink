[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)] [string]$Version,
    [ValidateSet('Alpha', 'Beta', 'ReleaseCandidate', 'Development', 'Stable')]
    [string]$Stage = 'Alpha',
    [ValidateRange(1, 9999)] [int]$Number = 1,
    [switch]$EnforceBranch
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot

if ($Version -notmatch '^(?<major>0|[1-9]\d*)\.(?<minor>0|[1-9]\d*)\.(?<patch>0|[1-9]\d*)$') {
    throw "Version must be a numeric semantic version such as 4.0.0; found '$Version'."
}
$major = [int]$Matches.major
if ($Stage -eq 'Stable' -and $Number -ne 1) {
    throw 'Stable versions do not have a prerelease number.'
}

function Get-CurrentBranch {
    try {
        $branch = (& git -C $repoRoot branch --show-current 2>$null).Trim()
        if ($LASTEXITCODE -eq 0) { return $branch }
    } catch {
        # Branch checks are optional for source archives.
    }
    return ''
}

if ($EnforceBranch) {
    $branch = Get-CurrentBranch
    if ([string]::IsNullOrWhiteSpace($branch)) {
        throw 'Branch enforcement was requested, but this checkout is detached or Git is unavailable.'
    }
    $branchPattern = switch ($Stage) {
        'Alpha' { "^v$major/alpha(?:[/-].*)?$" }
        'Beta' { "^v$major/beta(?:[/-].*)?$" }
        'ReleaseCandidate' { "^v$major/beta(?:[/-].*)?$" }
        'Development' { "^v$major/(?:alpha|beta|dev)(?:[/-].*)?$" }
        'Stable' { "^(?:main|v$major/stable)$" }
    }
    if ($branch -notmatch $branchPattern) {
        throw "Version '$Version' is on branch '$branch'. Expected a '$Stage' branch matching '$branchPattern'."
    }
}

$informational = switch ($Stage) {
    'Alpha' { "$Version-alpha.$Number" }
    'Beta' { "$Version-beta.$Number" }
    'ReleaseCandidate' { "$Version-rc.$Number" }
    'Development' { "$Version-dev.$Number" }
    'Stable' { $Version }
}

# VERSION holds the numeric version Windows and the installer use; Cargo.toml holds the full
# version, prerelease part included, which the app and the service report.
$versionPath = Join-Path $repoRoot 'VERSION'
$cargoPath = Join-Path $repoRoot 'Cargo.toml'
if (-not (Test-Path -LiteralPath $versionPath -PathType Leaf)) { throw "VERSION was not found: $versionPath" }
if (-not (Test-Path -LiteralPath $cargoPath -PathType Leaf)) { throw "Cargo.toml was not found: $cargoPath" }

$cargoContent = Get-Content -LiteralPath $cargoPath -Raw
$cargoPattern = '(?m)(?<=^\[workspace\.package\]\r?\nversion = ")[^"]+'
if (-not [regex]::IsMatch($cargoContent, $cargoPattern)) {
    throw 'Cargo.toml is missing the [workspace.package] version line.'
}
$cargoContent = [regex]::Replace($cargoContent, $cargoPattern, $informational, 1)

if ($PSCmdlet.ShouldProcess("$versionPath and $cargoPath", "set DualLink version to $informational")) {
    $Version | Set-Content -LiteralPath $versionPath -Encoding utf8
    $cargoContent | Set-Content -LiteralPath $cargoPath -Encoding utf8 -NoNewline
    # Cargo.lock records the workspace's own version too.
    cargo update --workspace --offline --manifest-path $cargoPath 2>$null
    if ($LASTEXITCODE -ne 0) { Write-Warning 'Run cargo update --workspace to bring Cargo.lock up to date.' }
}

Write-Host "DualLink version: $informational"
Write-Host 'Run tools\Package-Native.ps1 to build the installer.'
