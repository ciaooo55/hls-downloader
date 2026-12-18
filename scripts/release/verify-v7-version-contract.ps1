[CmdletBinding()]
param([switch]$RequireUpgrade)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
Import-Module (Join-Path $PSScriptRoot 'V7VersionContract.psm1') -Force

function Read-Utf8([string]$RelativePath) {
    [IO.File]::ReadAllText((Join-Path $repo $RelativePath), [Text.Encoding]::UTF8).Replace("`r`n", "`n")
}

function Match-One([string]$RelativePath, [string]$Pattern, [string]$Label) {
    $matches = [regex]::Matches((Read-Utf8 $RelativePath), $Pattern)
    if ($matches.Count -ne 1) {
        throw "${Label}: expected exactly one version match in $RelativePath, found $($matches.Count)."
    }
    return $matches[0].Groups[1].Value
}

function Assert-Version([string]$Expected, [string]$Actual, [string]$Label) {
    if ($Actual -ne $Expected) {
        throw "$Label version mismatch: expected $Expected, found $Actual. Run scripts\release\bump-v7-version.ps1 -Version $Expected to repair synchronized version contracts."
    }
}

$featurePath = 'config\release\feature-parity.json'
$feature = Read-Utf8 $featurePath | ConvertFrom-Json
$version = [string]$feature.product_version
if ($version -notmatch '^\d+\.\d+\.\d+$') {
    throw "feature-parity product_version is not a semantic patch version: $version"
}

Assert-Version $version (Match-One 'native_shell\Cargo.toml' '(?m)^version = "(\d+\.\d+\.\d+)"$' 'Rust Core manifest') 'Rust Core manifest'
Assert-Version $version (Match-One 'native_ui\Cargo.toml' '(?m)^version = "(\d+\.\d+\.\d+)"$' 'Presenter manifest') 'Presenter manifest'
Assert-Version $version (Match-One 'crates\protocol\Cargo.toml' '(?m)^version = "(\d+\.\d+\.\d+)"$' 'Protocol manifest') 'Protocol manifest'
Assert-Version $version (Match-One 'crates\client\Cargo.toml' '(?m)^version = "(\d+\.\d+\.\d+)"$' 'Client manifest') 'Client manifest'
Assert-Version $version (Match-One 'native_clients\Cargo.toml' '(?m)^version = "(\d+\.\d+\.\d+)"$' 'Native clients manifest') 'Native clients manifest'
Assert-Version $version (Match-One 'extension\package.json' '(?m)^  "version": "(\d+\.\d+\.\d+)",$' 'Extension package') 'Extension package'

function Assert-LockPackage([string]$RelativePath, [string]$PackageName) {
    $escaped = [regex]::Escape($PackageName)
    $pattern = "(?ms)\[\[package\]\]\r?\nname = `"$escaped`"\r?\nversion = `"(\d+\.\d+\.\d+)`""
    Assert-Version $version (Match-One $RelativePath $pattern "$RelativePath $PackageName") "$RelativePath $PackageName"
}

Assert-LockPackage 'Cargo.lock' 'hls-native-shell'
Assert-LockPackage 'Cargo.lock' 'hls-native-ui'
Assert-LockPackage 'Cargo.lock' 'hls-protocol'
Assert-LockPackage 'Cargo.lock' 'hls-client'
Assert-LockPackage 'Cargo.lock' 'hls-native-clients'

$expectedAuditPrefix = 'v' + ($version -replace '\.', '_') + '_'
if (-not ([string]$feature.audit_state).StartsWith($expectedAuditPrefix, [StringComparison]::Ordinal)) {
    throw "feature-parity audit_state must be version-scoped with prefix $expectedAuditPrefix; found $($feature.audit_state)."
}

# The same no-secret version contract used by the EXE lifecycle gate must stay
# synchronized with the canonical product version. These checks run in the
# existing validate-powershell path before expensive build/package jobs.
$syntheticManifest = [pscustomobject]@{ product_version = $version }
$resolvedVersion = Resolve-V7CandidateVersion -RepositoryRoot $repo -CandidateManifest $syntheticManifest -BaselineVersion '7.0.0'
Assert-Version $version $resolvedVersion 'EXE lifecycle canonical candidate'
if ($RequireUpgrade) {
    $published = Read-Utf8 'docs\validation\current-evidence.json' | ConvertFrom-Json
    [void](Resolve-V7CandidateVersion -RepositoryRoot $repo -CandidateManifest $syntheticManifest -BaselineVersion $published.version)
    # 发布后索引可能尚未更新。仅显式检查升级时，本机和 CI 都核对 GitHub 正式版。
    $repository = if ($env:GITHUB_REPOSITORY) { $env:GITHUB_REPOSITORY } else { 'ciaooo55/hls-downloader' }
    $tag = gh api "repos/$repository/releases/latest" --jq '.tag_name'
    if ($LASTEXITCODE -ne 0 -or $tag -notmatch '^v([0-9]+\.[0-9]+\.[0-9]+)$') {
        throw 'Cannot determine the latest published GitHub release.'
    }
    [void](Resolve-V7CandidateVersion -RepositoryRoot $repo -CandidateManifest $syntheticManifest -BaselineVersion $Matches[1])
}
if (-not (Assert-V7CandidateExeVersion -ExpectedVersion $resolvedVersion -ExeProductVersion "$version.0")) {
    throw 'Matching EXE ProductVersion was rejected by the lifecycle version contract.'
}

$manifestMismatchRejected = $false
try {
    [void](Resolve-V7CandidateVersion -RepositoryRoot $repo -CandidateManifest ([pscustomobject]@{ product_version = '0.0.1' }) -BaselineVersion '7.0.0')
} catch {
    $manifestMismatchRejected = $true
}
if (-not $manifestMismatchRejected) {
    throw 'EXE lifecycle version contract did not reject a mismatched candidate manifest.'
}

$exeMismatchRejected = $false
try {
    [void](Assert-V7CandidateExeVersion -ExpectedVersion $resolvedVersion -ExeProductVersion '0.0.1')
} catch {
    $exeMismatchRejected = $true
}
if (-not $exeMismatchRejected) {
    throw 'EXE lifecycle version contract did not reject a mismatched EXE ProductVersion.'
}

$nonUpgradeRejected = $false
try {
    [void](Resolve-V7CandidateVersion -RepositoryRoot $repo -CandidateManifest $syntheticManifest -BaselineVersion $version)
} catch {
    $nonUpgradeRejected = $true
}
if (-not $nonUpgradeRejected) {
    throw 'EXE lifecycle version contract did not reject a candidate that is not newer than its baseline.'
}

Write-Host "v7 version contract is synchronized at $version (release_ready=$([bool]$feature.release_ready), audit_state=$($feature.audit_state)); EXE lifecycle mismatch checks fail closed."
