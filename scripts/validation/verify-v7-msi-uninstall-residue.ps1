[CmdletBinding()]
param(
    # Fresh: install the candidate, run it, uninstall.
    # Upgrade: install the old release, run it, upgrade to the candidate, uninstall.
    # UpgradeRemoval: remove the candidate the way a later major upgrade does.
    [Parameter(Mandatory = $true)]
    [ValidateSet('Fresh', 'Upgrade', 'UpgradeRemoval')]
    [string]$Scenario,

    [Parameter(Mandatory = $true)]
    [string]$CandidateManifestPath,

    [string]$OldMsiPath = '',
    [string]$OldMsiUrl = 'https://github.com/ciaooo55/hls-downloader/releases/download/v10.1.0/HLSDownloader-10.1.0-Windows-x64.msi',
    [string]$OldMsiSha256 = '98c124dfadac1f7d44b82c8400870705253def047ddb91f11f66d2efaff48f44',
    [string]$ReportPath = ''
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'V7MsiInspection.ps1')
. (Join-Path $PSScriptRoot 'V7MsiExecution.ps1')
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$artifacts = Join-Path $repo 'artifacts\v7-productization\msi-uninstall-residue'
$utf8NoBom = New-Object Text.UTF8Encoding($false)
$started = (Get-Date).ToUniversalTime().ToString('o')
$steps = New-Object Collections.ArrayList
$name = $Scenario.ToLowerInvariant()
$installedProductCode = $null
$result = $null
$previousDataDir = $env:HLS_V7_DATA_DIR
$previousDownloadDir = $env:HLS_V7_DOWNLOAD_DIR
# The default per-user locations are the subject of this gate: the Presenter
# only writes its window state next to the program files when no data
# directory override is present.
$env:HLS_V7_DATA_DIR = $null
$env:HLS_V7_DOWNLOAD_DIR = $null
$installDir = Join-Path $env:LOCALAPPDATA 'HLSDownloader'
$dataDir = Join-Path $env:LOCALAPPDATA 'HLS Downloader\v7'
$uiStateNames = @('tray-close-hint.marker', 'window-geometry.properties')

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class V7ResidueWindows {
    private delegate bool EnumProc(IntPtr window, IntPtr parameter);
    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumProc callback, IntPtr parameter);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] private static extern bool PostMessageW(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
    public static int CloseVisibleWindows(uint processId) {
        List<IntPtr> windows = new List<IntPtr>();
        EnumWindows(delegate(IntPtr window, IntPtr parameter) {
            uint owner;
            GetWindowThreadProcessId(window, out owner);
            if (owner == processId && IsWindowVisible(window)) { windows.Add(window); }
            return true;
        }, IntPtr.Zero);
        foreach (IntPtr window in windows) { PostMessageW(window, 0x0010, IntPtr.Zero, IntPtr.Zero); }
        return windows.Count;
    }
}
'@

function Add-Step([string]$Name, [bool]$Passed, $Actual) {
    [void]$steps.Add([ordered]@{ name = $Name; passed = $Passed; actual = $Actual })
    if (-not $Passed) { throw "$Name failed: $Actual" }
}

function Resolve-FullPath([string]$Path, [string]$Base) {
    if ([IO.Path]::IsPathRooted($Path)) { return [IO.Path]::GetFullPath($Path) }
    return [IO.Path]::GetFullPath((Join-Path $Base $Path))
}

function Get-InstalledProcesses([string]$ProcessName) {
    return @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object {
        $_.ExecutablePath -and $_.ExecutablePath.StartsWith($installDir + '\', [StringComparison]::OrdinalIgnoreCase) -and
        (-not $ProcessName -or $_.Name -eq $ProcessName)
    })
}

function Stop-InstalledProcesses {
    if (Test-Path -LiteralPath $installDir -PathType Container) {
        & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $repo 'scripts\install\shutdown-running.ps1') -InstallDir $installDir | Out-Null
    }
    Get-InstalledProcesses '' | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    $deadline = (Get-Date).AddSeconds(15)
    while (@(Get-InstalledProcesses '').Count -gt 0 -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 250 }
}

