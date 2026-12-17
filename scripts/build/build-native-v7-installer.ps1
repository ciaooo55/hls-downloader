[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$AppImage,
    [Parameter(Mandatory=$true)][string]$OutExe,
    [Parameter(Mandatory=$true)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$ProductVersion,
    [Parameter(Mandatory=$true)][string]$PreflightPath,
    [string]$CertificateThumbprint = '',
    [ValidateSet('CurrentUser','LocalMachine')][string]$CertificateStore = 'CurrentUser',
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [string]$SignToolPath = ''
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path "$PSScriptRoot\..\..").Path
$image = (Resolve-Path -LiteralPath $AppImage).Path.TrimEnd('\')
$helper = (Resolve-Path -LiteralPath $PreflightPath).Path
$OutExe = [IO.Path]::GetFullPath($OutExe)
if (!$OutExe.StartsWith($repo + '\', [StringComparison]::OrdinalIgnoreCase) -or
    $OutExe.StartsWith($image + '\', [StringComparison]::OrdinalIgnoreCase) -or
    [IO.Path]::GetExtension($OutExe) -ne '.exe') { throw "Invalid installer destination: $OutExe" }
Import-Module "$PSScriptRoot\..\release\V7ReleaseScope.psm1" -Force
foreach ($file in Get-V7InstalledExecutables) {
    if (!(Test-Path -LiteralPath (Join-Path $image $file) -PathType Leaf)) { throw "Missing executable: $file" }
}
$cache = if ($env:HLS_V7_BUILD_CACHE) { $env:HLS_V7_BUILD_CACHE } else { "$repo\.tool-cache\build-cache" }
$archive = Join-Path $cache 'nsis-3.13.zip'
[void][IO.Directory]::CreateDirectory($cache)
if (!(Test-Path -LiteralPath $archive)) {
    Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/tauri-apps/binary-releases/releases/download/nsis-3.13/nsis-3.13.zip' -OutFile $archive
}
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne 'BA63DFFC4410EE89193E1CB5A41989991BD77C61068DA17E3156D136B7B0B3D8') {
    throw "NSIS SHA-256 mismatch: $archive"
}
$dir = Join-Path (Split-Path $OutExe) ('.nsis-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($dir)
try {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::ExtractToDirectory($archive, $dir)
    # Derive installation, rollback and removal from exactly the same file list.
    $files = @(Get-ChildItem -LiteralPath $image -File -Recurse -Force | Sort-Object FullName)
    $entries = @($files | ForEach-Object { $_.FullName.Substring($image.Length + 1) })
    # Keep the cleanup engine and uninstall entry available if a file cannot be removed.
    $engine = 'app\resources\HLSDownloaderEngine.exe'
    $entries = @($entries | Where-Object { $_ -ne $engine }) + @($engine, 'Uninstall.exe')
    $lines = @('!macro Payload Operation')
    foreach ($entry in $entries) {
        if ($entry -match '[$"]|(?i)\.msi$|^portable$') { throw "Unexpected payload: $entry" }
        $lines += '  !insertmacro ${Operation} "' + $entry + '"'
    }
    $folders = @(Get-ChildItem -LiteralPath $image -Directory -Recurse -Force | Sort-Object FullName |
        ForEach-Object { $_.FullName.Substring($image.Length + 1) })
    $lines += '!macroend','!macro CheckFolders','  !insertmacro CheckFolder "$INSTDIR"'
    foreach ($folder in $folders) {
        $lines += '  !insertmacro CheckFolder "$INSTDIR\' + $folder + '"'
    }
    $lines += '!macroend','!macro RemoveFolders'
    [array]::Reverse($folders)
    foreach ($folder in $folders) {
        $lines += '  RMDir "$INSTDIR\' + $folder + '"'
    }
    $lines += '!macroend'
    [IO.File]::WriteAllLines("$dir\payload.nsh", $lines, [Text.UTF8Encoding]::new($true))
    $compiler = "$dir\nsis-3.13\makensis.exe"
    & $compiler /V2 /INPUTCHARSET UTF8 "/DIMAGE=$image" "/DVERSION=$ProductVersion" "/DHELPER=$helper" "/DROOT=$repo" "/DWORK=$dir" "$PSScriptRoot\installer.nsi"
    if ($LASTEXITCODE -ne 0) { throw "NSIS compilation failed: $LASTEXITCODE" }
    $built = "$dir\HLSDownloader.exe"
    if ($CertificateThumbprint) {
        & "$repo\scripts\release\sign-v7-authenticode.ps1" -Path $built -CertificateThumbprint $CertificateThumbprint -CertificateStore $CertificateStore -TimestampUrl $TimestampUrl -SignToolPath $SignToolPath
        if ($LASTEXITCODE -ne 0) { throw 'Installer signing failed.' }
    }
    [IO.File]::Copy($built, $OutExe, $true)
} finally {
    Remove-Item -LiteralPath $dir -Recurse -Force
}
