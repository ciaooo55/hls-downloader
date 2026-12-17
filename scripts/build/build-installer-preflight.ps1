[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$OutFile,
    [string]$LauncherOutFile,
    [string]$UpdaterOutFile
)

# NSIS 与便携升级会从临时目录直接运行安装前助手，干净 Windows 上未必有 VC 运行库，
# 因此静态链接 CRT；panic 直接终止，保持与此前 rustc 单文件构建一致。
# 显式 --target 让 RUSTFLAGS 只作用于这个助手，不影响共享缓存里的其他构建。
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$cargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
$cargo = if ($cargoCommand) { $cargoCommand.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if (-not (Test-Path -LiteralPath $cargo -PathType Leaf)) { throw "Cargo not found: $cargo" }
$target = 'x86_64-pc-windows-msvc'
$manifest = Join-Path $repo 'Cargo.toml'
# 与 build-v7.ps1 使用同一个缓存目录，并显式传给 Cargo，这样产物位置无需再向 Cargo 查询。
$targetDir = if ($env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR
} elseif ($env:HLS_V7_BUILD_CACHE) {
    Join-Path ([IO.Path]::GetFullPath($env:HLS_V7_BUILD_CACHE)) 'cargo-target'
} else {
    Join-Path $repo '.tool-cache\build-cache\cargo-target'
}
$previousFlags = $env:RUSTFLAGS
$env:RUSTFLAGS = '-C target-feature=+crt-static -C panic=abort'
try {
    # 根目录启动器和独立更新助手也要在没有系统 VC 运行库的电脑上启动，不能依赖 app/resources 内的 DLL。
    $bins = @('--bin', 'HLSDownloaderPreflight')
    if ($LauncherOutFile) { $bins += @('--bin', 'HLSDownloader') }
    if ($UpdaterOutFile) { $bins += @('--bin', 'HLSDownloaderUpdater') }
    & $cargo build --locked --release --manifest-path $manifest -p hls-native-clients @bins --target $target --target-dir $targetDir
    if ($LASTEXITCODE -ne 0) { throw "Installer preflight build failed: $LASTEXITCODE" }
} finally {
    $env:RUSTFLAGS = $previousFlags
}
Copy-Item -LiteralPath (Join-Path $targetDir "$target\release\HLSDownloaderPreflight.exe") -Destination $OutFile -Force
if ($LauncherOutFile) {
    Copy-Item -LiteralPath (Join-Path $targetDir "$target\release\HLSDownloader.exe") -Destination $LauncherOutFile -Force
}
if ($UpdaterOutFile) {
    Copy-Item -LiteralPath (Join-Path $targetDir "$target\release\HLSDownloaderUpdater.exe") -Destination $UpdaterOutFile -Force
}
