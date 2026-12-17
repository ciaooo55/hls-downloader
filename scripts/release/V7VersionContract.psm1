Set-StrictMode -Version Latest

function ConvertTo-V7ProductVersion([string]$Text) {
    if ($Text -notmatch '\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\z') { throw "Invalid EXE version: $Text" }
    $version = [version]$Text
    if ($version.Major -gt 65535 -or $version.Minor -gt 65535 -or $version.Build -gt 65535) { throw "EXE version is out of range: $Text" }
    return $version
}

function Resolve-V7CandidateVersion {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)]
        [string]$RepositoryRoot,

        [Parameter(Mandatory = $true)]
        $CandidateManifest,

        [string]$BaselineVersion = '7.0.0'
    )

    $featureParityPath = Join-Path $RepositoryRoot 'config\release\feature-parity.json'
    if (-not (Test-Path -LiteralPath $featureParityPath -PathType Leaf)) {
        throw "Canonical feature parity matrix is missing: $featureParityPath"
    }

    $utf8NoBom = New-Object Text.UTF8Encoding($false)
    $featureParity = [IO.File]::ReadAllText($featureParityPath, $utf8NoBom) | ConvertFrom-Json
    if ([int]$featureParity.schema -ne 1) {
        throw "Unsupported feature parity schema: $($featureParity.schema)"
    }

    $expectedVersionText = [string]$featureParity.product_version
    if ([String]::IsNullOrWhiteSpace($expectedVersionText)) {
        throw 'Canonical feature parity product_version is missing.'
    }

    try {
        $expectedVersion = ConvertTo-V7ProductVersion $expectedVersionText
    } catch {
        throw "Canonical feature parity product_version is not a valid version: $expectedVersionText"
    }

    try {
        $baseline = ConvertTo-V7ProductVersion $BaselineVersion
    } catch {
        throw "Baseline EXE version is not a valid version: $BaselineVersion"
    }

    if ($expectedVersion -le $baseline) {
        throw "Candidate version must be newer than the public baseline: $expectedVersionText <= $BaselineVersion"
    }

    $manifestVersion = [string]$CandidateManifest.product_version
    if ($manifestVersion -ne $expectedVersionText) {
        throw "Candidate manifest product_version does not match canonical product version: $manifestVersion != $expectedVersionText"
    }

    return $expectedVersionText
}

function Assert-V7CandidateExeVersion {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)]
        [string]$ExpectedVersion,

        [Parameter(Mandatory = $true)]
        [string]$ExeProductVersion
    )

    if ([String]::IsNullOrWhiteSpace($ExeProductVersion)) {
        throw 'Candidate EXE ProductVersion is missing.'
    }

    # Windows file version resources may include a trailing zero revision.
    if ($ExeProductVersion -eq "$ExpectedVersion.0") { $ExeProductVersion = $ExpectedVersion }
    try {
        [void](ConvertTo-V7ProductVersion $ExpectedVersion)
        [void](ConvertTo-V7ProductVersion $ExeProductVersion)
    } catch {
        throw "Candidate version contract contains an invalid version: expected=$ExpectedVersion exe=$ExeProductVersion"
    }

    if ($ExeProductVersion -ne $ExpectedVersion) {
        throw "Candidate EXE ProductVersion does not match canonical product version: $ExeProductVersion != $ExpectedVersion"
    }

    return $true
}

Export-ModuleMember -Function Resolve-V7CandidateVersion, Assert-V7CandidateExeVersion
