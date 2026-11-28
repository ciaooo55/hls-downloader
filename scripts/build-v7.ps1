[CmdletBinding()]
param(
    [ValidateSet('run','test','candidate','package','adversarial')][string]$Task='run',
    [string]$CandidateManifestPath=''
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'V7HashFunctions.ps1')
. (Join-Path $PSScriptRoot 'V7ExtensionArchive.ps1')
. (Join-Path $PSScriptRoot 'build\V7MsiIdentity.ps1')
. (Join-Path $PSScriptRoot 'build\V7FfmpegIdentity.ps1')
Import-Module (Join-Path $PSScriptRoot 'release\V7ReleaseScope.psm1') -Force
$repo=(Resolve-Path "$PSScriptRoot\..").Path
$contractSource = Get-Content -LiteralPath (Join-Path $repo 'crates\protocol\src\contract.rs') -Raw -Encoding UTF8
if ($contractSource -notmatch 'V7_PROTOCOL_NAME\s*:\s*&str\s*=\s*"hls-downloader-v7-core"') {
    throw 'v7 build refused: Rust v7 protocol contract is missing.'
}
$featureParity = Join-Path $repo 'config\release\feature-parity.json'
$productVersion = [string](Get-Content -LiteralPath $featureParity -Raw -Encoding UTF8 | ConvertFrom-Json).product_version
$moduleVersions = @(
    ([regex]::Match((Get-Content -LiteralPath (Join-Path $repo 'crates\protocol\Cargo.toml') -Raw -Encoding UTF8), '(?m)^version\s*=\s*"([^"]+)"')).Groups[1].Value,
    ([regex]::Match((Get-Content -LiteralPath (Join-Path $repo 'crates\client\Cargo.toml') -Raw -Encoding UTF8), '(?m)^version\s*=\s*"([^"]+)"')).Groups[1].Value,
    ([regex]::Match((Get-Content -LiteralPath (Join-Path $repo 'native_clients\Cargo.toml') -Raw -Encoding UTF8), '(?m)^version\s*=\s*"([^"]+)"')).Groups[1].Value,
    ([regex]::Match((Get-Content -LiteralPath (Join-Path $repo 'native_shell\Cargo.toml') -Raw -Encoding UTF8), '(?m)^version\s*=\s*"([^"]+)"')).Groups[1].Value,
    ([regex]::Match((Get-Content -LiteralPath (Join-Path $repo 'native_ui\Cargo.toml') -Raw -Encoding UTF8), '(?m)^version\s*=\s*"([^"]+)"')).Groups[1].Value,
    [string](Get-Content -LiteralPath (Join-Path $repo 'extension\package.json') -Raw -Encoding UTF8 | ConvertFrom-Json).version
)
if ([String]::IsNullOrWhiteSpace($productVersion) -or @($moduleVersions | Where-Object { $_ -ne $productVersion }).Count -ne 0) {
    throw "Product version mismatch: feature parity=$productVersion; modules=$($moduleVersions -join ', ')"
}
# 原生工具的 stderr 在 PowerShell 5.1 下不能触发终止错误；文件操作仍须
# 终止并进入包目录交换的回滚分支。
$PSDefaultParameterValues['*:ErrorAction'] = 'Stop'
$ErrorActionPreference = 'Continue'
$isPackage = @('candidate', 'package') -contains $Task
$packageTier = if ($Task -eq 'candidate') { 'candidate' } else { 'formal' }
$packageRoot = if ($Task -eq 'candidate') {
    Join-Path $repo 'artifacts\v7-productization\candidate'
} else {
    Join-Path $repo 'artifacts\v7-productization\package'
}
$provenance = Join-Path $packageRoot 'BUILD-PROVENANCE.json'
$artifactSuffix = if ($Task -eq 'candidate') { '-candidate' } else { '' }
$provenanceForBuild = $provenance
$packageProvenanceTemp = $null
$packageStagingRoot = $null
$packageSwapBackupRoot = $null
$packageResources = $null
$candidateRuntime = $null
$candidateManifest = $null
$candidateManifestSha256 = ''
$preflightBinary = $null
if ($Task -eq 'candidate') {
    # Candidate packages are for external machine validation. They require the
    # canonical matrix, no blocked features and a clean tree, but not
    # release_ready or complete verification yet.
    # Write provenance outside the replaceable candidate directory first, so a
    # Failed gates never destroy the last candidate that passed validation.
    $packageProvenanceTemp = Join-Path (Split-Path $packageRoot -Parent) ('.BUILD-PROVENANCE.candidate.' + [guid]::NewGuid().ToString('n') + '.tmp')
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$repo\scripts\release\verify-v7-feature-parity.ps1" -FeatureParityPath $featureParity -RequireNoBlocked -RequireCleanWorktree -PackageTier candidate -ProvenancePath $packageProvenanceTemp
    if ($LASTEXITCODE -ne 0) {
        Remove-Item -LiteralPath $packageProvenanceTemp -Force -ErrorAction SilentlyContinue
        exit $LASTEXITCODE
    }
}
if ($Task -eq 'package') {
    if (-not $CandidateManifestPath) {
        throw 'Formal native packaging requires the authenticated tested candidate manifest.'
    }
    # Formal packages add the release_ready decision after candidate validation.
    $packageProvenanceTemp = Join-Path (Split-Path $packageRoot -Parent) ('.BUILD-PROVENANCE.formal.' + [guid]::NewGuid().ToString('n') + '.tmp')
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$repo\scripts\release\verify-v7-feature-parity.ps1" -FeatureParityPath $featureParity -RequireCanonicalComplete -RequireReleaseReady -RequireCleanWorktree -PackageTier formal -ReleaseEvidencePath "$repo\artifacts\v7-productization\release-evidence.json" -ProvenancePath $packageProvenanceTemp
    if ($LASTEXITCODE -ne 0) {
        Remove-Item -LiteralPath $packageProvenanceTemp -Force -ErrorAction SilentlyContinue
        exit $LASTEXITCODE
    }
}
try {
$artifactRoot = $packageRoot
if ($isPackage) {
    $packageStagingRoot = Join-Path (Split-Path $packageRoot -Parent) ('.' + $packageTier + '-staging.' + [guid]::NewGuid().ToString('n'))
    New-Item -ItemType Directory -Force -Path $packageStagingRoot | Out-Null
    $provenanceForBuild = Join-Path $packageStagingRoot 'BUILD-PROVENANCE.json'
    Move-Item -LiteralPath $packageProvenanceTemp -Destination $provenanceForBuild -Force
    $artifactRoot = $packageStagingRoot
}
# Bootstrap, build and cleanup share one cache root. It is repository-local by
# default, while HLS_V7_BUILD_CACHE intentionally relocates all three together.
if ($env:HLS_V7_BUILD_CACHE -and -not [IO.Path]::IsPathRooted($env:HLS_V7_BUILD_CACHE)) { throw 'HLS_V7_BUILD_CACHE must be an absolute path.' }
$cacheRoot = if ($env:HLS_V7_BUILD_CACHE) { [IO.Path]::GetFullPath($env:HLS_V7_BUILD_CACHE) } else { Join-Path $repo '.tool-cache\build-cache' }
# Respect explicitly selected Cargo caches so packaging can reuse an existing
# offline toolchain instead of downloading and compiling the same inputs twice.
if (-not $env:CARGO_HOME) { $env:CARGO_HOME=Join-Path $cacheRoot 'cargo' }
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR=Join-Path $cacheRoot 'cargo-target' }
# Keep Corepack state under the same selected cache so relocation/cleanup do
# not leave a second hidden tool state behind in the repository.
$env:COREPACK_HOME=Join-Path $cacheRoot 'corepack-home'
$env:COREPACK_ENABLE_DOWNLOAD_PROMPT='0'
$thirdPartyManifestPath = Join-Path $repo 'config\release\third-party-components.json'
if (-not (Test-Path -LiteralPath $thirdPartyManifestPath -PathType Leaf)) {
    throw "Third-party component manifest is missing: $thirdPartyManifestPath"
}
$thirdPartyManifest = Get-Content -LiteralPath $thirdPartyManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
if ([int]$thirdPartyManifest.schema -ne 1) {
    throw "Unsupported third-party component manifest schema: $($thirdPartyManifest.schema)"
}
$thirdPartyById = @{}
foreach ($item in @($thirdPartyManifest.components)) {
    $thirdPartyById[[string]$item.id] = $item
}
foreach ($requiredId in @('ffmpeg', 'libmpv', 'vulkan-loader', 'curl-impersonate')) {
    if (-not $thirdPartyById.ContainsKey($requiredId)) {
        throw "Third-party component manifest is missing required component: $requiredId"
    }
}
$ffmpegSpec = Get-V7ThirdPartyFfmpegSpec -ManifestPath $thirdPartyManifestPath
$ffmpegExpectedVersion = [string]$ffmpegSpec.version
$ffmpegExpectedBinarySha256 = if ($ffmpegSpec.PSObject.Properties['binary_sha256']) { [string]$ffmpegSpec.binary_sha256 } else { '' }
$ffmpegIdentity = $null
$libMpvSpec = $thirdPartyById['libmpv']
$vulkanSpec = $thirdPartyById['vulkan-loader']
$curlSpec = $thirdPartyById['curl-impersonate']
$sevenZipSpec = $thirdPartyManifest.build_tools.seven_zip
$libMpvCache = Join-Path $cacheRoot ([string]$libMpvSpec.cache_dir)
$sevenZipExe = Join-Path $libMpvCache '7zr.exe'
$libMpvArchive = Join-Path $libMpvCache ([string]$libMpvSpec.archive_name)
$libMpvDll = Join-Path $libMpvCache 'libmpv-2.dll'
$libMpvDllSha256 = [string]$libMpvSpec.dll_sha256
$sevenZipUrl = [string]$sevenZipSpec.url
$sevenZipSha256 = [string]$sevenZipSpec.sha256
$libMpvArchiveUrl = [string]$libMpvSpec.archive_url
$libMpvArchiveSha256 = [string]$libMpvSpec.archive_sha256
$vulkanRuntimeVersion = [string]$vulkanSpec.version
$vulkanRuntimeCache = Join-Path $cacheRoot "vulkan-runtime-$vulkanRuntimeVersion"
$vulkanRuntimeArchive = Join-Path $vulkanRuntimeCache "VulkanRT-X64-$vulkanRuntimeVersion-Components.zip"
$vulkanRuntimeUrl = [string]$vulkanSpec.archive_url
$vulkanRuntimeArchiveSha256 = [string]$vulkanSpec.archive_sha256
$curlImpersonateVersion = [string]$curlSpec.tag
$curlImpersonateCache = Join-Path $cacheRoot "curl-impersonate-$curlImpersonateVersion"
$curlImpersonateArchive = Join-Path $curlImpersonateCache ([string]$curlSpec.archive_name)
$curlImpersonateUrl = [string]$curlSpec.archive_url
$curlImpersonateSha256 = [string]$curlSpec.archive_sha256

