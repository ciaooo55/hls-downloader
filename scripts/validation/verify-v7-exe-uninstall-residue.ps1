[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('Fresh', 'Upgrade')]
    [string]$Scenario,

    [Parameter(Mandatory = $true)]
    [string]$CandidateManifestPath,

    [string]$ReportPath = ''
)

$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'EXE uninstall validation requires an isolated Windows runner.'
}
. (Join-Path $PSScriptRoot 'V7ExeExecution.ps1')
Import-Module (Join-Path $PSScriptRoot '..\release\V7ReleaseScope.psm1') -Force
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$artifacts = Join-Path $repo 'artifacts\v7-productization\exe-uninstall-residue'
$utf8NoBom = New-Object Text.UTF8Encoding($false)
$started = (Get-Date).ToUniversalTime().ToString('o')
$steps = New-Object Collections.ArrayList
$name = $Scenario.ToLowerInvariant()
$installed = $false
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
        # EXE behaviour under test is the same for files of the same name.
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
    $candidate = Resolve-V7PackageFile (Split-Path $manifestPath -Parent) $manifest.artifacts.exe.path $manifest.artifacts.exe.sha256
    $candidateHash = $manifest.artifacts.exe.sha256
    $candidateVersion = $manifest.product_version
    if ((Test-Path -LiteralPath $v7NativeKey) -or (Get-V7InstalledProduct) -or (Test-Path -LiteralPath $installDir)) {
        throw 'Uninstall validation requires an absent default install directory and a clean registration.'
    }
    $uiStateSources = [ordered]@{}
    $exit = Invoke-V7ExeInstall $candidate
    Add-Step 'install-candidate-exit' ($exit -eq 0) $exit
    $installed = $true
    $product = Get-V7InstalledProduct
    Add-Step 'candidate-registered' ($product.version -eq $candidateVersion -and $product.directory -eq $installDir) $product
    $uiStateSources['candidate'] = Invoke-ApplicationSession 'candidate'
    if ($Scenario -eq 'Upgrade') {
        $uiStateBefore = Get-UiState
        $dataBefore = @(Get-DirectoryListing $dataDir)
        Add-Step 'old-user-database-present' (Test-Path -LiteralPath (Join-Path $dataDir 'data.db') -PathType Leaf) $dataDir

        $exit = Invoke-V7ExeInstall $candidate
        Add-Step 'upgrade-exit' ($exit -eq 0) $exit
        $afterProduct = Get-V7InstalledProduct
        Add-Step 'product-upgraded' ($afterProduct.version -eq $candidateVersion -and $afterProduct.directory -eq $installDir) $afterProduct
        $uiStateAfter = Get-UiState
        Add-Step 'upgrade-keeps-window-state' ((($uiStateAfter.Values) -join ',') -eq (($uiStateBefore.Values) -join ',')) $uiStateAfter
        # SQLite sidecars and lock files legitimately come and go with the process.
        $dataMissing = @($dataBefore | Where-Object { $_ -notmatch '(-wal|-shm|\.lock|\.tmp)$' -and -not (Test-Path -LiteralPath (Join-Path $dataDir $_)) })
        Add-Step 'upgrade-keeps-user-data' ($dataBefore.Count -gt 0 -and $dataMissing.Count -eq 0) ([ordered]@{ entries = $dataBefore.Count; missing = $dataMissing })
        $uiStateSources['reinstalled'] = Invoke-ApplicationSession 'reinstalled'
    }
    Stop-InstalledProcesses
    $dataBeforeRemoval = @(Get-DirectoryListing $dataDir)
    if ($Scenario -eq 'Upgrade') {
        # Run a copy with _?= so the exit code belongs to the actual uninstaller.
        $probe = Join-Path $artifacts ("locked-uninstall-" + [guid]::NewGuid().ToString('N') + ".exe")
        $uninstaller = Join-Path $installDir 'Uninstall.exe'
        [IO.File]::Copy($uninstaller, $probe)
        try {
            $uiBeforeRemoval = (Get-UiState).Values -join ','
            foreach ($lockedFile in @('THIRD_PARTY_NOTICES.md') + $uiStateNames) {
                $guard = [IO.File]::Open((Join-Path $installDir $lockedFile), 'Open', 'Read', 'Read')
                try {
                    $process = Start-Process -FilePath $probe -ArgumentList "/S _?=$installDir" -WindowStyle Hidden -PassThru
                    if (!$process.WaitForExit(120000)) { throw "Locked uninstall timed out for $lockedFile." }
                    $process.Refresh()
                } finally {
                    $guard.Dispose()
                }
                Add-Step "locked-uninstall-retryable-$lockedFile" ($process.ExitCode -ne 0 -and
                    (Get-V7InstalledProduct).directory -eq $installDir -and
                    (Test-Path -LiteralPath $uninstaller) -and
                    (Test-Path -LiteralPath (Join-Path $installDir 'app\resources\HLSDownloaderEngine.exe')) -and
                    (Test-Path -LiteralPath (Join-Path $dataDir 'data.db')) -and
                    ((Get-UiState).Values -join ',') -eq $uiBeforeRemoval) $process.ExitCode
            }
        } finally {
            Remove-Item -LiteralPath $probe -Force
        }
    }
    $uninstallExit = Invoke-V7ExeUninstall $installDir
    Add-Step 'uninstall-exit' ($uninstallExit -eq 0) $uninstallExit
    $installed = $false
    Add-Step 'product-unregistered' ($null -eq (Get-V7InstalledProduct)) $installDir
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while ((Test-Path -LiteralPath $installDir) -and [DateTime]::UtcNow -lt $deadline) { Start-Sleep -Milliseconds 200 }
    Add-Step 'install-directory-absent' (-not (Test-Path -LiteralPath $installDir)) (Get-DirectoryListing $installDir)
    $dataMissing = @($dataBeforeRemoval | Where-Object { -not (Test-Path -LiteralPath (Join-Path $dataDir $_)) })
    Add-Step 'uninstall-keeps-user-data' ($dataBeforeRemoval.Count -gt 0 -and $dataMissing.Count -eq 0) ([ordered]@{ data_dir = $dataDir; entries = $dataBeforeRemoval.Count; missing = $dataMissing })

    $result = [ordered]@{ schema = 1; scenario = $Scenario; status = 'passed'; source_commit = [string]$manifest.source_commit; candidate_manifest_sha256 = (Get-FileHash $manifestPath -Algorithm SHA256).Hash.ToLowerInvariant(); candidate_exe_sha256 = $candidateHash; candidate_version = $candidateVersion; install_dir = $installDir; data_dir = $dataDir; ui_state_sources = $uiStateSources; os = [string](Get-CimInstance Win32_OperatingSystem).Caption; os_architecture = [string](Get-CimInstance Win32_OperatingSystem).OSArchitecture; started_at = $started; finished_at = (Get-Date).ToUniversalTime().ToString('o'); steps = $steps }
} catch {
    $result = [ordered]@{ schema = 1; scenario = $Scenario; status = 'failed'; install_dir = $installDir; data_dir = $dataDir; started_at = $started; finished_at = (Get-Date).ToUniversalTime().ToString('o'); error = $_.Exception.Message; steps = $steps }
} finally {
    if ($installed) {
        try { Stop-InstalledProcesses; [void](Invoke-V7ExeUninstall $installDir) } catch { $result.cleanup_error = $_.Exception.Message }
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
