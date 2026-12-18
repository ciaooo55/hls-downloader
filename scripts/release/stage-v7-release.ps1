[CmdletBinding()]
param(
    [string]$ManifestPath = 'artifacts\v7-productization\package\ARTIFACT-MANIFEST.json',
    [string]$ReleaseRoot = 'artifacts\v7-productization\release-staging',
    [string]$FirefoxSources = '',
    [string]$Python = $(if ($env:HLS_V7_PYTHON) { $env:HLS_V7_PYTHON } else { 'python.exe' })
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
    throw 'Release staging requires a formal package from the current source commit/tree.'
}
$version = [string]$manifest.product_version
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "Invalid release version: $version" }
$packageRoot = Split-Path $manifestFullPath -Parent
$destinationRoot = if ([IO.Path]::IsPathRooted($ReleaseRoot)) { [IO.Path]::GetFullPath($ReleaseRoot) } else { [IO.Path]::GetFullPath((Join-Path $repo $ReleaseRoot)) }
$destinationRoot = $destinationRoot.TrimEnd('\', '/')
$parent = [IO.Path]::GetDirectoryName($destinationRoot)
if (-not $parent) { throw 'Release staging needs a dedicated directory.' }
$previous = $null
function Assert-StagingDirectory([string]$Directory) {
    $items = @(Get-ChildItem -LiteralPath $Directory -Force)
    if (-not [IO.Directory]::Exists($Directory) -or
        ([IO.File]::GetAttributes($Directory) -band [IO.FileAttributes]::ReparsePoint)) { throw 'Invalid release staging directory.' }
    if ($items.Count -gt 0) {
        $names = @($items | ForEach-Object { $_.Name })
        foreach ($required in @('ARTIFACT-MANIFEST.json', 'FEATURE-PARITY.json', 'RELEASE-EVIDENCE.json', 'SHA256SUMS.txt')) {
            if ($required -notin $names) { throw "Refusing to replace unrelated staging directory: $Directory" }
        }
        foreach ($item in $items) {
            if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
                $item.Name -notmatch '\A(ARTIFACT-MANIFEST\.json|FEATURE-PARITY\.json|RELEASE-EVIDENCE\.json|SHA256SUMS\.txt|README-[0-9.]+\.txt|HLSDownloader-(Extension-[0-9.]+-(Chromium|Firefox|Firefox-Sources)\.zip|[0-9.]+-(Windows-x64\.(exe|msi)|Windows-x64-Portable\.zip|Release-Evidence\.zip|SBOM\.cdx\.json)))\z') {
                throw "Refusing to replace unrelated staging item: $($item.FullName)"
            }
        }
    }
}
if (Test-Path -LiteralPath $destinationRoot) { Assert-StagingDirectory $destinationRoot }
$stage = Join-Path $parent ('.stage-' + [guid]::NewGuid().ToString('n'))
[void][IO.Directory]::CreateDirectory($stage)

function Copy-ReleaseAsset([string]$Source, [string]$Name) {
    $destination = Join-Path $stage $Name
    [IO.File]::Copy($Source, $destination)
    return $destination
}