function Assert-FileSha256([string]$Path, [string]$Expected, [string]$Label) {
    if (-not (Test-Path -LiteralPath $Path)) { throw "$Label is missing: $Path" }
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $Expected.ToLowerInvariant()) { throw "$Label SHA-256 mismatch: expected $Expected, got $actual" }
}

function Get-VerifiedFile([string]$Url, [string]$Path, [string]$Expected, [string]$Label) {
    New-Item -ItemType Directory -Force -Path ([IO.Path]::GetDirectoryName($Path)) | Out-Null
    if (Test-Path -LiteralPath $Path) {
        try { Assert-FileSha256 $Path $Expected $Label; return } catch { Remove-Item -LiteralPath $Path -Force }
    }
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        & $curl.Source --location --fail --retry 3 --retry-delay 2 --max-time 900 --output $Path $Url
        if ($LASTEXITCODE -ne 0) { throw "$Label download failed with exit $LASTEXITCODE" }
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $Path -MaximumRedirection 10
    }
    Assert-FileSha256 $Path $Expected $Label
}

function Copy-LibMpv([string]$Destination) {
    # 上游日构建会过期；已校验的同版 DLL 可独立缓存，不能因归档消失而被迫升级引擎。
    if (Test-Path -LiteralPath $libMpvDll) {
        Assert-FileSha256 $libMpvDll $libMpvDllSha256 'cached libmpv-2.dll'
    } else {
        Get-VerifiedFile $sevenZipUrl $sevenZipExe $sevenZipSha256 '7zr.exe'
        Get-VerifiedFile $libMpvArchiveUrl $libMpvArchive $libMpvArchiveSha256 'libmpv archive'
    }
    Get-VerifiedFile $vulkanRuntimeUrl $vulkanRuntimeArchive $vulkanRuntimeArchiveSha256 "Vulkan Runtime Components $vulkanRuntimeVersion archive"
    $extract = Join-Path $libMpvCache 'extract'
    $vulkanExtract = Join-Path $vulkanRuntimeCache 'extract'
    if (Test-Path -LiteralPath $extract) { Remove-Item -LiteralPath $extract -Recurse -Force }
    if (Test-Path -LiteralPath $vulkanExtract) { Remove-Item -LiteralPath $vulkanExtract -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $extract | Out-Null
    New-Item -ItemType Directory -Force -Path $vulkanExtract | Out-Null
    try {
        if (-not (Test-Path -LiteralPath $libMpvDll)) {
            & $sevenZipExe e -y "-o$extract" $libMpvArchive 'libmpv-2.dll'
            if ($LASTEXITCODE -ne 0) { throw "7zr failed to extract libmpv-2.dll (exit $LASTEXITCODE)" }
            $dll = Get-ChildItem -LiteralPath $extract -Filter 'libmpv-2.dll' -Recurse -File | Select-Object -First 1
            if (-not $dll) { throw 'libmpv archive did not contain libmpv-2.dll' }
            Assert-FileSha256 $dll.FullName $libMpvDllSha256 'extracted libmpv-2.dll'
            Copy-Item -LiteralPath $dll.FullName -Destination $libMpvDll -Force
        }
        Copy-Item -LiteralPath $libMpvDll -Destination (Join-Path $Destination 'libmpv-2.dll') -Force
        Assert-FileSha256 (Join-Path $Destination 'libmpv-2.dll') $libMpvDllSha256 'bundled libmpv-2.dll'
        Expand-Archive -LiteralPath $vulkanRuntimeArchive -DestinationPath $vulkanExtract -Force
        $vulkanRoot = Join-Path $vulkanExtract "VulkanRT-X64-$vulkanRuntimeVersion-Components"
        $vulkanDll = Join-Path $vulkanRoot 'x64\vulkan-1.dll'
        $vulkanLicense = Join-Path $vulkanRoot 'VulkanRT-License.txt'
        if (-not (Test-Path -LiteralPath $vulkanDll -PathType Leaf)) { throw 'Vulkan Runtime Components archive did not contain the x64 vulkan-1.dll' }
        if (-not (Test-Path -LiteralPath $vulkanLicense -PathType Leaf)) { throw 'Vulkan Runtime Components archive did not contain VulkanRT-License.txt' }
        Copy-Item -LiteralPath $vulkanDll -Destination (Join-Path $Destination 'vulkan-1.dll') -Force
        Copy-Item -LiteralPath $vulkanLicense -Destination (Join-Path $Destination 'VulkanLoader-LICENSE.txt') -Force
        Assert-FileSha256 (Join-Path $Destination 'vulkan-1.dll') ((Get-FileHash -LiteralPath $vulkanDll -Algorithm SHA256).Hash) 'bundled Vulkan loader'
    } finally {
        Remove-Item -LiteralPath $extract -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $vulkanExtract -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Copy-CurlImpersonate([string]$Destination) {
    Get-VerifiedFile $curlImpersonateUrl $curlImpersonateArchive $curlImpersonateSha256 "curl-impersonate $curlImpersonateVersion Windows x64 archive"
    $systemTar = Join-Path $env:SystemRoot 'System32\tar.exe'
    $tarExe = if (Test-Path -LiteralPath $systemTar -PathType Leaf) {
        $systemTar
    } else {
        $tarCommand = Get-Command tar.exe -ErrorAction SilentlyContinue
        if ($tarCommand) { $tarCommand.Source }
    }
    if ([String]::IsNullOrWhiteSpace($tarExe)) { throw 'tar.exe is required to extract curl-impersonate.' }
    $extract = Join-Path $curlImpersonateCache 'extract'
    if (Test-Path -LiteralPath $extract) { Remove-Item -LiteralPath $extract -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $extract | Out-Null
    try {
        & $tarExe -xzf $curlImpersonateArchive -C $extract './curl-impersonate.exe'
        if ($LASTEXITCODE -ne 0) { throw "tar.exe failed to extract curl-impersonate.exe (exit $LASTEXITCODE)" }
        $source = Join-Path $extract 'curl-impersonate.exe'
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            throw 'Verified curl-impersonate archive did not contain curl-impersonate.exe.'
        }
        $toolDirectory = Join-Path (Join-Path $Destination 'tools') 'curl-impersonate'
        New-Item -ItemType Directory -Force -Path $toolDirectory | Out-Null
        $target = Join-Path $toolDirectory 'curl-impersonate.exe'
        Copy-Item -LiteralPath $source -Destination $target -Force
        Assert-FileSha256 $target ((Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash) 'bundled curl-impersonate.exe'
    } finally {
        Remove-Item -LiteralPath $extract -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$identitySource = Get-Content -LiteralPath (Join-Path $repo 'extension\lib\storeIdentity.ts') -Raw -Encoding UTF8
$expectedChromiumKey = ([regex]::Match($identitySource, "CHROMIUM_PUBLIC_KEY = '([^']+)'" )).Groups[1].Value
$expectedFirefoxId = ([regex]::Match($identitySource, "FIREFOX_EXTENSION_ID = '([^']+)'" )).Groups[1].Value
if ([String]::IsNullOrWhiteSpace($expectedChromiumKey) -or [String]::IsNullOrWhiteSpace($expectedFirefoxId)) {
    throw 'Extension store identity constants are missing.'
}

function Assert-ExtensionManifest($Manifest, [string]$Browser, [string]$Path) {
    if ([int]$Manifest.manifest_version -ne 3) {
        throw "$Browser extension manifest is not Manifest V3: $Path"
    }
    if ($Browser -eq 'Chromium') {
        if ([string]$Manifest.key -ne $expectedChromiumKey) {
            throw "Chromium extension key does not match store identity: $Path"
        }
    } elseif ([string]$Manifest.browser_specific_settings.gecko.id -ne $expectedFirefoxId) {
        throw "Firefox extension id does not match store identity: $Path"
    }
}

function Build-Extension([string]$Resources, [switch]$TestOnly) {
    if ($candidateRuntime -and -not $TestOnly) {
        $destination = Join-Path $Resources 'extensions'
        New-Item -ItemType Directory -Force -Path $destination | Out-Null
        foreach ($browser in @('Chromium', 'Firefox')) {
            $entry = $candidateManifest.extensions.$browser
            $source = Join-Path $candidateRuntime ([string]$entry.path)
            Assert-FileSha256 $source ([string]$entry.sha256) "$browser tested extension"
            Copy-Item -LiteralPath $source -Destination (Join-Path $destination ([IO.Path]::GetFileName($source)))
        }
        return
    }
    # Use an explicitly selected pnpm executable or PATH.
    $pnpmPath = $env:HLS_V7_PNPM
    if (-not $pnpmPath) {
        $pnpmCommand = Get-Command pnpm.cmd -ErrorAction SilentlyContinue
        if ($pnpmCommand) { $pnpmPath = $pnpmCommand.Source }
    }
    if (-not $pnpmPath -or -not (Test-Path -LiteralPath $pnpmPath)) { throw 'pnpm.cmd is required to build the production browser extension.' }
    $package = Get-Content -LiteralPath (Join-Path $repo 'extension\package.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($package.version -ne $productVersion) { throw "Browser extension package version must be ${productVersion}: $($package.version)" }
    $previousCi = $env:CI
    Push-Location (Join-Path $repo 'extension')
    try {
        $env:CI = 'true'
        # Probe inside the extension directory so corepack resolves the pnpm
        # version pinned by extension/package.json instead of its global default.
        $pnpmVersion = (& $pnpmPath --version).Trim()
        if ($LASTEXITCODE -ne 0 -or $pnpmVersion -ne '11.7.0') {
            throw "Production extension build requires pnpm 11.7.0; found $pnpmVersion"
        }
        & $pnpmPath install --frozen-lockfile
        if ($LASTEXITCODE -ne 0) { throw "pnpm install failed with exit $LASTEXITCODE" }
        if ($TestOnly) {
            & $pnpmPath test
            if ($LASTEXITCODE -ne 0) { throw "pnpm test failed with exit $LASTEXITCODE" }
        }
        & $pnpmPath run build
        if ($LASTEXITCODE -ne 0) { throw "pnpm run build failed with exit $LASTEXITCODE" }
    } finally {
        $env:CI = $previousCi
        Pop-Location
    }
    if ($TestOnly) { return }
    New-Item -ItemType Directory -Force -Path (Join-Path $Resources 'extensions') | Out-Null
    foreach ($item in @(
        @{ Source = 'chrome-mv3'; Name = "HLSDownloader-$productVersion-Chromium.zip" },
        @{ Source = 'firefox-mv3'; Name = "HLSDownloader-$productVersion-Firefox.zip" }
    )) {
        $source = Join-Path (Join-Path $repo 'extension\.output') $item.Source
        if (-not (Test-Path -LiteralPath $source -PathType Container)) { throw "Production extension output is missing: $source" }
        $manifestPath = Join-Path $source 'manifest.json'
        $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($manifest.version -ne $productVersion) { throw "Built $($item.Source) manifest version is not ${productVersion}: $($manifest.version)" }
        Assert-ExtensionManifest $manifest $(if ($item.Source -eq 'chrome-mv3') { 'Chromium' } else { 'Firefox' }) $manifestPath
        # Windows PowerShell Compress-Archive writes backslashes in ZIP entry
        # names. Firefox cannot load nested scripts from those archives.
        Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
        $destination = Join-Path (Join-Path $Resources 'extensions') $item.Name
        $stream = [IO.File]::Create($destination)
        $archive = [IO.Compression.ZipArchive]::new($stream, [IO.Compression.ZipArchiveMode]::Create)
        try {
            foreach ($file in Get-ChildItem -LiteralPath $source -Recurse -File | Sort-Object FullName) {
                $entry = $file.FullName.Substring($source.Length + 1).Replace('\', '/')
                [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $entry, [IO.Compression.CompressionLevel]::Optimal) | Out-Null
            }
        } finally {
            $archive.Dispose()
            $stream.Dispose()
        }
        Assert-V7ExtensionArchive -Archive $destination -Browser $(if ($item.Source -eq 'chrome-mv3') { 'Chromium' } else { 'Firefox' }) -Version $productVersion -ChromiumKey $expectedChromiumKey -FirefoxId $expectedFirefoxId
    }
}

if ($isPackage) {
    if ($CandidateManifestPath) {
        if ($Task -ne 'package') { throw 'Candidate reuse is only valid for formal native packaging.' }
        $candidatePath = (Resolve-Path -LiteralPath $CandidateManifestPath).Path
        $candidateManifest = Get-Content -LiteralPath $candidatePath -Raw -Encoding UTF8 | ConvertFrom-Json
        $currentCommit = (& git -C $repo rev-parse HEAD).Trim()
        $currentTree = (& git -C $repo rev-parse 'HEAD^{tree}').Trim()
        $releaseEvidence = Get-Content (Join-Path $repo 'artifacts\v7-productization\release-evidence.json') -Raw -Encoding UTF8 | ConvertFrom-Json
        $candidateManifestSha256 = (Get-FileHash $candidatePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($candidateManifest.package_tier -ne 'candidate' -or $candidateManifest.ui_runtime -ne 'native' -or
            $candidateManifest.source_commit -ne $currentCommit -or $candidateManifest.source_tree -ne $currentTree -or
            $candidateManifest.product_version -ne $productVersion -or
            $candidateManifestSha256 -ne $releaseEvidence.candidate_artifact_manifest.sha256) {
            throw 'Formal input is not the same native candidate certified by the release gates.'
        }
        $candidateRoot = Split-Path $candidatePath
        $portableInput = [IO.Path]::GetFullPath((Join-Path $candidateRoot $candidateManifest.artifacts.portable.path))
        if (-not $portableInput.StartsWith($candidateRoot + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Candidate Portable path escapes its directory.' }
        Assert-FileSha256 $portableInput $candidateManifest.artifacts.portable.sha256 'tested Portable'
        $inputRoot = Join-Path $artifactRoot '.candidate-input'
        Expand-Archive -LiteralPath $portableInput -DestinationPath $inputRoot
        $candidateRuntime = Join-Path $inputRoot 'HLSDownloader'
        foreach ($entry in $candidateManifest.components.PSObject.Properties) {
            $componentPath = [IO.Path]::GetFullPath((Join-Path $candidateRuntime $entry.Name))
            if (-not $componentPath.StartsWith($candidateRuntime + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Candidate component path escapes its image.' }
            Assert-FileSha256 $componentPath ([string]$entry.Value) 'tested executable'
        }
        foreach ($name in Get-V7PortableExecutables) {
            if (-not $candidateManifest.components.$name) { throw "Tested component identity is missing: $name" }
        }
        if ($null -eq $candidateManifest.third_party -or $null -eq $candidateManifest.third_party.ffmpeg) {
            throw 'Tested candidate manifest is missing third_party.ffmpeg identity.'
        }
        $candidateFfmpeg = $candidateManifest.third_party.ffmpeg
        if ([string]$candidateFfmpeg.version -ne $ffmpegExpectedVersion -or
            [string]$candidateFfmpeg.path -ne 'app/resources/ffmpeg.exe' -or
            [string]$candidateFfmpeg.sha256 -notmatch '^[0-9a-fA-F]{64}$') {
            throw 'Tested candidate third_party.ffmpeg identity is invalid or mismatches config/release/third-party-components.json.'
        }
        $candidateFfmpegPath = [IO.Path]::GetFullPath((Join-Path $candidateRuntime ([string]$candidateFfmpeg.path)))
        if (-not $candidateFfmpegPath.StartsWith($candidateRuntime + '\', [StringComparison]::OrdinalIgnoreCase)) {
            throw 'Candidate FFmpeg path escapes its image.'
        }
        Assert-FileSha256 $candidateFfmpegPath ([string]$candidateFfmpeg.sha256) 'tested ffmpeg.exe'
    }
    $wixRoot = Join-Path $cacheRoot 'wix-3.14.1'
    $wixArchive = Join-Path $wixRoot 'wix314-binaries.zip'
    Get-VerifiedFile 'https://github.com/wixtoolset/wix3/releases/download/wix3141rtm/wix314-binaries.zip' $wixArchive '6ac824e1642d6f7277d0ed7ea09411a508f6116ba6fae0aa5f2c7daa2ff43d31' 'WiX 3.14.1'
    Expand-Archive -LiteralPath $wixArchive -DestinationPath $wixRoot -Force
    $packageResources = Join-Path $artifactRoot '.native-image\HLSDownloader\app\resources'
    if (Test-Path -LiteralPath $packageResources) {
        Remove-Item -LiteralPath $packageResources -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $packageResources | Out-Null
    Build-Extension $packageResources
    # Resolve pinned external tools before expensive Rust compilation.
    Copy-CurlImpersonate $packageResources
    Copy-LibMpv $packageResources
}

$cargoCommand = Get-Command cargo.exe -ErrorAction SilentlyContinue
$cargo = if ($cargoCommand) { $cargoCommand.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if ($Task -eq 'test') {
    # Player fixtures change process-wide backend state, as in the CI serial gate.
    & $cargo test --locked --manifest-path "$repo\native_shell\Cargo.toml" --lib --tests -- --test-threads=1
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    & $cargo test --locked --manifest-path "$repo\Cargo.toml" -p hls-protocol -p hls-client -p hls-native-clients -- --test-threads=1
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    & $cargo test --locked --manifest-path "$repo\native_ui\Cargo.toml"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Build-Extension -TestOnly
}
$engineTarget = if ($isPackage) { 'release' } else { 'debug' }
if (-not $candidateRuntime) {
& $cargo build --locked --manifest-path "$repo\Cargo.toml" -p hls-native-shell -p hls-native-clients $(if ($engineTarget -eq 'release') { '--release' }) --bins
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& $cargo build --locked --manifest-path "$repo\native_ui\Cargo.toml" $(if ($engineTarget -eq 'release') { '--release' }) --bin hls-downloader-presenter
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$engine = Join-Path $env:CARGO_TARGET_DIR "$engineTarget\hls-downloader-engine.exe"
if (!(Test-Path -LiteralPath $engine)) { throw "Rust engine was not produced: $engine" }
$nativeHost = Join-Path $env:CARGO_TARGET_DIR "$engineTarget\HLSDownloaderNativeHost.exe"
if (!(Test-Path -LiteralPath $nativeHost)) { throw "Native Messaging host was not produced: $nativeHost" }
$updater = Join-Path $env:CARGO_TARGET_DIR "$engineTarget\HLSDownloaderUpdater.exe"
if (!(Test-Path -LiteralPath $updater)) { throw "Update helper was not produced: $updater" }
$cli = Join-Path $env:CARGO_TARGET_DIR "$engineTarget\HLSDownloaderCli.exe"
if (!(Test-Path -LiteralPath $cli)) { throw "CLI was not produced: $cli" }
$presenter = Join-Path $env:CARGO_TARGET_DIR "$engineTarget\hls-downloader-presenter.exe"
if (!(Test-Path -LiteralPath $presenter)) { throw "v7 presenter was not produced: $presenter" }
$launcher = Join-Path $env:CARGO_TARGET_DIR "$engineTarget\HLSDownloader.exe"
} else {
    # Promote the tested bytes. A second MSVC link embeds a new PE timestamp;
    # rebuilding the same source cannot establish identical executable hashes.
    $engine = Join-Path $candidateRuntime 'app/resources/HLSDownloaderEngine.exe'
    $nativeHost = Join-Path $candidateRuntime 'app/resources/HLSDownloaderNativeHost.exe'
    $updater = Join-Path $candidateRuntime 'app/resources/HLSDownloaderUpdater.exe'
    $cli = Join-Path $candidateRuntime 'app/resources/HLSDownloaderCli.exe'
    $presenter = Join-Path $candidateRuntime 'app/resources/HLSDownloaderPresenter.exe'
    $launcher = Join-Path $candidateRuntime 'HLSDownloader.exe'
}
Push-Location $repo
try {
if ($isPackage) {
    $resources = $packageResources
    if ([String]::IsNullOrWhiteSpace($resources) -or -not (Test-Path -LiteralPath $resources -PathType Container)) {
        throw 'The isolated package resource directory was not prepared.'
    }
    Copy-Item -LiteralPath (Join-Path $repo 'assets\app-icon.ico') -Destination (Join-Path $resources 'app-icon.ico') -Force
    Copy-Item -LiteralPath $engine -Destination (Join-Path $resources 'HLSDownloaderEngine.exe') -Force
    # The dedicated bridge has no UI dependency and never opens SQLite.
    Copy-Item -LiteralPath $nativeHost -Destination (Join-Path $resources 'HLSDownloaderNativeHost.exe') -Force
    Copy-Item -LiteralPath $updater -Destination (Join-Path $resources 'HLSDownloaderUpdater.exe') -Force
    Copy-Item -LiteralPath $cli -Destination (Join-Path $resources 'HLSDownloaderCli.exe') -Force
    Copy-Item -LiteralPath (Join-Path $repo 'docs\free-edition.md') -Destination (Join-Path $resources 'FREE-EDITION.md') -Force
    Copy-Item -LiteralPath $presenter -Destination (Join-Path $resources 'HLSDownloaderPresenter.exe') -Force
    Copy-Item -LiteralPath (Join-Path $repo 'assets\licenses\material-icons-Apache-2.0.txt') -Destination (Join-Path $resources 'MaterialIcons-Apache-2.0.txt') -Force
    $vcRuntime = if ($env:HLS_V7_VC_RUNTIME_DIR) { Join-Path $env:HLS_V7_VC_RUNTIME_DIR 'vcruntime140.dll' } else { $null }
    if (-not $vcRuntime) {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (Test-Path -LiteralPath $vswhere) {
            $vcRuntime = & $vswhere -latest -products '*' -find 'VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\vcruntime140.dll' | Select-Object -First 1
        }
    }
    if (-not $vcRuntime -or -not (Test-Path -LiteralPath $vcRuntime -PathType Leaf)) { throw 'The x64 MSVC runtime is missing. Set HLS_V7_VC_RUNTIME_DIR to the toolchain redistributable directory.' }
    Copy-Item -LiteralPath $vcRuntime -Destination (Join-Path $resources 'vcruntime140.dll') -Force
    Copy-Item -LiteralPath $featureParity -Destination (Join-Path $resources 'FEATURE-PARITY.json') -Force
    Copy-Item -LiteralPath $provenanceForBuild -Destination (Join-Path $resources 'BUILD-PROVENANCE.json') -Force
    # Formal and candidate packages must never inherit media binaries from a
    # previous ignored resources/common directory or a developer-specific path.
    # ffprobe 仅用于验收，生产 Core 和播放器都不调用它。
    $requiredMediaTools = @('ffmpeg.exe')
    $expectedFfmpegHashForVerify = $ffmpegExpectedBinarySha256
    if ($candidateRuntime) {
        $ffmpegRoot = Join-Path $candidateRuntime 'app\resources'
        $expectedFfmpegHashForVerify = [string]$candidateManifest.third_party.ffmpeg.sha256
    } else {
        $ffmpegRoot = $env:HLS_V7_FFMPEG_DIR
        if ([String]::IsNullOrWhiteSpace($ffmpegRoot)) {
            $pinnedFfmpegBin = Join-Path (Join-Path $cacheRoot ([string]$ffmpegSpec.cache_dir)) 'bin'
            if (Test-Path -LiteralPath (Join-Path $pinnedFfmpegBin 'ffmpeg.exe') -PathType Leaf) {
                $ffmpegRoot = $pinnedFfmpegBin
            } else {
                $cachedMediaTools = Get-ChildItem -LiteralPath $cacheRoot -Directory -Filter 'ffmpeg-*' -ErrorAction SilentlyContinue |
                    Sort-Object Name -Descending |
                    Where-Object {
                        $bin = Join-Path $_.FullName 'bin'
                        (Test-Path -LiteralPath (Join-Path $bin 'ffmpeg.exe') -PathType Leaf)
                    } |
                    Select-Object -First 1
                if ($cachedMediaTools) {
                    $ffmpegRoot = Join-Path $cachedMediaTools.FullName 'bin'
                } else {
                    $ffmpegCommand = Get-Command ffmpeg.exe -ErrorAction SilentlyContinue
                    if ($ffmpegCommand) { $ffmpegRoot = Split-Path $ffmpegCommand.Source -Parent }
                }
            }
        }
    }
    if ([String]::IsNullOrWhiteSpace($ffmpegRoot)) {
        throw 'Candidate/formal packaging requires HLS_V7_FFMPEG_DIR, an ffmpeg-*/bin directory in the build cache, or ffmpeg.exe on PATH.'
    }
    $ffmpegRoot = [IO.Path]::GetFullPath($ffmpegRoot)
    $missingMediaTools = @($requiredMediaTools | Where-Object { -not (Test-Path -LiteralPath (Join-Path $ffmpegRoot $_) -PathType Leaf) })
    if ($missingMediaTools.Count -ne 0) {
        throw "Candidate/formal packaging requires ffmpeg.exe. Missing from ${ffmpegRoot}: $($missingMediaTools -join ', ')"
    }
    foreach ($tool in $requiredMediaTools) {
        Copy-Item -LiteralPath (Join-Path $ffmpegRoot $tool) -Destination (Join-Path $resources $tool) -Force
    }
    $mediaToolCheckRoot = Join-Path $packageStagingRoot '.media-tool-check'
    New-Item -ItemType Directory -Force -Path $mediaToolCheckRoot | Out-Null
    try {
        $packagedFfmpegPath = Join-Path $resources 'ffmpeg.exe'
        $ffmpegIdentity = Assert-V7FfmpegBinaryIdentity `
            -FfmpegPath $packagedFfmpegPath `
            -ExpectedVersion $ffmpegExpectedVersion `
            -ExpectedSha256 $expectedFfmpegHashForVerify `
            -WorkingDirectory $mediaToolCheckRoot `
            -IsolatePath
    } catch {
        throw "Packaged media tool validation failed; use a complete static ffmpeg binary matching config/release/third-party-components.json: $($_.Exception.Message)"
    } finally {
        Remove-Item -LiteralPath $mediaToolCheckRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
    $nativeAppImage = Join-Path $artifactRoot '.native-image\HLSDownloader'
    Copy-Item -LiteralPath $launcher -Destination (Join-Path $nativeAppImage 'HLSDownloader.exe')
    Copy-Item -LiteralPath (Join-Path $repo 'LICENSE') -Destination (Join-Path $nativeAppImage 'LICENSE')
    Copy-Item -LiteralPath (Join-Path $repo 'TERMS.md') -Destination (Join-Path $nativeAppImage 'TERMS.md')
    Copy-Item -LiteralPath (Join-Path $repo 'PRIVACY.md') -Destination (Join-Path $nativeAppImage 'PRIVACY.md')
    Copy-Item -LiteralPath (Join-Path $repo 'THIRD_PARTY_NOTICES.md') -Destination (Join-Path $nativeAppImage 'THIRD_PARTY_NOTICES.md')
    $nativeProvenance = Get-Content -LiteralPath $provenanceForBuild -Raw -Encoding UTF8 | ConvertFrom-Json
    $nativeProvenance | Add-Member -NotePropertyName ui_runtime -NotePropertyValue 'native' -Force
    [IO.File]::WriteAllText($provenanceForBuild, ($nativeProvenance | ConvertTo-Json -Depth 12), [Text.UTF8Encoding]::new($false))
    Copy-Item -LiteralPath $provenanceForBuild -Destination (Join-Path $resources 'BUILD-PROVENANCE.json') -Force
}
$env:HLS_ENGINE_PATH = $engine
    switch ($Task) {
        'run' { & $presenter --workbench }
        'test' { }
        { $_ -in 'candidate', 'package' } { }
        'adversarial' { & powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$repo\scripts\validation\adversarial-v7.ps1" }
    }
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    if ($isPackage) {
        $sourceCommit = (& git -C $repo rev-parse HEAD).Trim()
        $productCode = New-V7MsiProductCode -SourceCommit $sourceCommit -PackageTier $packageTier -ProductVersion $productVersion -CandidateManifestSha256 $candidateManifestSha256
        if ($candidateRuntime) {
            $preflightBinary = Join-Path $candidateRuntime 'scripts\HLSDownloaderPreflight.exe'
            if (-not (Test-Path -LiteralPath $preflightBinary -PathType Leaf)) {
                throw "Tested candidate preflight executable is missing: $preflightBinary"
            }
        } else {
            $preflightDir = Join-Path $artifactRoot '.preflight'
            New-Item -ItemType Directory -Force -Path $preflightDir | Out-Null
            $preflightBinary = Join-Path $preflightDir 'HLSDownloaderPreflight.exe'
            $rustcCommand = Get-Command rustc.exe -ErrorAction SilentlyContinue
            $rustc = if ($rustcCommand) { $rustcCommand.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\rustc.exe' }
            if (-not (Test-Path -LiteralPath $rustc -PathType Leaf)) { throw "Rust compiler not found: $rustc" }
            & $rustc --edition 2021 --crate-name hls_installer_preflight -C opt-level=s -C panic=abort -C target-feature=+crt-static (Join-Path $repo 'scripts\install\installer-preflight.rs') -o $preflightBinary
            if ($LASTEXITCODE -ne 0) { throw "Installer preflight build failed: $LASTEXITCODE" }
        }
        $nativeMsi = Join-Path $artifactRoot "HLSDownloader-$productVersion-Windows-x64$artifactSuffix.msi"
        $nativeExe = Join-Path $artifactRoot "HLSDownloader-$productVersion-Windows-x64$artifactSuffix.exe"
        & powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$repo\scripts\build\build-native-v7-installer.ps1" -AppImage $nativeAppImage -WixRoot $wixRoot -OutMsi $nativeMsi -OutExe $nativeExe -ProductVersion $productVersion -ProductCode $productCode -PreflightPath $preflightBinary
        if ($LASTEXITCODE -ne 0) { throw 'Native installer build failed.' }
        $portablePath = Join-Path $artifactRoot ("HLSDownloader-$productVersion-Windows-x64-Portable$artifactSuffix.zip")
        $imageArguments = @('-AppImage', $nativeAppImage, '-PreflightPath', $preflightBinary)
        & powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$repo\scripts\build\create-v7-portable.ps1" -OutZip $portablePath @imageArguments
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        $extensionEvidence = [ordered]@{}
        $componentEvidence = [ordered]@{}
        $portableCheck = Join-Path $artifactRoot ('.portable-verify-' + [guid]::NewGuid().ToString('n'))
        try {
            Expand-Archive -LiteralPath $portablePath -DestinationPath $portableCheck -Force
            $portableRoot = Join-Path $portableCheck 'HLSDownloader'
            foreach ($component in @(
                @{ Name = 'HLSDownloaderEngine.exe'; Source = $engine },
                @{ Name = 'HLSDownloaderNativeHost.exe'; Source = $nativeHost },
                @{ Name = 'HLSDownloaderUpdater.exe'; Source = $updater },
                @{ Name = 'HLSDownloaderPresenter.exe'; Source = $presenter },
                @{ Name = 'HLSDownloaderCli.exe'; Source = $cli }
            )) {
                $relativeComponent = 'app/resources/' + $component.Name
                $packagedComponent = Join-Path $portableRoot $relativeComponent
                $expectedComponentHash = (Get-FileHash -LiteralPath $component.Source -Algorithm SHA256).Hash.ToLowerInvariant()
                Assert-FileSha256 $packagedComponent $expectedComponentHash $component.Name
                $componentEvidence[$relativeComponent] = $expectedComponentHash
            }
            $launcherHash = (Get-FileHash -LiteralPath $launcher -Algorithm SHA256).Hash.ToLowerInvariant()
            Assert-FileSha256 (Join-Path $portableRoot 'HLSDownloader.exe') $launcherHash 'native launcher'
            $componentEvidence['HLSDownloader.exe'] = $launcherHash
            $preflightHash = (Get-FileHash -LiteralPath $preflightBinary -Algorithm SHA256).Hash.ToLowerInvariant()
            Assert-FileSha256 (Join-Path $portableRoot 'scripts\HLSDownloaderPreflight.exe') $preflightHash 'installer preflight helper'
            $componentEvidence['scripts/HLSDownloaderPreflight.exe'] = $preflightHash
            $provenanceInPackage = Join-Path $portableRoot 'app\resources\BUILD-PROVENANCE.json'
            if (-not (Test-Path -LiteralPath $provenanceInPackage -PathType Leaf)) {
                throw 'Portable package is missing app/resources/BUILD-PROVENANCE.json.'
            }
            $provenanceJson = Get-Content -LiteralPath $provenanceInPackage -Raw -Encoding UTF8 | ConvertFrom-Json
            $sourceCommit = (& git -C $repo rev-parse HEAD).Trim()
            $sourceTree = (& git -C $repo rev-parse 'HEAD^{tree}').Trim()
            if ($provenanceJson.source_commit -ne $sourceCommit) {
                throw "Portable provenance source_commit does not match HEAD: $($provenanceJson.source_commit) != $sourceCommit"
            }
            if ($provenanceJson.source_tree -ne $sourceTree) {
                throw "Portable provenance source_tree does not match HEAD: $($provenanceJson.source_tree) != $sourceTree"
            }
            if ($provenanceJson.package_tier -ne $packageTier) {
                throw "Portable provenance package_tier does not match the build tier: $($provenanceJson.package_tier) != $packageTier"
            }
            if ($provenanceJson.product_version -ne $productVersion) {
                throw "Portable provenance product_version is not ${productVersion}: $($provenanceJson.product_version)"
            }
            $featureInPackage = Join-Path $portableRoot 'app\resources\FEATURE-PARITY.json'
            if (-not (Test-Path -LiteralPath $featureInPackage -PathType Leaf)) {
                throw 'Portable package is missing app/resources/FEATURE-PARITY.json.'
            }
            $featureHashInPackage = (Get-FileHash -LiteralPath $featureInPackage -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($provenanceJson.feature_parity_sha256 -ne $featureHashInPackage) {
                throw "Portable feature parity hash does not match provenance: $($provenanceJson.feature_parity_sha256) != $featureHashInPackage"
            }
            foreach ($tool in $requiredMediaTools) {
                $packagedTool = Join-Path $portableRoot ("app\resources\$tool")
                if (-not (Test-Path -LiteralPath $packagedTool -PathType Leaf)) {
                    throw "Portable package is missing required media tool: $tool"
                }
                if ($tool -eq 'ffmpeg.exe') {
                    Assert-FileSha256 $packagedTool ([string]$ffmpegIdentity.sha256) 'packaged ffmpeg.exe'
                }
            }
            foreach ($extension in @('Chromium', 'Firefox')) {
                $archive = Join-Path $portableRoot ("extensions\HLSDownloader-$productVersion-$extension.zip")
                if (-not (Test-Path -LiteralPath $archive -PathType Leaf)) {
                    throw "Portable package is missing the $extension extension archive."
                }
                $extensionCheck = Join-Path $portableCheck ("extension-$extension")
                Expand-Archive -LiteralPath $archive -DestinationPath $extensionCheck -Force
                $manifestPath = Join-Path $extensionCheck 'manifest.json'
                if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
                    throw "$extension extension archive is missing manifest.json."
                }
                $manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
                if ($manifest.version -ne $productVersion) {
                    throw "$extension extension manifest version is not ${productVersion}: $($manifest.version)"
                }
                Assert-ExtensionManifest $manifest $extension $manifestPath
                $extensionArtifact = Join-Path $artifactRoot ("extensions\HLSDownloader-$productVersion-$extension.zip")
                New-Item -ItemType Directory -Force -Path (Split-Path $extensionArtifact -Parent) | Out-Null
                Copy-Item -LiteralPath $archive -Destination $extensionArtifact -Force
                $extensionEvidence[$extension] = [ordered]@{
                    version = [string]$manifest.version
                    path = "extensions/HLSDownloader-$productVersion-$extension.zip"
                    sha256 = (Get-FileHash -LiteralPath $extensionArtifact -Algorithm SHA256).Hash.ToLowerInvariant()
                }
            }
        } finally {
            Remove-Item -LiteralPath $portableCheck -Recurse -Force -ErrorAction SilentlyContinue
        }
        Copy-Item -LiteralPath $featureParity -Destination (Join-Path $artifactRoot 'FEATURE-PARITY.json') -Force
        $exePath = Join-Path $artifactRoot ("HLSDownloader-$productVersion-Windows-x64$artifactSuffix.exe")
        $msiPath = Join-Path $artifactRoot ("HLSDownloader-$productVersion-Windows-x64$artifactSuffix.msi")
        $artifactManifest = [ordered]@{
            schema = 1
            product_version = $productVersion
            package_tier = $packageTier
            source_commit = $sourceCommit
            source_tree = $sourceTree
            ui_runtime = 'native'
            feature_parity_path = 'FEATURE-PARITY.json'
            feature_parity_sha256 = (Get-FileHash -LiteralPath (Join-Path $artifactRoot 'FEATURE-PARITY.json') -Algorithm SHA256).Hash.ToLowerInvariant()
            artifacts = [ordered]@{
                exe = [ordered]@{ path = [IO.Path]::GetFileName($exePath); sha256 = (Get-FileHash -LiteralPath $exePath -Algorithm SHA256).Hash.ToLowerInvariant() }
                msi = [ordered]@{ path = [IO.Path]::GetFileName($msiPath); sha256 = (Get-FileHash -LiteralPath $msiPath -Algorithm SHA256).Hash.ToLowerInvariant() }
                portable = [ordered]@{ path = [IO.Path]::GetFileName($portablePath); sha256 = (Get-FileHash -LiteralPath $portablePath -Algorithm SHA256).Hash.ToLowerInvariant() }
            }
            extensions = $extensionEvidence
            components = $componentEvidence
            third_party = [ordered]@{
                ffmpeg = $ffmpegIdentity
            }
            generated_at_utc = [DateTime]::UtcNow.ToString('o')
        }
        $artifactManifestPath = Join-Path $artifactRoot 'ARTIFACT-MANIFEST.json'
        [IO.File]::WriteAllText($artifactManifestPath, ($artifactManifest | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false))
        $manifestCheck = Get-Content -LiteralPath $artifactManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
        if ([int]$manifestCheck.schema -ne 1 -or
            $manifestCheck.product_version -ne $productVersion -or
            $manifestCheck.package_tier -ne $packageTier -or
            $manifestCheck.source_commit -ne $sourceCommit -or
            $manifestCheck.source_tree -ne $sourceTree) {
            throw 'Generated ARTIFACT-MANIFEST.json does not match the current build identity.'
        }
        $artifactRootFull = [IO.Path]::GetFullPath($artifactRoot).TrimEnd([char[]]@('\', '/'))
        foreach ($name in @('exe', 'msi', 'portable')) {
            $entry = $manifestCheck.artifacts.$name
            if ($null -eq $entry -or [String]::IsNullOrWhiteSpace([string]$entry.path)) {
                throw "Generated ARTIFACT-MANIFEST.json is missing the $name artifact entry."
            }
            $entryPath = [IO.Path]::GetFullPath((Join-Path $artifactRootFull ([string]$entry.path)))
            if (-not $entryPath.StartsWith($artifactRootFull + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
                throw "ARTIFACT-MANIFEST.json path escaped the artifact directory: $($entry.path)"
            }
            Assert-FileSha256 $entryPath ([string]$entry.sha256) "$name artifact manifest entry"
        }
        foreach ($extension in @('Chromium', 'Firefox')) {
            $entry = $manifestCheck.extensions.$extension
            $entryPath = [IO.Path]::GetFullPath((Join-Path $artifactRootFull ([string]$entry.path)))
            Assert-FileSha256 $entryPath ([string]$entry.sha256) "$extension extension manifest entry"
        }
        if ($null -eq $manifestCheck.third_party -or
            $null -eq $manifestCheck.third_party.ffmpeg -or
            [string]$manifestCheck.third_party.ffmpeg.version -ne [string]$ffmpegIdentity.version -or
            [string]$manifestCheck.third_party.ffmpeg.sha256 -ne [string]$ffmpegIdentity.sha256) {
            throw 'Generated ARTIFACT-MANIFEST.json third_party.ffmpeg entry does not match the verified packaged binary.'
        }
        $assemblyRoot = Join-Path $artifactRoot '.native-image'
        if ((Resolve-Path -LiteralPath $assemblyRoot).Path -ne [IO.Path]::GetFullPath($assemblyRoot)) { throw 'Native assembly path changed unexpectedly.' }
        Remove-Item -LiteralPath $assemblyRoot -Recurse -Force
        $preflightStaging = Join-Path $artifactRoot '.preflight'
        if (Test-Path -LiteralPath $preflightStaging -PathType Container) {
            Remove-Item -LiteralPath $preflightStaging -Recurse -Force
        }
        $packageResources = $null
        if ($candidateRuntime) {
            Remove-Item -LiteralPath $inputRoot -Recurse -Force
            $candidateRuntime = $null
        }
        if ($isPackage) {
            # Swap the complete staging directory only after every artifact is ready.
            $packageSwapBackupRoot = Join-Path (Split-Path $packageRoot -Parent) ('.' + $packageTier + '-backup.' + [guid]::NewGuid().ToString('n'))
            $oldPackageMoved = $false
            try {
                if (Test-Path -LiteralPath $packageRoot) {
                    Move-Item -LiteralPath $packageRoot -Destination $packageSwapBackupRoot
                    $oldPackageMoved = $true
                }
                Move-Item -LiteralPath $packageStagingRoot -Destination $packageRoot
                $packageStagingRoot = $null

                if ($oldPackageMoved -and (Test-Path -LiteralPath $packageSwapBackupRoot)) {
                    try {
                        Remove-Item -LiteralPath $packageSwapBackupRoot -Recurse -Force -ErrorAction Stop
                        $packageSwapBackupRoot = $null
                    } catch {
                        Write-Warning "The new $packageTier package is committed, but the previous package backup could not be removed: $packageSwapBackupRoot"
                        # The new package is already committed. Preserve both directories.
                        $packageSwapBackupRoot = $null
                    }
                }
            } catch {
                if ($oldPackageMoved -and (Test-Path -LiteralPath $packageRoot)) {
                    Remove-Item -LiteralPath $packageRoot -Recurse -Force -ErrorAction SilentlyContinue
                }
                if ($oldPackageMoved -and (Test-Path -LiteralPath $packageSwapBackupRoot)) {
                    Move-Item -LiteralPath $packageSwapBackupRoot -Destination $packageRoot -Force
                    $packageSwapBackupRoot = $null
                }
                throw
            }
        }
    }
} finally {
    Pop-Location
}
} finally {
    if ($null -ne $packageProvenanceTemp -and (Test-Path -LiteralPath $packageProvenanceTemp)) {
        Remove-Item -LiteralPath $packageProvenanceTemp -Force -ErrorAction SilentlyContinue
    }
    if ($null -ne $packageStagingRoot -and (Test-Path -LiteralPath $packageStagingRoot)) {
        Remove-Item -LiteralPath $packageStagingRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
    if ($null -ne $packageResources -and (Test-Path -LiteralPath $packageResources)) {
        Remove-Item -LiteralPath $packageResources -Recurse -Force -ErrorAction SilentlyContinue
    }
    # A swap failure may leave the last usable candidate at the backup path.
    # Preserve it for manual recovery when the in-place restoration also fails.
}