function Get-DirectoryListing([string]$Root) {
    if (-not (Test-Path -LiteralPath $Root)) { return @() }
    return @(Get-ChildItem -LiteralPath $Root -Recurse -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName.Substring($Root.Length + 1) } | Sort-Object)
}

function Get-UiState {
    $state = [ordered]@{}
    foreach ($file in $uiStateNames) {
        $path = Join-Path $installDir $file
        $state[$file] = if (Test-Path -LiteralPath $path -PathType Leaf) { (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant() } else { 'missing' }
    }
    return $state
}

function Test-UiStatePresent {
    return @((Get-UiState).Values | Where-Object { $_ -eq 'missing' }).Count -eq 0
}

# Runs the installed application the way a user does and closes its window to
# the tray, which is what makes the Presenter write both window state files.
function Invoke-ApplicationSession([string]$Label) {
    $exe = Join-Path $installDir 'HLSDownloader.exe'
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "Installed application is missing: $exe" }
    # Hosted runner jobs forbid breakaway, so Windows starts the process.
    $environment = @([Environment]::GetEnvironmentVariables().GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" })
    $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{
        ShowWindow = [uint16]1
        CreateFlags = [uint32]0x01000000
        EnvironmentVariables = [string[]]$environment
        WinstationDesktop = 'winsta0\default'
    }
    $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine = ('"' + $exe + '"')
        CurrentDirectory = $installDir
        ProcessStartupInformation = $startup
    }
    if ($created.ReturnValue -ne 0) { throw "Installed application launch failed: $($created.ReturnValue)" }
    $deadline = (Get-Date).AddSeconds(60)
    do {
        Start-Sleep -Milliseconds 500
        $engine = Get-InstalledProcesses 'HLSDownloaderEngine.exe' | Select-Object -First 1
        $presenter = Get-InstalledProcesses 'HLSDownloaderPresenter.exe' | Select-Object -First 1
    } while ((-not $engine -or -not $presenter) -and (Get-Date) -lt $deadline)
    Add-Step "$Label-application-started" ([bool]$engine -and [bool]$presenter) ([ordered]@{ engine = [bool]$engine; presenter = [bool]$presenter })

    $closed = 0
    $deadline = (Get-Date).AddSeconds(45)
    while (-not (Test-UiStatePresent) -and (Get-Date) -lt $deadline) {
        $closed += [V7ResidueWindows]::CloseVisibleWindows([uint32]$presenter.ProcessId)
        Start-Sleep -Seconds 2
    }
    $source = 'application'
    if (-not (Test-UiStatePresent)) {
        # A runner without an interactive desktop never shows the window. The
        # MSI behaviour under test is the same for files of the same name.
        $source = 'planted-by-test'
        [IO.File]::WriteAllText((Join-Path $installDir 'tray-close-hint.marker'), "1`n", $utf8NoBom)
        [IO.File]::WriteAllText((Join-Path $installDir 'window-geometry.properties'), "width=1024`nheight=650`n", $utf8NoBom)
    }
    Stop-InstalledProcesses
    Add-Step "$Label-ui-state-present" (Test-UiStatePresent) ([ordered]@{ source = $source; windows_closed = $closed; files = (Get-UiState) })
    return $source
}