try {
    $exe = Resolve-V7PackageFile $packageRoot $manifest.artifacts.exe.path $manifest.artifacts.exe.sha256
    $portable = Resolve-V7PackageFile $packageRoot $manifest.artifacts.portable.path $manifest.artifacts.portable.sha256
    [void](Copy-ReleaseAsset $exe "HLSDownloader-$version-Windows-x64.exe")
    $manifest.artifacts.exe.path = "HLSDownloader-$version-Windows-x64.exe"
    foreach ($browser in @('Chromium', 'Firefox')) {
        $entry = $manifest.extensions.$browser
        $source = Resolve-V7PackageFile $packageRoot $entry.path $entry.sha256
        [void](Copy-ReleaseAsset $source "HLSDownloader-Extension-$version-$browser.zip")
        $entry.path = "HLSDownloader-Extension-$version-$browser.zip"
    }
    if (-not [String]::IsNullOrWhiteSpace($FirefoxSources)) {
        $source = (Resolve-Path -LiteralPath $FirefoxSources).Path
        [void](Copy-ReleaseAsset $source "HLSDownloader-Extension-$version-Firefox-Sources.zip")
    }

    $feature = Resolve-V7PackageFile $packageRoot $manifest.feature_parity_path $manifest.feature_parity_sha256
    [void](Copy-ReleaseAsset $feature 'FEATURE-PARITY.json')
    # 内部清单保留签名与验收所需的全部路径。公开清单只列出可下载的程序包。
    $manifest.artifacts = [ordered]@{ exe = $manifest.artifacts.exe }
    [IO.File]::WriteAllText((Join-Path $stage 'ARTIFACT-MANIFEST.json'), ($manifest | ConvertTo-Json -Depth 12), [Text.UTF8Encoding]::new($false))
    $releaseEvidence = Join-Path $repo 'artifacts\v7-productization\release-evidence.json'
    if (-not (Test-Path -LiteralPath $releaseEvidence -PathType Leaf)) { throw 'Release evidence is missing.' }
    [void](Copy-ReleaseAsset $releaseEvidence 'RELEASE-EVIDENCE.json')
    $evidenceDir = Join-Path $repo 'artifacts\v7-productization\release-evidence'
    if (-not (Test-Path -LiteralPath $evidenceDir -PathType Container)) { throw 'Per-gate release evidence is missing.' }
    $gateBundle = Join-Path $stage "HLSDownloader-$version-Release-Evidence.zip"
    [IO.Compression.ZipFile]::CreateFromDirectory($evidenceDir, $gateBundle)

    $sbom = Join-Path $stage "HLSDownloader-$version-SBOM.cdx.json"
    if ([string]$manifest.ui_runtime -ne 'native') { throw 'Release requires the native UI runtime.' }
    if ($null -eq $manifest.third_party -or $null -eq $manifest.third_party.ffmpeg) {
        throw 'Release staging requires third_party.ffmpeg identity in ARTIFACT-MANIFEST.json.'
    }
    $uiRuntime = 'native'
    & $Python (Join-Path $PSScriptRoot 'generate_sbom.py') --version $version --output $sbom --ui-runtime $uiRuntime --artifact-manifest $manifestFullPath --portable-zip $portable
    if ($LASTEXITCODE -ne 0) { throw "SBOM generation failed with exit code $LASTEXITCODE." }

    $notesPath = Join-Path $stage "README-$version.txt"
    $changesPath = Join-Path $repo "docs\releases\v$version.md"
    $changelogBody = ''
    if (Test-Path -LiteralPath $changesPath -PathType Leaf) {
        $rawChanges = [IO.File]::ReadAllText($changesPath, [Text.Encoding]::UTF8).Replace("`r`n", "`n").Trim()
        # Strip duplicate top heading and standalone release-doc link line when embedding into GitHub Release notes.
        $rawChanges = [regex]::Replace($rawChanges, '\A#\s+[^\n]+\n+', '')
        $rawChanges = [regex]::Replace($rawChanges, '\A>\s*[^\n]*GitHub Releases[^\n]*\n+', '')
        # Rewrite relative release-doc links so they remain clickable on the GitHub Release page.
        $rawChanges = [regex]::Replace($rawChanges, '\]\((v[0-9]+\.[0-9]+\.[0-9]+\.md)\)', "](https://github.com/ciaooo55/hls-downloader/blob/v$version/docs/releases/`$1)")
        $changelogBody = $rawChanges.Trim()
    }
    $notesSections = New-Object 'System.Collections.Generic.List[string]'
    $notesSections.Add(@"
# 🚀 HLS Downloader $version

> [!NOTE]
> Windows 安装包暂未数字签名，首次运行如遇 SmartScreen 提示请选择继续，或按发布页的 ``SHA256SUMS.txt`` 校验文件。已安装 NSIS 版本的用户直接运行新版 EXE 即可覆盖升级，保留全部任务与设置。

## 📦 快速下载

| 组件 | 推荐文件 / 入口 | 说明 |
| :--- | :--- | :--- |
| 🖥️ **Windows 桌面端 (x64)** | ``HLSDownloader-$version-Windows-x64.exe`` | 独立安装包，支持自选目录与直接覆盖升级 |
| 🧩 **Chrome / Edge 扩展** | ``HLSDownloader-Extension-$version-Chromium.zip`` | 解压后在扩展页开启「开发者模式」→「加载已解压的扩展」 |
| 🦊 **Firefox 扩展** | [Mozilla 附加组件商店](https://addons.mozilla.org/zh-CN/firefox/addon/hls_downloader/) | 推荐通过商店安装（更新进度以 Mozilla 页面为准） |
"@.Trim())
    if (-not [String]::IsNullOrWhiteSpace($changelogBody)) {
        $notesSections.Add($changelogBody)
    }
    $notesSections.Add(@"
---

<details>
<summary>🔍 构建溯源、验收范围与文件校验</summary>

- **源码提交**：``$currentCommit``
- **源码树**：``$currentTree``
- **完整变更日志**：[CHANGELOG.md](https://github.com/ciaooo55/hls-downloader/blob/v$version/CHANGELOG.md) · [迁移指南 (11.0.2 及更早版本)](https://github.com/ciaooo55/hls-downloader/blob/v$version/docs/releases/v11.0.3.md)
- **构建与验收证明**：本版本由上述冻结源码提交构建，门禁验收报告与功能契约记录在 ``RELEASE-EVIDENCE.json``、``FEATURE-PARITY.json`` 与 ``HLSDownloader-$version-Release-Evidence.zip`` 中。
- **未纳入自动验收的范围**：实体投屏设备、真实电视上的 TVBox 接收端，以及需自备账户的在线字幕云端翻译质量不在自动验收范围内，不计为通过。
- **签名与自动更新**：Windows 发布包未签名，请手动下载安装更新（自动更新要求受信任的数字签名）。
- **SHA-256 校验示例（PowerShell）**：

``````powershell
Get-FileHash .\HLSDownloader-$version-Windows-x64.exe -Algorithm SHA256
``````

再与发布页附带的 ``SHA256SUMS.txt`` 逐字比对即可。

</details>
"@.Trim())
    $notes = ($notesSections -join "`r`n`r`n").Replace("`r`n", "`n").Replace("`n", "`r`n")
    [IO.File]::WriteAllText($notesPath, $notes.Trim() + "`r`n", [Text.UTF8Encoding]::new($false))

    $checksumPath = Join-Path $stage 'SHA256SUMS.txt'
    $checksumLines = @(Get-ChildItem -LiteralPath $stage -File | Where-Object { $_.Name -ne 'SHA256SUMS.txt' } | Sort-Object Name | ForEach-Object {
        "$((Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant())  $($_.Name)"
    })
    [IO.File]::WriteAllLines($checksumPath, $checksumLines, [Text.UTF8Encoding]::new($false))
    if ([IO.Directory]::Exists($destinationRoot)) {
        $previous = Join-Path $parent ('.previous-stage-' + [guid]::NewGuid().ToString('n'))
        [IO.Directory]::Move($destinationRoot, $previous)
    }
    try {
        if ($previous) { Assert-StagingDirectory $previous }
        [IO.Directory]::Move($stage, $destinationRoot)
    } catch {
        if ($previous) { [IO.Directory]::Move($previous, $destinationRoot) }
        throw
    }
    if ($previous) { Remove-Item -LiteralPath $previous -Recurse -Force }
} finally {
    if ([IO.Directory]::Exists($stage)) { Remove-Item -LiteralPath $stage -Recurse -Force }
}
Write-Output ([ordered]@{ schema = 1; version = $version; source_commit = $currentCommit; release_root = $destinationRoot; asset_count = @(Get-ChildItem -LiteralPath $destinationRoot -File).Count } | ConvertTo-Json -Compress)
