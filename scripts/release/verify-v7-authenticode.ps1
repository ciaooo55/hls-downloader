[CmdletBinding()]
param(
    [string]$ManifestPath = 'artifacts\v7-productization\package\ARTIFACT-MANIFEST.json',
    [string]$CertificateThumbprint = $env:HLS_V7_SIGN_CERT_THUMBPRINT,
    [ValidateSet('CurrentUser', 'LocalMachine')][string]$CertificateStore = $(if ($env:HLS_V7_SIGN_CERT_STORE) { $env:HLS_V7_SIGN_CERT_STORE } else { 'CurrentUser' }),
    [string]$SevenZipPath = '7z.exe',
    [string]$SignToolPath = $env:HLS_V7_SIGNTOOL
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\V7HashFunctions.ps1')
Import-Module (Join-Path $PSScriptRoot 'V7ReleaseScope.psm1') -Force
Add-Type -AssemblyName System.IO.Compression.FileSystem
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\..')).Path
$manifestFullPath = if ([IO.Path]::IsPathRooted($ManifestPath)) { [IO.Path]::GetFullPath($ManifestPath) } else { [IO.Path]::GetFullPath((Join-Path $repo $ManifestPath)) }
$manifest = Get-Content -LiteralPath $manifestFullPath -Raw -Encoding UTF8 | ConvertFrom-Json
$currentCommit = (& git -C $repo rev-parse HEAD).Trim()
$currentTree = (& git -C $repo rev-parse 'HEAD^{tree}').Trim()
if ([int]$manifest.schema -ne 1 -or [string]$manifest.package_tier -ne 'formal' -or [string]$manifest.source_commit -ne $currentCommit -or [string]$manifest.source_tree -ne $currentTree) {
    throw 'Authenticode verification requires a formal package from the current source commit/tree.'
}
function Invoke-VerifySignTool([string[]]$Targets) {
    $signArgs = @{
        VerifyOnly = $true
        Path = $Targets
        CertificateThumbprint = $CertificateThumbprint
        CertificateStore = $CertificateStore
    }
    if (-not [String]::IsNullOrWhiteSpace($SignToolPath)) {
        $signArgs['SignToolPath'] = $SignToolPath
    }
    $rows = @(& (Join-Path $PSScriptRoot 'sign-v7-authenticode.ps1') @signArgs | ForEach-Object { $_ | ConvertFrom-Json })
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    return $rows
}

$root = Split-Path $manifestFullPath -Parent
$exe = Resolve-V7PackageFile $root $manifest.artifacts.exe.path $manifest.artifacts.exe.sha256
$portable = Resolve-V7PackageFile $root $manifest.artifacts.portable.path $manifest.artifacts.portable.sha256
$records = @(Invoke-VerifySignTool @($exe))

$stage = Join-Path $repo ('artifacts\v7-productization\.verify-signature-' + [guid]::NewGuid().ToString('n'))
try {
    $portableStage = Join-Path $stage 'portable'
    [IO.Compression.ZipFile]::ExtractToDirectory($portable, $portableStage)
    $portableRoot = Join-Path $portableStage 'HLSDownloader'
    $firstParty = @(foreach ($name in Get-V7PortableExecutables) {
        Resolve-V7PackageFile $portableRoot $name $manifest.components.$name
    })
    $records += @(Invoke-VerifySignTool $firstParty)

    # Verify the actual NSIS payload without running the installer on the signing machine.
    $sevenZip = (Get-Command -Name $SevenZipPath -CommandType Application -ErrorAction Stop).Source
    $installerRoot = Join-Path $stage 'installer'
    & $sevenZip x -tNSIS -y "-o$installerRoot" $exe | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "NSIS payload extraction failed with exit code $LASTEXITCODE." }
    # 7-Zip represents the NSIS staging variable as a numbered directory.
    $launchers = @(Get-ChildItem -LiteralPath $installerRoot -Filter 'HLSDownloader.exe' -Recurse -File)
    if ($launchers.Count -ne 1) { throw 'NSIS payload must contain exactly one application launcher.' }
    $imageRoot = $launchers[0].Directory.FullName
    $installed = @(foreach ($name in Get-V7InstalledExecutables) {
        Resolve-V7PackageFile $imageRoot $name $manifest.components.$name
    })
    $preflightHash = $manifest.components.'scripts/HLSDownloaderPreflight.exe'
    $installed += Resolve-V7PackageFile $installerRoot '$PLUGINSDIR/HLSDownloaderPreflight.exe' $preflightHash
    [void](Invoke-VerifySignTool $installed)
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
$report = Join-Path $root 'AUTHENTICODE-SIGNATURES.json'
if (-not (Test-Path -LiteralPath $report -PathType Leaf)) { throw 'Authenticode signature report is missing.' }
$reportJson = Get-Content -LiteralPath $report -Raw -Encoding UTF8 | ConvertFrom-Json
if ([int]$reportJson.schema -ne 1 -or [string]$reportJson.source_commit -ne $currentCommit -or [string]$reportJson.source_tree -ne $currentTree -or [string]$reportJson.signer_thumbprint -ne (($CertificateThumbprint -replace '\s', '').ToLowerInvariant())) {
    throw 'Authenticode signature report is not bound to this release source/signer.'
}
if ($reportJson.product_version -ne $manifest.product_version) { throw 'Signature report version mismatch.' }
foreach ($name in @('exe', 'portable')) {
    if ($reportJson.artifacts.$name.path -cne $manifest.artifacts.$name.path -or
        $reportJson.artifacts.$name.sha256 -ne $manifest.artifacts.$name.sha256) {
        throw "Signature report artifact mismatch: $name"
    }
}
$paths = @($manifest.artifacts.exe.path)
$paths += @(Get-V7PortableExecutables | ForEach-Object { "HLSDownloader/$_" })
if (@($reportJson.verified_signatures).Count -ne $paths.Count -or $records.Count -ne $paths.Count) {
    throw 'Signature report has missing or unexpected entries.'
}
for ($i = 0; $i -lt $paths.Count; $i++) {
    $row = @($reportJson.verified_signatures | Where-Object { $_.path -ceq $paths[$i] })
    if ($row.Count -ne 1 -or $row[0].status -ne $records[$i].status -or
        $row[0].signer_thumbprint -ne $records[$i].signer_thumbprint -or
        $row[0].timestamp_thumbprint -ne $records[$i].timestamp_thumbprint) {
        throw "Signature report differs from the verified signature: $($paths[$i])"
    }
}
Write-Output ([ordered]@{ schema = 1; passed = $true; product_version = [string]$manifest.product_version; source_commit = $currentCommit; signer_thumbprint = [string]$reportJson.signer_thumbprint; nsis_payload_verified = $true } | ConvertTo-Json -Compress)
