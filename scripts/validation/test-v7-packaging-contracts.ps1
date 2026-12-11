[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
. (Join-Path $repo 'scripts\build\V7MsiIdentity.ps1')
. (Join-Path $repo 'scripts\build\V7FfmpegIdentity.ps1')
Import-Module (Join-Path $repo 'scripts\release\V7ReleaseScope.psm1') -Force

$guidPattern = '^\{[0-9A-F]{8}-[0-9A-F]{4}-5[0-9A-F]{3}-[89AB][0-9A-F]{3}-[0-9A-F]{12}\}$'

# 1. CR-P1-3: Same commit candidate vs formal MSI must always get distinct ProductCodes,
#    and repeated builds with default nonce must also receive distinct ProductCodes.
$commit = 'a' * 40
$candidateCode = New-V7MsiProductCode -SourceCommit $commit -PackageTier 'candidate' -ProductVersion '10.1.0' -BuildNonce 'fixed-nonce'
$formalCode = New-V7MsiProductCode -SourceCommit $commit -PackageTier 'formal' -ProductVersion '10.1.0' -BuildNonce 'fixed-nonce'
if ($candidateCode -notmatch $guidPattern -or $formalCode -notmatch $guidPattern) {
    throw "Invalid MSI ProductCode format: candidate=$candidateCode formal=$formalCode"
}
if ($candidateCode -eq $formalCode) {
    throw "Candidate and formal MSI from the same commit must not share a ProductCode: $candidateCode"
}
$firstDefault = New-V7MsiProductCode -SourceCommit $commit -PackageTier 'candidate' -ProductVersion '10.1.0'
$secondDefault = New-V7MsiProductCode -SourceCommit $commit -PackageTier 'candidate' -ProductVersion '10.1.0'
if ($firstDefault -eq $secondDefault) {
    throw "Repeated MSI builds on the same commit must receive distinct ProductCodes: $firstDefault"
}

# 2. CR-P1-4: Signing scope must cover all 6 MSI EXEs plus HLSDownloaderPreflight.exe,
#    and signing scripts must wire pre-bundle MSI signing, Burn insignia signing, and MSI inner checks.
$msiExes = @(Get-V7MsiFirstPartyExecutables)
$portableExes = @(Get-V7PortableExecutables)
if ($msiExes.Count -ne 6) {
    throw "Expected 6 MSI first-party executables, found $($msiExes.Count): $($msiExes -join ', ')"
}
if ($portableExes -notcontains 'scripts/HLSDownloaderPreflight.exe' -or $portableExes.Count -ne 7) {
    throw "Get-V7PortableExecutables must include scripts/HLSDownloaderPreflight.exe (7 total); found: $($portableExes -join ', ')"
}
$installerSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\build\build-native-v7-installer.ps1') -Raw -Encoding UTF8
foreach ($needle in @('Invoke-InstallerSign @($OutMsi)', 'insignia.exe', '-ib $OutExe', '-ab $burnEngine $OutExe')) {
    if ($installerSource -notmatch [regex]::Escape($needle)) {
        throw "build-native-v7-installer.ps1 is missing signing chain step: $needle"
    }
}
$finalizeSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\release\finalize-v7-signed-package.ps1') -Raw -Encoding UTF8
foreach ($needle in @('build-native-v7-installer.ps1', 'New-V7MsiProductCode', 'HLSDownloaderPreflight.exe')) {
    if ($finalizeSource -notmatch [regex]::Escape($needle)) {
        throw "finalize-v7-signed-package.ps1 is missing signed rebuild wiring: $needle"
    }
}
$verifyAuthSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\release\verify-v7-authenticode.ps1') -Raw -Encoding UTF8
foreach ($needle in @('Get-V7MsiFirstPartyExecutables', 'Export-MsiBinaryStream', 'V7InstallerHelper', 'insignia.exe', '@([int]1, [int]$chunkSize, [int]1)')) {
    if ($verifyAuthSource -notmatch [regex]::Escape($needle)) {
        throw "verify-v7-authenticode.ps1 is missing inner binary/Burn verification: $needle"
    }
}
$buildSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\build-v7.ps1') -Raw -Encoding UTF8
if ($buildSource -notmatch 'foreach \(\$name in Get-V7PortableExecutables\)') {
    throw 'build-v7.ps1 formal candidate promotion must require every Get-V7PortableExecutables component (including scripts/HLSDownloaderPreflight.exe).'
}

# 2c. PRB-P1-3: Installed MSI directory verification and diagnostics must scope to
#     Get-V7MsiFirstPartyExecutables (6 installed EXEs), because scripts/HLSDownloaderPreflight.exe
#     lives only in the Portable ZIP and the MSI Binary table (not INSTALLDIR).
$exeStartupSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\validation\verify-v7-exe-startup.ps1') -Raw -Encoding UTF8
foreach ($needle in @('V7ReleaseScope.psm1', 'Get-V7MsiFirstPartyExecutables', 'Get-V7PortableExecutables')) {
    if ($exeStartupSource -notmatch [regex]::Escape($needle)) {
        throw "verify-v7-exe-startup.ps1 is missing MSI component scope guard: $needle"
    }
}
if ($exeStartupSource -match 'Join-Path \$ownedInstallDir \$component\.Name') {
    throw 'verify-v7-exe-startup.ps1 must not hash non-MSI manifest.components entries against $ownedInstallDir.'
}
$msiLifecycleSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\validation\verify-v7-msi-lifecycle.ps1') -Raw -Encoding UTF8
foreach ($needle in @('V7ReleaseScope.psm1', 'foreach ($name in Get-V7MsiFirstPartyExecutables)')) {
    if ($msiLifecycleSource -notmatch [regex]::Escape($needle)) {
        throw "verify-v7-msi-lifecycle.ps1 is missing MSI installed_components diagnostic scope: $needle"
    }
}
if ($msiLifecycleSource -match '\$manifest\.components\.PSObject\.Properties') {
    throw 'verify-v7-msi-lifecycle.ps1 must not iterate $manifest.components.PSObject.Properties against an MSI install directory.'
}

# 2b. PRB-P1-1: Verify WindowsInstaller.Installer Binary ReadStream format 1 (msiReadStreamBytes)
#     preserves all 256 byte values (0x00..0xFF) losslessly under both PowerShell 5.1 and 7.
$msiStreamTemp = Join-Path (Join-Path $repo '.tool-cache\test-tmp') ('msi-binary-stream-' + [guid]::NewGuid().ToString('n'))
New-Item -ItemType Directory -Force -Path $msiStreamTemp | Out-Null
try {
    $fixtureBytes = New-Object byte[] 4096
    for ($i = 0; $i -lt $fixtureBytes.Length; $i++) {
        $fixtureBytes[$i] = [byte]($i % 256)
    }
    $fixtureBin = Join-Path $msiStreamTemp 'fixture.bin'
    $fixtureMsi = Join-Path $msiStreamTemp 'fixture.msi'
    $exportedBin = Join-Path $msiStreamTemp 'exported.bin'
    [IO.File]::WriteAllBytes($fixtureBin, $fixtureBytes)
    $expectedFixtureHash = (Get-FileHash -LiteralPath $fixtureBin -Algorithm SHA256).Hash.ToLowerInvariant()

    $installer = $null
    $database = $null
    $view = $null
    $record = $null
    try {
        $installer = New-Object -ComObject WindowsInstaller.Installer
        # Mode 3 = msiOpenDatabaseModeCreate
        $database = $installer.GetType().InvokeMember('OpenDatabase', 'InvokeMethod', $null, $installer, @([string]$fixtureMsi, [int]3))
        $createView = $database.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $database, @('CREATE TABLE `Binary` (`Name` CHAR(72) NOT NULL, `Data` OBJECT PRIMARY KEY `Name`)'))
        try {
            $createView.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $createView, $null) | Out-Null
        } finally {
            [Runtime.InteropServices.Marshal]::FinalReleaseComObject($createView) | Out-Null
        }
        $record = $installer.GetType().InvokeMember('CreateRecord', 'InvokeMethod', $null, $installer, @([int]2))
        $record.GetType().InvokeMember('StringData', 'SetProperty', $null, $record, @([int]1, 'V7InstallerHelper')) | Out-Null
        $record.GetType().InvokeMember('SetStream', 'InvokeMethod', $null, $record, @([int]2, [string]$fixtureBin)) | Out-Null
        $view = $database.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $database, @('INSERT INTO `Binary` (`Name`, `Data`) VALUES (?, ?)'))
        $view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, @($record)) | Out-Null
        $database.GetType().InvokeMember('Commit', 'InvokeMethod', $null, $database, $null) | Out-Null
    } finally {
        if ($null -ne $record) { [Runtime.InteropServices.Marshal]::FinalReleaseComObject($record) | Out-Null }
        if ($null -ne $view) { [Runtime.InteropServices.Marshal]::FinalReleaseComObject($view) | Out-Null }
        if ($null -ne $database) { [Runtime.InteropServices.Marshal]::FinalReleaseComObject($database) | Out-Null }
        if ($null -ne $installer) { [Runtime.InteropServices.Marshal]::FinalReleaseComObject($installer) | Out-Null }
    }

    # Invoke the exact Export-MsiBinaryStream function body from verify-v7-authenticode.ps1.
    $exportFnMatch = [regex]::Match($verifyAuthSource, '(?ms)^function Export-MsiBinaryStream\b.*?^\}')
    if (-not $exportFnMatch.Success) {
        throw 'Could not extract Export-MsiBinaryStream from verify-v7-authenticode.ps1.'
    }
    . ([scriptblock]::Create($exportFnMatch.Value))
    Export-MsiBinaryStream -MsiFile $fixtureMsi -BinaryName 'V7InstallerHelper' -DestinationPath $exportedBin
    $actualFixtureHash = (Get-FileHash -LiteralPath $exportedBin -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualFixtureHash -ne $expectedFixtureHash) {
        throw "Export-MsiBinaryStream corrupted Binary stream bytes (0x00..0xFF): expected $expectedFixtureHash, got $actualFixtureHash"
    }
} finally {
    Remove-Item -LiteralPath $msiStreamTemp -Recurse -Force -ErrorAction SilentlyContinue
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
    $portableZip = Join-Path $ffmpegTestTemp 'HLSDownloader-10.1.0-Windows-x64-Portable.zip'
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::CreateFromDirectory($portableStageDir, $portableZip)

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

# WiX 3.14.1 HyperlinkTheme.wxl: every built-in ID must be present; missing IDs do not fall back to English.
$themePath = Join-Path $repo 'scripts\build\wixstdba\HyperlinkTheme.zh-CN.wxl'
[xml]$theme = Get-Content -LiteralPath $themePath -Raw -Encoding UTF8
$themeRoot = $theme.DocumentElement
if ($themeRoot.LocalName -cne 'WixLocalization' -or $themeRoot.NamespaceURI -cne 'http://schemas.microsoft.com/wix/2006/localization' -or
    $themeRoot.GetAttribute('Culture') -cne 'zh-cn' -or $themeRoot.GetAttribute('Language') -cne '2052') {
    throw 'Burn localization must be a Simplified Chinese WiX localization file.'
}
$themeStrings = @{}
foreach ($entry in $themeRoot.ChildNodes) {
    if ($entry.LocalName -cne 'String' -or $entry.NamespaceURI -cne $themeRoot.NamespaceURI -or
        [string]::IsNullOrWhiteSpace($entry.InnerText) -or $themeStrings.ContainsKey($entry.Id)) {
        throw "Invalid or duplicate Burn localization string: $($entry.Id)"
    }
    $themeStrings[$entry.Id] = $entry.InnerText
}
$themeIds = @'
Caption Title InstallHeader InstallMessage InstallVersion ConfirmCancelMessage ExecuteUpgradeRelatedBundleMessage
HelpHeader HelpText HelpCloseButton InstallLicenseLinkText InstallAcceptCheckbox InstallOptionsButton InstallInstallButton InstallCloseButton
OptionsHeader OptionsLocationLabel OptionsBrowseButton OptionsOkButton OptionsCancelButton
ProgressHeader ProgressLabel OverallProgressPackageText ProgressCancelButton
ModifyHeader ModifyRepairButton ModifyUninstallButton ModifyCloseButton
SuccessRepairHeader SuccessUninstallHeader SuccessInstallHeader SuccessHeader SuccessLaunchButton SuccessRestartText SuccessRestartButton SuccessCloseButton
FailureHeader FailureInstallHeader FailureUninstallHeader FailureRepairHeader FailureHyperlinkLogText FailureRestartText FailureRestartButton FailureCloseButton
FilesInUseHeader FilesInUseLabel FilesInUseCloseRadioButton FilesInUseDontCloseRadioButton FilesInUseOkButton FilesInUseCancelButton ErrorFailNoActionReboot
'@
if (Compare-Object ($themeIds -split '\s+') @($themeStrings.Keys) -CaseSensitive) {
    throw 'Burn localization IDs must match the WiX 3.14.1 HyperlinkTheme IDs exactly.'
}
foreach ($id in $themeStrings.Keys) {
    if ($id -ne 'Title' -and $themeStrings[$id] -notmatch '\p{IsCJKUnifiedIdeographs}') {
        throw "Burn localization string is not Chinese: $id"
    }
}
if ($themeStrings['InstallLicenseLinkText'] -notmatch '\[WixBundleName\].*<a href="#">[^<]+</a>' -or
    $themeStrings['FailureHyperlinkLogText'] -notmatch '<a href="#">[^<]+</a>' -or
    $themeStrings['InstallVersion'] -notmatch '\[WixBundleVersion\]') {
    throw 'Burn localization must retain the license/log links and version placeholder.'
}
if ($themeStrings['FailureUninstallHeader'] -notmatch '\u7A0B\u5E8F\u6587\u4EF6\u53EF\u80FD\u4ECD\u88AB\u5360\u7528') {
    throw 'The Burn uninstall failure page must suggest that program files may still be in use.'
}
$installerSource = Get-Content -LiteralPath (Join-Path $repo 'scripts\build\build-native-v7-installer.ps1') -Raw -Encoding UTF8
if ($installerSource -notmatch 'Join-Path \$PSScriptRoot ''wixstdba\\HyperlinkTheme\.zh-CN\.wxl''' -or
    $installerSource -notmatch 'LocalizationFile="\$bundleLocalization"' -or
    $installerSource -notmatch '<CustomAction Id="V7StopRunningApplications"[^>]+Return="check"') {
    throw 'The EXE must embed the Chinese theme and the MSI must still stop on a failed preflight.'
}
foreach ($needle in @(
    '<RemoveFile Id="RemoveTrayCloseHint" Property="V7_UI_STATE_DIR" Name="tray-close-hint.marker" On="uninstall" />',
    '<RemoveFile Id="RemoveWindowGeometry" Property="V7_UI_STATE_DIR" Name="window-geometry.properties" On="uninstall" />',
    '<RemoveFolder Id="RemoveUiStateFolder" Property="V7_UI_STATE_DIR" On="uninstall" />',
    '<Custom Action="V7SetUiStateDir" Before="CostInitialize">REMOVE~="ALL" AND NOT UPGRADINGPRODUCTCODE</Custom>'
)) {
    if (-not $installerSource.Contains($needle)) {
        throw "The MSI must remove the Presenter window state on a real uninstall only: $needle"
    }
}
[xml]$installerErrors = Get-Content -LiteralPath (Join-Path $repo 'scripts\build\InstallerErrors.zh-CN.wxl') -Raw -Encoding UTF8
$msiError = $installerErrors.DocumentElement.SelectSingleNode("*[local-name()='String' and @Id='HlsCustomActionFailure']")
if ($installerSource -notmatch '<Error Id="1722">!\(loc\.HlsCustomActionFailure\)</Error>' -or
    $installerSource -notmatch '-loc \(Join-Path \$PSScriptRoot ''InstallerErrors\.zh-CN\.wxl''\)' -or
    $installerErrors.DocumentElement.GetAttribute('Culture') -cne 'zh-cn' -or
    $msiError.InnerText -notmatch '\u7A0B\u5E8F\u6587\u4EF6\u4ECD\u88AB\u5360\u7528' -or
    -not $msiError.InnerText.Contains('HLSInstaller-*.log')) {
    throw 'MSI error 1722 must explain file-in-use recovery and point to the preflight diagnostics.'
}
Write-Output 'v7 installer localization and checked preflight contracts passed.'
Write-Output 'v7 packaging, ProductCode, signing-chain, SBOM, and release-cleanup contracts passed.'
