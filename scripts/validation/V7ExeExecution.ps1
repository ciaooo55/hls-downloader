$v7UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\HLSDownloader'
$v7NativeKey = 'HKCU:\Software\HLS Downloader\Native'

function Get-V7InstalledProduct {
    if (!(Test-Path -LiteralPath $v7UninstallKey)) { return $null }
    $entry = Get-ItemProperty -LiteralPath $v7UninstallKey -ErrorAction Stop
    $dir = (Get-ItemProperty -LiteralPath $v7NativeKey -Name InstallDir -ErrorAction Stop).InstallDir
    return [pscustomobject]@{ version = $entry.DisplayVersion; directory = $dir.TrimEnd('\') }
}

function Invoke-V7ExeInstall([string]$Installer, [string]$Directory = '') {
    # NSIS consumes the remainder of the command line as /D, including spaces.
    $arguments = '/S'
    if ($Directory) { $arguments += " /D=$Directory" }
    $process = Start-Process -FilePath $Installer -ArgumentList $arguments -PassThru -WindowStyle Hidden
    if (!$process.WaitForExit(180000)) { throw 'EXE installation timed out.' }
    $process.Refresh()
    return $process.ExitCode
}

function Invoke-V7ExeUninstall([string]$Directory) {
    $product = Get-V7InstalledProduct
    if (!$product -or $product.directory -ne $Directory.TrimEnd('\')) {
        throw "Refusing to uninstall outside the isolated test directory: $Directory"
    }
    $uninstaller = Join-Path $Directory 'Uninstall.exe'
    $process = Start-Process -FilePath $uninstaller -ArgumentList '/S' -PassThru -WindowStyle Hidden
    if (!$process.WaitForExit(120000)) { throw 'EXE uninstaller timed out.' }
    $process.Refresh()
    if ($process.ExitCode -ne 0) { throw "EXE uninstall failed: $($process.ExitCode)" }
    # NSIS relaunches the uninstaller from a temporary path before deleting itself.
    $deadline = [DateTime]::UtcNow.AddSeconds(90)
    while ((Test-Path -LiteralPath $v7UninstallKey) -or (Test-Path -LiteralPath $uninstaller) -or
           (Test-Path -LiteralPath (Join-Path $Directory 'HLSDownloader.exe'))) {
        if ([DateTime]::UtcNow -ge $deadline) { throw 'EXE uninstall left product files or registration.' }
        Start-Sleep -Milliseconds 250
    }
    return 0
}
