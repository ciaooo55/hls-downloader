[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$OutFile
)

# MSI 与便携升级会从临时目录直接运行安装前助手，干净 Windows 上未必有 VC 运行库，
# 因此静态链接 CRT；panic 直接终止，保持与此前 rustc 单文件构建一致。
# 显式 --target 让 RUSTFLAGS 只作用于这个助手，不影响共享缓存里的其他构建。
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$cargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
$cargo = if ($cargoCommand) { $cargoCommand.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if (-not (Test-Path -LiteralPath $cargo -PathType Leaf)) { throw "Cargo not found: $cargo" }
$target = 'x86_64-pc-windows-msvc'
$manifest = Join-Path $repo 'Cargo.toml'
$previousFlags = $env:RUSTFLAGS
$env:RUSTFLAGS = '-C target-feature=+crt-static -C panic=abort'
try {
    & $cargo build --locked --release --manifest-path $manifest -p hls-native-clients --bin HLSDownloaderPreflight --target $target
    if ($LASTEXITCODE -ne 0) { throw "Installer preflight build failed: $LASTEXITCODE" }
} finally {
    $env:RUSTFLAGS = $previousFlags
}
$targetDir = (& $cargo metadata --locked --format-version 1 --no-deps --manifest-path $manifest | ConvertFrom-Json).target_directory
Copy-Item -LiteralPath (Join-Path $targetDir "$target\release\HLSDownloaderPreflight.exe") -Destination $OutFile -Force
