[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
. (Join-Path $repo 'scripts\build\V7FfmpegIdentity.ps1')
Import-Module (Join-Path $repo 'scripts\release\V7ReleaseScope.psm1') -Force

$installedExes = @(Get-V7InstalledExecutables)
$portableExes = @(Get-V7PortableExecutables)
if ($installedExes.Count -ne 6) {
    throw "Expected 6 installed first-party executables, found $($installedExes.Count): $($installedExes -join ', ')"
}
if ($portableExes -notcontains 'scripts/HLSDownloaderPreflight.exe' -or $portableExes.Count -ne 7) {
    throw "Get-V7PortableExecutables must include scripts/HLSDownloaderPreflight.exe (7 total); found: $($portableExes -join ', ')"
}
$buildSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\build-v7.ps1') -Raw -Encoding UTF8
if ($buildSource -notmatch 'foreach \(\$name in Get-V7PortableExecutables\)') {
    throw 'build-v7.ps1 formal candidate promotion must require every Get-V7PortableExecutables component (including scripts/HLSDownloaderPreflight.exe).'
}
# 3. CR-P2-15 & PRB-P1-2: Shared third-party component manifest drives bootstrap-v7-media-tools.ps1,
#    build-v7.ps1, stage-v7-release.ps1, and generate_sbom.py, binding the real packaged FFmpeg
#    version and SHA-256 and failing closed on mismatch.
$thirdPartyPath = Join-Path $repo 'config\release\third-party-components.json'
$thirdParty = Get-Content -LiteralPath $thirdPartyPath -Raw -Encoding UTF8 | ConvertFrom-Json
$ffmpegSpec = Get-V7ThirdPartyFfmpegSpec -ManifestPath $thirdPartyPath

$bootstrapSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\build\bootstrap-v7-media-tools.ps1') -Raw -Encoding UTF8
foreach ($needle in @('V7FfmpegIdentity.ps1', 'Get-V7ThirdPartyFfmpegSpec', 'Assert-V7FfmpegBinaryIdentity')) {
    if ($bootstrapSource -notmatch [regex]::Escape($needle)) {
        throw "bootstrap-v7-media-tools.ps1 is missing shared FFmpeg identity wiring: $needle"
    }
}
foreach ($needle in @('V7FfmpegIdentity.ps1', 'Get-V7ThirdPartyFfmpegSpec', 'Assert-V7FfmpegBinaryIdentity', 'third_party')) {
    if ($buildSource -notmatch [regex]::Escape($needle)) {
        throw "build-v7.ps1 is missing FFmpeg binary identity binding: $needle"
    }
}
$stageSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\release\stage-v7-release.ps1') -Raw -Encoding UTF8
foreach ($needle in @('--artifact-manifest', '--portable-zip', 'third_party.ffmpeg')) {
    if ($stageSource -notmatch [regex]::Escape($needle)) {
        throw "stage-v7-release.ps1 is missing FFmpeg SBOM binding arguments: $needle"
    }
}

$parsedBtbn = Parse-V7FfmpegVersionBanner -VersionOutput "ffmpeg version n$($ffmpegSpec.version)-17-g2a571b6068-20260930 Copyright (c) 2000-2026 the FFmpeg developers`nbuilt with gcc 15.2.0"
if ($parsedBtbn.version -ne [string]$ffmpegSpec.version) {
    throw "Parse-V7FfmpegVersionBanner failed on BtbN banner: got $($parsedBtbn.version)"
}
$parsedPlain = Parse-V7FfmpegVersionBanner -VersionOutput "ffmpeg version $($ffmpegSpec.version) Copyright (c) 2000-2026"
if ($parsedPlain.version -ne [string]$ffmpegSpec.version) {
    throw "Parse-V7FfmpegVersionBanner failed on plain release banner: got $($parsedPlain.version)"
}
$bannerRejected = $false
try {
    [void](Parse-V7FfmpegVersionBanner -VersionOutput 'ffmpeg version N-123456-gabcdef0123 Copyright (c) 2000-2026')
} catch {
    $bannerRejected = $true
}
if (-not $bannerRejected) {
    throw 'Parse-V7FfmpegVersionBanner must reject unversioned git-master banners.'
}

$ffmpegTestTemp = Join-Path (Join-Path $repo '.tool-cache\test-tmp') ('ffmpeg-identity-' + [guid]::NewGuid().ToString('n'))
New-Item -ItemType Directory -Force -Path $ffmpegTestTemp | Out-Null
try {
    $okCmd = Join-Path $ffmpegTestTemp 'ffmpeg-ok.cmd'
    $wrongCmd = Join-Path $ffmpegTestTemp 'ffmpeg-wrong.cmd'
    [IO.File]::WriteAllText($okCmd, "@echo off`r`necho ffmpeg version n$($ffmpegSpec.version)-17-g2a571b6068-20260930 Copyright (c) 2000-2026 the FFmpeg developers`r`n", [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText($wrongCmd, "@echo off`r`necho ffmpeg version 7.1.1 Copyright (c) 2000-2025 the FFmpeg developers`r`n", [Text.UTF8Encoding]::new($false))

    $okIdentity = Assert-V7FfmpegBinaryIdentity -FfmpegPath $okCmd -ExpectedVersion ([string]$ffmpegSpec.version) -WorkingDirectory $ffmpegTestTemp -IsolatePath
    $okExpectedHash = (Get-FileHash -LiteralPath $okCmd -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($okIdentity.version -ne [string]$ffmpegSpec.version -or $okIdentity.sha256 -ne $okExpectedHash) {
        throw "Assert-V7FfmpegBinaryIdentity returned unexpected identity: $($okIdentity | ConvertTo-Json -Compress)"
    }

    $wrongVersionRejected = $false
    try {
        [void](Assert-V7FfmpegBinaryIdentity -FfmpegPath $wrongCmd -ExpectedVersion ([string]$ffmpegSpec.version) -WorkingDirectory $ffmpegTestTemp -IsolatePath)
    } catch {
        $wrongVersionRejected = $true
    }
    if (-not $wrongVersionRejected) {
        throw 'Assert-V7FfmpegBinaryIdentity must fail closed when FFmpeg reports a mismatched version.'
    }

    $wrongHashRejected = $false
    try {
        [void](Assert-V7FfmpegBinaryIdentity -FfmpegPath $okCmd -ExpectedVersion ([string]$ffmpegSpec.version) -ExpectedSha256 ('0' * 64) -WorkingDirectory $ffmpegTestTemp -IsolatePath)
    } catch {
        $wrongHashRejected = $true
    }
    if (-not $wrongHashRejected) {
        throw 'Assert-V7FfmpegBinaryIdentity must fail closed when FFmpeg SHA-256 mismatches ExpectedSha256.'
    }

    $pythonCmd = Get-Command python.exe -ErrorAction SilentlyContinue
    if (-not $pythonCmd) { $pythonCmd = Get-Command python -ErrorAction SilentlyContinue }
    if (-not $pythonCmd) {
        throw 'Python is required to validate generate_sbom.py bundled third-party components.'
    }

    $portableStageDir = Join-Path $ffmpegTestTemp 'portable-stage'
    $portableFfmpegDir = Join-Path $portableStageDir 'HLSDownloader\app\resources'
    New-Item -ItemType Directory -Force -Path $portableFfmpegDir | Out-Null
    Copy-Item -LiteralPath $okCmd -Destination (Join-Path $portableFfmpegDir 'ffmpeg.exe') -Force
    $runtimeFixture = Join-Path $portableFfmpegDir 'vcruntime140.dll'
    [IO.File]::WriteAllBytes($runtimeFixture, [byte[]](0, 128, 255))
    $internal = New-Item -ItemType Directory -Path (Join-Path $ffmpegTestTemp 'internal')
    $portableZip = Join-Path $internal.FullName 'HLSDownloader-10.1.0-Windows-x64-Portable.zip'
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::CreateFromDirectory($portableStageDir, $portableZip)

    $sizeScript = Join-Path $repo 'scripts\build\report-v7-package-size.ps1'
    $fixtureInstaller = Join-Path $ffmpegTestTemp 'fixture.exe'
    [IO.File]::WriteAllBytes($fixtureInstaller, [byte[]]::new(1MB + 1))
    try {
        & $sizeScript -CandidateDir $ffmpegTestTemp -MaxArtifactMiB 1
        throw 'Package size check missed the oversized installer.'
    } catch {
        if ($_.Exception.Message -notlike 'Candidate artifact size regression:*fixture.exe*') { throw }
    }
    $sizeReport = Get-Content -LiteralPath (Join-Path $ffmpegTestTemp 'PACKAGE-SIZE-REPORT.json') -Raw | ConvertFrom-Json
    if ($sizeReport.portable_groups.name -notcontains 'app/resources/ffmpeg.exe') {
        throw 'Package size report missed FFmpeg in the internal image.'
    }

    $artifactManifestPath = Join-Path $ffmpegTestTemp 'ARTIFACT-MANIFEST.json'
    $artifactManifestObj = [ordered]@{
        schema = 1
        product_version = '10.1.0'
        package_tier = 'formal'
        ui_runtime = 'native'
        third_party = [ordered]@{
            ffmpeg = $okIdentity
        }
    }
    [IO.File]::WriteAllText($artifactManifestPath, ($artifactManifestObj | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))

    $sbomStdlibCheck = @"
import importlib.util, json, pathlib, sys
repo = pathlib.Path(sys.argv[1])
artifact_manifest = pathlib.Path(sys.argv[2])
portable_zip = pathlib.Path(sys.argv[3])
spec = importlib.util.spec_from_file_location('generate_sbom', repo / 'scripts' / 'release' / 'generate_sbom.py')
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
third_party = repo / 'config' / 'release' / 'third-party-components.json'
identity = mod.resolve_ffmpeg_identity(third_party, artifact_manifest_path=artifact_manifest, portable_zip_path=portable_zip)
items = mod.bundled_third_party_components(third_party, ffmpeg_identity=identity)
try:
    mod.resolve_ffmpeg_identity(third_party, ffmpeg_version='7.1.1', ffmpeg_sha256='a' * 64)
    raise AssertionError('Expected version mismatch to fail closed')
except ValueError:
    pass
print(json.dumps({'components': items, 'identity': identity}))
"@
    $bundledRaw = (& $pythonCmd.Source -c $sbomStdlibCheck $repo $artifactManifestPath $portableZip) -join "`n"
    if ($LASTEXITCODE -ne 0) {
        throw "Stdlib-only generate_sbom FFmpeg binding check failed with exit code $LASTEXITCODE"
    }
    $bundledResult = $bundledRaw | ConvertFrom-Json
    $bundledByKey = @{}
    foreach ($comp in @($bundledResult.components)) {
        $bundledByKey["$($comp.name)@$($comp.version)"] = $comp
    }
    foreach ($expected in @($thirdParty.components)) {
        $key = "$($expected.name)@$($expected.version)"
        if (-not $bundledByKey.ContainsKey($key)) {
            throw "generate_sbom.bundled_third_party_components() is missing bundled component: $key"
        }
    }
    $ffmpegComp = $bundledByKey["ffmpeg@$($ffmpegSpec.version)"]
    if ($null -eq $ffmpegComp.hashes -or [string]$ffmpegComp.hashes[0].alg -ne 'SHA-256' -or [string]$ffmpegComp.hashes[0].content -ne $okExpectedHash) {
        throw "generate_sbom.bundled_third_party_components() did not bind the real FFmpeg SHA-256: expected $okExpectedHash"
    }

    $previousEap = $ErrorActionPreference
    $hasYaml = $false
    try {
        $ErrorActionPreference = 'Continue'
        & $pythonCmd.Source -c "import yaml" 2>$null
        $hasYaml = ($LASTEXITCODE -eq 0)
    } finally {
        $ErrorActionPreference = $previousEap
    }
    if ($hasYaml) {
        $sbomTemp = Join-Path $ffmpegTestTemp 'sbom-contract.json'
        & $pythonCmd.Source (Join-Path $repo 'scripts\release\generate_sbom.py') --version 10.1.0 --output $sbomTemp --ui-runtime native --artifact-manifest $artifactManifestPath --portable-zip $portableZip
        if ($LASTEXITCODE -ne 0) { throw "generate_sbom.py failed with exit code $LASTEXITCODE" }
        $sbom = Get-Content -LiteralPath $sbomTemp -Raw -Encoding UTF8 | ConvertFrom-Json
        $runtime = @($sbom.components | Where-Object { $_.name -eq 'vcruntime140.dll' })
        $runtimeHash = (Get-FileHash -LiteralPath $runtimeFixture -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($runtime.Count -ne 1 -or $runtime[0].hashes[0].alg -ne 'SHA-256' -or $runtime[0].hashes[0].content -cne $runtimeHash) {
            throw 'Generated SBOM does not identify the packaged VC runtime by its SHA-256.'
        }
        $byName = @{}
        foreach ($comp in @($sbom.components)) {
            $byName["$($comp.name)@$($comp.version)"] = $comp
        }
        foreach ($expected in @($thirdParty.components)) {
            $key = "$($expected.name)@$($expected.version)"
            if (-not $byName.ContainsKey($key)) {
                throw "Generated SBOM is missing bundled third-party component: $key"
            }
        }
        $sbomFfmpeg = $byName["ffmpeg@$($ffmpegSpec.version)"]
        if ($null -eq $sbomFfmpeg.hashes -or [string]$sbomFfmpeg.hashes[0].content -ne $okExpectedHash) {
            throw "Generated SBOM ffmpeg entry SHA-256 mismatch: expected $okExpectedHash"
        }
    }
} finally {
    Remove-Item -LiteralPath $ffmpegTestTemp -Recurse -Force -ErrorAction SilentlyContinue
}

# 4. CR-P2-16: release-v7.yml always() cleanup must guard directories with Test-Path -PathType Container.
$releaseWorkflow = Get-Content -LiteralPath (Join-Path $repo '.github\workflows\release-v7.yml') -Raw -Encoding UTF8
if ($releaseWorkflow -notmatch 'Test-Path -LiteralPath \$dir -PathType Container') {
    throw 'release-v7.yml Stop release-owned processes step must check Test-Path -LiteralPath $dir -PathType Container before calling shutdown-running.ps1.'
}
$cleanupTemp = Join-Path (Join-Path $repo '.tool-cache\test-tmp') ('release-cleanup-' + [guid]::NewGuid().ToString('n'))
try {
    $missingDir = Join-Path $cleanupTemp 'missing-first\HLSDownloader'
    $existingDir = Join-Path $cleanupTemp 'existing-second\HLSDownloader'
    New-Item -ItemType Directory -Force -Path $existingDir | Out-Null
    $cleaned = 0
    foreach ($dir in @($missingDir, $existingDir)) {
        if (Test-Path -LiteralPath $dir -PathType Container) {
            & (Join-Path $repo 'scripts\install\shutdown-running.ps1') -InstallDir $dir -IncludeNativeHost | Out-Null
            if ($LASTEXITCODE -ne 0) { throw "shutdown-running.ps1 failed for existing directory $dir" }
            $cleaned++
        }
    }
    if ($cleaned -ne 1) {
        throw "Expected guarded cleanup to skip missing directory and process 1 existing directory; got $cleaned"
    }
} finally {
    Remove-Item -LiteralPath $cleanupTemp -Recurse -Force -ErrorAction SilentlyContinue
}

$installer = Get-Content -LiteralPath (Join-Path $repo 'scripts\build\installer.nsi') -Raw -Encoding UTF8
if ($installer -notmatch 'MUI_PAGE_DIRECTORY' -or $installer -notmatch 'SimpChinese' -or
    $installer -match '(?i)msiexec|\.msi\b' -or $buildSource -match 'OutMsi|WixRoot') {
    throw 'Windows packaging requires one native EXE with a Chinese directory page.'
}
Write-Output 'v7 EXE packaging, SBOM and release-cleanup contracts passed.'