try {
    New-Item -ItemType Directory -Force -Path $artifacts | Out-Null
    $manifestPath = (Resolve-Path -LiteralPath $CandidateManifestPath).Path
    $manifest = [IO.File]::ReadAllText($manifestPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
    $candidate = Resolve-FullPath ([string]$manifest.artifacts.msi.path) (Split-Path $manifestPath -Parent)
    Add-Step 'candidate-msi-exists' (Test-Path -LiteralPath $candidate -PathType Leaf) $candidate
    $candidateHash = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash.ToLowerInvariant()
    Add-Step 'candidate-manifest-sha256' ($candidateHash -eq ([string]$manifest.artifacts.msi.sha256).ToLowerInvariant()) $candidateHash
    $candidateVersion = Get-V7MsiProperty $candidate 'ProductVersion'
    $candidateProductCode = Get-V7MsiProperty $candidate 'ProductCode'
    $upgradeCode = Get-V7MsiProperty $candidate 'UpgradeCode'

    if ($null -ne (Get-V7InstalledProduct $upgradeCode)) {
        throw 'The uninstall residue gate requires an isolated Windows test environment with no existing product in this upgrade family.'
    }
    if (Test-Path -LiteralPath $installDir) {
        throw "The uninstall residue gate requires an absent default install directory; existing data will not be overwritten: $installDir"
    }

    $oldHash = $null
    $uiStateSources = [ordered]@{}
    if ($Scenario -eq 'Upgrade') {
        $old = if ($OldMsiPath) { (Resolve-Path -LiteralPath $OldMsiPath).Path } else { Join-Path $artifacts 'HLSDownloader-10.1.0-Windows-x64.msi' }
        if (-not (Test-Path -LiteralPath $old -PathType Leaf)) { Invoke-WebRequest -Uri $OldMsiUrl -OutFile $old -UseBasicParsing }
        $oldHash = (Get-FileHash -LiteralPath $old -Algorithm SHA256).Hash.ToLowerInvariant()
        Add-Step 'old-msi-sha256' ($oldHash -eq $OldMsiSha256.ToLowerInvariant()) $oldHash
        $oldVersion = Get-V7MsiProperty $old 'ProductVersion'
        $exit = Invoke-V7Msi @('/i', $old, '/qn') (Join-Path $artifacts "$name-install-old.log")
        Add-Step 'install-old-exit' ($exit -in @(0, 3010, 1641)) $exit
        $oldProduct = Get-V7InstalledProduct $upgradeCode
        Add-Step 'old-product-registered' ($null -ne $oldProduct -and $oldProduct.version -eq $oldVersion) $oldProduct
        $installedProductCode = $oldProduct.product_code
        Add-Step 'old-product-in-default-directory' (Test-Path -LiteralPath (Join-Path $installDir 'HLSDownloader.exe') -PathType Leaf) $installDir

        $uiStateSources['old'] = Invoke-ApplicationSession 'old'
        $uiStateBefore = Get-UiState
        $dataBefore = @(Get-DirectoryListing $dataDir)
        Add-Step 'old-user-database-present' (Test-Path -LiteralPath (Join-Path $dataDir 'data.db') -PathType Leaf) $dataDir

        $exit = Invoke-V7Msi @('/i', $candidate, '/qn') (Join-Path $artifacts "$name-upgrade-candidate.log")
        Add-Step 'upgrade-exit' ($exit -in @(0, 3010, 1641)) $exit
        $afterProduct = Get-V7InstalledProduct $upgradeCode
        if ($afterProduct.product_code -eq $candidateProductCode) { $installedProductCode = $candidateProductCode }
        Add-Step 'product-upgraded' ($afterProduct.version -eq $candidateVersion -and $afterProduct.product_code -eq $candidateProductCode) $afterProduct
        $uiStateAfter = Get-UiState
        Add-Step 'upgrade-keeps-window-state' ((($uiStateAfter.Values) -join ',') -eq (($uiStateBefore.Values) -join ',')) $uiStateAfter
        # SQLite sidecars and lock files legitimately come and go with the process.
        $dataMissing = @($dataBefore | Where-Object { $_ -notmatch '(-wal|-shm|\.lock|\.tmp)$' -and -not (Test-Path -LiteralPath (Join-Path $dataDir $_)) })
        Add-Step 'upgrade-keeps-user-data' ($dataBefore.Count -gt 0 -and $dataMissing.Count -eq 0) ([ordered]@{ entries = $dataBefore.Count; missing = $dataMissing })
        $uiStateSources['candidate'] = Invoke-ApplicationSession 'candidate'
    } else {
        $exit = Invoke-V7Msi @('/i', $candidate, '/qn') (Join-Path $artifacts "$name-install-candidate.log")
        Add-Step 'install-candidate-exit' ($exit -in @(0, 3010, 1641)) $exit
        $product = Get-V7InstalledProduct $upgradeCode
        Add-Step 'candidate-registered' ($null -ne $product -and $product.product_code -eq $candidateProductCode) $product
        $installedProductCode = $candidateProductCode
        Add-Step 'candidate-in-default-directory' (Test-Path -LiteralPath (Join-Path $installDir 'HLSDownloader.exe') -PathType Leaf) $installDir
        $uiStateSources['candidate'] = Invoke-ApplicationSession 'candidate'
    }

    Stop-InstalledProcesses
    $uiStateBeforeRemoval = Get-UiState
    $dataBeforeRemoval = @(Get-DirectoryListing $dataDir)
    $removal = @('/x', $installedProductCode, '/qn')
    if ($Scenario -eq 'UpgradeRemoval') {
        # RemoveExistingProducts passes this property to the product it removes.
        $removal += 'UPGRADINGPRODUCTCODE=' + [guid]::NewGuid().ToString('B').ToUpperInvariant()
    }
    $uninstallExit = Invoke-V7Msi $removal (Join-Path $artifacts "$name-uninstall.log")
    Add-Step 'uninstall-exit' ($uninstallExit -eq 0) $uninstallExit
    Add-Step 'product-unregistered' ($null -eq (Get-V7InstalledProduct $upgradeCode)) $installedProductCode
    $installedProductCode = $null
    $remaining = @(Get-DirectoryListing $installDir)
    if ($Scenario -eq 'UpgradeRemoval') {
        $uiStateAfterRemoval = Get-UiState
        Add-Step 'upgrade-removal-keeps-window-state' (
            (($uiStateAfterRemoval.Values) -join ',') -eq (($uiStateBeforeRemoval.Values) -join ',') -and
            (($remaining | Sort-Object) -join ',') -eq (($uiStateNames | Sort-Object) -join ',')
        ) ([ordered]@{ files = $uiStateAfterRemoval; remaining = $remaining })
        Remove-Item -LiteralPath $installDir -Recurse -Force
    } else {
        Add-Step 'install-directory-absent' (-not (Test-Path -LiteralPath $installDir)) ([ordered]@{ install_dir = $installDir; remaining = $remaining })
    }
    $dataMissing = @($dataBeforeRemoval | Where-Object { -not (Test-Path -LiteralPath (Join-Path $dataDir $_)) })
    Add-Step 'uninstall-keeps-user-data' ($dataBeforeRemoval.Count -gt 0 -and $dataMissing.Count -eq 0) ([ordered]@{ data_dir = $dataDir; entries = $dataBeforeRemoval.Count; missing = $dataMissing })

    $result = [ordered]@{ schema = 1; scenario = $Scenario; status = 'passed'; source_commit = [string]$manifest.source_commit; candidate_manifest_sha256 = (Get-FileHash $manifestPath -Algorithm SHA256).Hash.ToLowerInvariant(); candidate_msi_sha256 = $candidateHash; candidate_version = $candidateVersion; old_msi_sha256 = $oldHash; install_dir = $installDir; data_dir = $dataDir; ui_state_sources = $uiStateSources; os = [string](Get-CimInstance Win32_OperatingSystem).Caption; os_architecture = [string](Get-CimInstance Win32_OperatingSystem).OSArchitecture; started_at = $started; finished_at = (Get-Date).ToUniversalTime().ToString('o'); steps = $steps }
} catch {
    $result = [ordered]@{ schema = 1; scenario = $Scenario; status = 'failed'; install_dir = $installDir; data_dir = $dataDir; started_at = $started; finished_at = (Get-Date).ToUniversalTime().ToString('o'); error = $_.Exception.Message; steps = $steps }
} finally {
    try { Stop-InstalledProcesses } catch { }
    if ($installedProductCode) {
        try { [void](Invoke-V7Msi @('/x', $installedProductCode, '/qn') (Join-Path $artifacts "$name-cleanup.log")) } catch { }
    }
    if (-not $ReportPath) { $ReportPath = Join-Path $artifacts "$name.json" }
    $report = Resolve-FullPath $ReportPath $repo
    New-Item -ItemType Directory -Force -Path (Split-Path $report -Parent) | Out-Null
    [IO.File]::WriteAllText($report, ($result | ConvertTo-Json -Depth 8), $utf8NoBom)
    $result | ConvertTo-Json -Depth 8
    $env:HLS_V7_DATA_DIR = $previousDataDir
    $env:HLS_V7_DOWNLOAD_DIR = $previousDownloadDir
}

if ($result.status -ne 'passed') { exit 1 }
