[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('Upgrade', 'FailureRollback')]
    [string]$Scenario,

    [Parameter(Mandatory = $true)]
    [string]$CandidateManifestPath,

    [string]$InstallDir = '',
    [ValidateSet('Direct', 'Wmi')]
    [string]$ApplicationLaunchMode = 'Direct',
    [string]$ReportPath = ''
)

$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'EXE lifecycle validation requires an isolated Windows runner.'
}
. (Join-Path $PSScriptRoot 'V7ExeExecution.ps1')
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$artifacts = Join-Path $repo 'artifacts\v7-productization\exe-lifecycle'
$utf8NoBom = New-Object Text.UTF8Encoding($false)
$started = (Get-Date).ToUniversalTime().ToString('o')
$steps = New-Object Collections.ArrayList
$installed = $false
$result = $null
$previousDataDir = $env:HLS_V7_DATA_DIR
$previousDownloadDir = $env:HLS_V7_DOWNLOAD_DIR
Import-Module (Join-Path $PSScriptRoot '..\release\V7VersionContract.psm1') -Force
Import-Module (Join-Path $PSScriptRoot '..\release\V7ReleaseScope.psm1') -Force

$expectedInstallDir = [IO.Path]::GetFullPath((Join-Path $repo ('.tool-cache\test-tmp\exe-lifecycle-' + $Scenario.ToLowerInvariant()))).TrimEnd('\', '/')
if ([String]::IsNullOrWhiteSpace($InstallDir)) { $InstallDir = $expectedInstallDir }
$InstallDir = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\', '/')
if (-not [String]::Equals($InstallDir, $expectedInstallDir, [StringComparison]::OrdinalIgnoreCase)) {
    throw "EXE lifecycle install directory must be exactly ${expectedInstallDir}: $InstallDir"
}
if (Test-Path -LiteralPath $InstallDir) {
    throw "EXE lifecycle requires an absent test directory; existing data will not be overwritten: $InstallDir"
}

function Add-Step([string]$Name, [bool]$Passed, $Actual) {
    [void]$steps.Add([ordered]@{ name = $Name; passed = $Passed; actual = $Actual })
    if (-not $Passed) { throw "$Name failed: $Actual" }
}

function Resolve-FullPath([string]$Path, [string]$Base) {
    if ([IO.Path]::IsPathRooted($Path)) { return [IO.Path]::GetFullPath($Path) }
    return [IO.Path]::GetFullPath((Join-Path $Base $Path))
}

function Get-RegistrationState {
    $parents = @(
        'HKCU:\Software\Google\Chrome\NativeMessagingHosts',
        'HKCU:\Software\Microsoft\Edge\NativeMessagingHosts',
        'HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts',
        'HKCU:\Software\Chromium\NativeMessagingHosts',
        'HKCU:\Software\Vivaldi\NativeMessagingHosts',
        'HKCU:\Software\Opera Software\NativeMessagingHosts',
        'HKCU:\Software\Mozilla\NativeMessagingHosts'
    )
    return @($parents | ForEach-Object {
        # Use the .NET Registry API to see keys just written by the installer.
        $relative = $_ -replace '^HKCU:\\', ''
        $parentKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($relative)
        if ($null -ne $parentKey) {
            try {
                $parentKey.GetSubKeyNames() | Where-Object { $_ -match 'hls.?downloader' } | Sort-Object | ForEach-Object { "HKEY_CURRENT_USER\$relative\$_" }
            } finally {
                $parentKey.Dispose()
            }
        }
    })
}

function Get-ShortcutState {
    $roots = @([Environment]::GetFolderPath('Desktop'), [Environment]::GetFolderPath('StartMenu'))
    return @($roots | ForEach-Object {
        if (Test-Path -LiteralPath $_) { Get-ChildItem -LiteralPath $_ -Filter '*HLS*Downloader*.lnk' -File -Recurse -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName }
    })
}

function Start-InstalledApplication([string]$Root) {
    $exe = Join-Path $Root 'HLSDownloader.exe'
    if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "Installed application is missing: $exe" }
    if ($ApplicationLaunchMode -eq 'Wmi') {
        # Hosted runner jobs forbid breakaway. Start the installed application
        # through Windows with the fixture environment, preserving the real
        # Launcher -> Presenter -> Core chain and all production launch flags.
        $environment = @([Environment]::GetEnvironmentVariables().GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" })
        $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly -Property @{
            ShowWindow = [uint16]0
            CreateFlags = [uint32]0x01000000
            EnvironmentVariables = [string[]]$environment
            WinstationDesktop = 'winsta0\default'
        }
        $created = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
            CommandLine = ('"' + $exe + '"')
            CurrentDirectory = $Root
            ProcessStartupInformation = $startup
        }
        if ($created.ReturnValue -ne 0) { throw "Installed application WMI launch failed: $($created.ReturnValue)" }
        $launcher = [pscustomobject]@{ Id = [int]$created.ProcessId }
    } else {
        $launcher = Start-Process -FilePath $exe -WorkingDirectory $Root -WindowStyle Hidden -PassThru
    }
    $deadline = (Get-Date).AddSeconds(60)
    do {
        Start-Sleep -Milliseconds 250
        $engine = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object {
            $_.Name -eq 'HLSDownloaderEngine.exe' -and $_.ExecutablePath -and $_.ExecutablePath.StartsWith($Root + '\', [StringComparison]::OrdinalIgnoreCase)
        }) | Select-Object -First 1
        $presenter = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object {
            $_.Name -eq 'HLSDownloaderPresenter.exe' -and $_.ExecutablePath -and $_.ExecutablePath.StartsWith($Root + '\', [StringComparison]::OrdinalIgnoreCase)
        }) | Select-Object -First 1
    } while ((-not $engine -or -not $presenter) -and (Get-Date) -lt $deadline)
    if (-not $engine -or -not $presenter) {
        $diagnostic = [ordered]@{
            install_dir = $Root
            launcher_pid = [int]$launcher.Id
            engine_found = [bool]$engine
            presenter_found = [bool]$presenter
            observed_processes = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like 'HLSDownloader*' } |
                Select-Object Name, ProcessId, ParentProcessId, SessionId, ExecutablePath, CommandLine)
            installed_components = [ordered]@{}
        }
        foreach ($name in Get-V7InstalledExecutables) {
            $path = Join-Path $Root $name
            $diagnostic.installed_components[$name] = if (Test-Path -LiteralPath $path -PathType Leaf) {
                (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
            } else { 'missing' }
        }
        if (-not $engine) {
            # Diagnostic only: preserve the failed Launcher -> Presenter -> Core
            # verdict, then capture the installed Core's own startup error.
            $stderr = Join-Path $artifacts "$($Scenario.ToLowerInvariant())-startup-core.stderr.log"
            $stdout = Join-Path $artifacts "$($Scenario.ToLowerInvariant())-startup-core.stdout.log"
            $probe = Start-Process -FilePath (Join-Path $Root 'app\resources\HLSDownloaderEngine.exe') -WorkingDirectory (Join-Path $Root 'app\resources') -WindowStyle Hidden -RedirectStandardError $stderr -RedirectStandardOutput $stdout -PassThru
            $exited = $probe.WaitForExit(3000)
            $diagnostic.direct_core_probe = [ordered]@{ exited = $exited; exit_code = $(if ($exited) { $probe.ExitCode } else { $null }) }
            if (-not $exited) { Stop-Process -Id $probe.Id -Force -ErrorAction SilentlyContinue }
            $diagnostic.direct_core_probe.stderr = @(Get-Content -LiteralPath $stderr -Tail 30 -ErrorAction SilentlyContinue)
        }
        $coreLog = Join-Path $env:HLS_V7_DATA_DIR 'logs\core.jsonl'
        $diagnostic.core_runtime_log_tail = @(Get-Content -LiteralPath $coreLog -Tail 20 -ErrorAction SilentlyContinue)
        Add-Step 'application-startup' $false $diagnostic
    }
    return [ordered]@{ launcher_pid = [int]$launcher.Id; engine_pid = [int]$engine.ProcessId; presenter_pid = [int]$presenter.ProcessId }
}

function Stop-InstalledProcesses([string]$Root) {
    @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object {
        $_.ExecutablePath -and $_.ExecutablePath.StartsWith($Root + '\', [StringComparison]::OrdinalIgnoreCase)
    }) | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

function Get-FreeTcpPort {
    $listener = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Loopback, 0)
    try { $listener.Start(); return ([Net.IPEndPoint]$listener.LocalEndpoint).Port }
    finally { $listener.Stop() }
}

function Invoke-CheckpointFixture([string]$Mode, [string]$Engine, [string]$Report) {
    $arguments = @(
        (Join-Path $repo 'scripts\validation\msi_checkpoint_fixture.py'), '--mode', $Mode,
        '--engine', $Engine, '--root', $fixtureRoot, '--state', $fixtureState,
        '--report', $Report, '--core-port', [string]$corePort, '--origin-port', [string]$originPort
    )
    & $python @arguments | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "EXE checkpoint fixture $Mode failed with exit code $LASTEXITCODE." }
    return [IO.File]::ReadAllText($Report, [Text.Encoding]::UTF8) | ConvertFrom-Json
}

if ((Test-Path -LiteralPath $v7NativeKey) -or (Get-V7InstalledProduct)) {
    throw 'EXE lifecycle validation requires a clean installation state.'
}

try {
    New-Item -ItemType Directory -Force -Path $artifacts | Out-Null
    $pythonCommand = Get-Command $(if ($env:HLS_V7_PYTHON) { $env:HLS_V7_PYTHON } else { 'python.exe' }) -ErrorAction Stop
    $python = $pythonCommand.Source
    $fixtureRoot = Join-Path $artifacts "$($Scenario.ToLowerInvariant())-checkpoint"
    $fixtureState = Join-Path $fixtureRoot 'task-state.json'
    if (Test-Path -LiteralPath $fixtureRoot) { throw 'Checkpoint directory already exists.' }
    New-Item -ItemType Directory -Force -Path $fixtureRoot | Out-Null
    $env:HLS_V7_DATA_DIR = Join-Path $fixtureRoot 'data'
    $env:HLS_V7_DOWNLOAD_DIR = Join-Path $fixtureRoot 'downloads'
    $corePort = Get-FreeTcpPort
    $originPort = Get-FreeTcpPort
    $manifestPath = (Resolve-Path -LiteralPath $CandidateManifestPath).Path
    $manifest = [IO.File]::ReadAllText($manifestPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
    $candidate = Resolve-V7PackageFile (Split-Path $manifestPath -Parent) $manifest.artifacts.exe.path $manifest.artifacts.exe.sha256
    $candidateHash = $manifest.artifacts.exe.sha256
    $expectedCandidateVersion = Resolve-V7CandidateVersion -RepositoryRoot $repo -CandidateManifest $manifest
    $candidateVersion = (Get-Item -LiteralPath $candidate).VersionInfo.ProductVersion
    [void](Assert-V7CandidateExeVersion -ExpectedVersion $expectedCandidateVersion -ExeProductVersion $candidateVersion)
    Add-Step 'candidate-exe-version' $true $candidateVersion

    # No earlier NSIS release exists yet. Reinstall the exact candidate over its
    # own custom directory and verify that damaged files and metadata are replaced.
    $exit = Invoke-V7ExeInstall $candidate $InstallDir
    Add-Step 'install-baseline-exit' ($exit -eq 0) $exit
    $installed = $true
    $baseline = Get-V7InstalledProduct
    Add-Step 'baseline-registered' ($baseline.version -eq $expectedCandidateVersion -and $baseline.directory -eq $InstallDir) $baseline
    $enginePath = Join-Path $InstallDir 'app\resources\HLSDownloaderEngine.exe'
    $engineBefore = (Get-FileHash -LiteralPath $enginePath -Algorithm SHA256).Hash.ToLowerInvariant()
    $registrationBefore = @(Get-RegistrationState)
    $checkpointBefore = Invoke-CheckpointFixture 'create-pause' $enginePath (Join-Path $fixtureRoot 'before.json')
    Add-Step 'real-task-checkpoint-created' (
        $checkpointBefore.status -eq 'paused' -and
        [int64]$checkpointBefore.downloaded_bytes -gt 0 -and
        [int]$checkpointBefore.active_workers -eq 0
    ) $checkpointBefore

    $icon = Join-Path $InstallDir 'app\resources\app-icon.ico'
    if ($Scenario -eq 'Upgrade') {
        $beforeProcess = Start-InstalledApplication $InstallDir
        & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $repo 'scripts\install\shutdown-running.ps1') -InstallDir $InstallDir
        Add-Step 'checkpointed-process-shutdown' ($LASTEXITCODE -eq 0) $LASTEXITCODE
        Add-Step 'old-engine-process-ended' ($null -eq (Get-Process -Id $beforeProcess.engine_pid -ErrorAction SilentlyContinue)) $beforeProcess.engine_pid
        Add-Step 'old-presenter-process-ended' ($null -eq (Get-Process -Id $beforeProcess.presenter_pid -ErrorAction SilentlyContinue)) $beforeProcess.presenter_pid
        $iconHash = (Get-FileHash -LiteralPath $icon).Hash
        [IO.File]::WriteAllText($icon, 'damaged')
        Set-ItemProperty -LiteralPath $v7UninstallKey -Name DisplayVersion -Value '0.0.1'
        $exit = Invoke-V7ExeInstall $candidate
        Add-Step 'upgrade-exit' ($exit -eq 0) $exit
        $afterProduct = Get-V7InstalledProduct
        Add-Step 'product-upgraded' ($afterProduct.version -eq $expectedCandidateVersion -and
            $afterProduct.directory -eq $InstallDir -and (Get-FileHash -LiteralPath $icon).Hash -eq $iconHash) $afterProduct
        Add-Step 'old-application-process-ended' ($null -eq (Get-Process -Id $beforeProcess.launcher_pid -ErrorAction SilentlyContinue)) $beforeProcess.launcher_pid
        $afterProcess = Start-InstalledApplication $InstallDir
        Add-Step 'application-process-restarted' ($afterProcess.engine_pid -ne $beforeProcess.engine_pid -and $afterProcess.presenter_pid -ne $beforeProcess.presenter_pid) $afterProcess
        Stop-InstalledProcesses $InstallDir
        $checkpointAfter = Invoke-CheckpointFixture 'verify-resume' $enginePath (Join-Path $fixtureRoot 'after-upgrade.json')
        Add-Step 'task-restored-and-resumed' (
            $checkpointAfter.task_id -eq $checkpointBefore.task_id -and
            [int64]$checkpointAfter.downloaded_bytes -ge [int64]$checkpointBefore.downloaded_bytes -and
            $checkpointAfter.status -eq 'completed'
        ) $checkpointAfter
        Add-Step 'resumed-file-sha256' (
            [string]$checkpointAfter.file_sha256 -match '^[0-9a-f]{64}$' -and
            $checkpointAfter.file_sha256 -eq $checkpointAfter.expected_sha256
        ) $checkpointAfter
        Add-Step 'registration-present' (@(Get-RegistrationState).Count -gt 0) (Get-RegistrationState)
        Add-Step 'shortcuts-present' (@(Get-ShortcutState).Count -gt 0) (Get-ShortcutState)
    } else {
        $marker = Join-Path $InstallDir 'portable'
        New-Item -ItemType File -Path $marker | Out-Null
        try {
            $exit = Invoke-V7ExeInstall $candidate $InstallDir
            Add-Step 'portable-rejected' ($exit -ne 0 -and (Test-Path -LiteralPath $marker)) $exit
        } finally {
            Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue
        }

        [IO.File]::WriteAllText($icon, [guid]::NewGuid().ToString())
        $iconBefore = (Get-FileHash -LiteralPath $icon).Hash
        # The shortcut is written after the entire payload has been replaced.
        $shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'HLS Downloader\HLS Downloader.lnk'
        $shortcutBefore = (Get-FileHash -LiteralPath $shortcut).Hash
        $guard = [IO.File]::Open($shortcut, 'Open', 'Read', 'Read')
        try {
            $exit = Invoke-V7ExeInstall $candidate $InstallDir
        } finally {
            $guard.Dispose()
        }
        Add-Step 'locked-shortcut-rollback' ($exit -ne 0 -and
            (Get-FileHash -LiteralPath $shortcut).Hash -eq $shortcutBefore -and
            (Get-FileHash -LiteralPath $icon).Hash -eq $iconBefore) $exit

        # The sorted payload publishes the icon before the notices. Denying the
        # later rename forces rollback after preflight and file replacement.
        $watcher = [IO.FileSystemWatcher]::new((Split-Path $icon), (Split-Path $icon -Leaf))
        $eventId = 'icon-' + [guid]::NewGuid().ToString()
        $guard = $null
        try {
            Register-ObjectEvent -InputObject $watcher -EventName Created -SourceIdentifier $eventId | Out-Null
            $watcher.EnableRaisingEvents = $true
            $guard = [IO.File]::Open((Join-Path $InstallDir 'THIRD_PARTY_NOTICES.md'), 'Open', 'Read', 'Read')
            $exit = Invoke-V7ExeInstall $candidate $InstallDir
            Add-Step 'forced-failure-exit' ($exit -ne 0) $exit
            $changes = 0
            while ($changes -lt 2) {
                $change = Wait-Event -SourceIdentifier $eventId -Timeout 3
                if (!$change) { break }
                Remove-Event -EventIdentifier $change.EventIdentifier
                $changes++
            }
            Add-Step 'replaced-file-restored' ($changes -ge 2 -and (Get-FileHash -LiteralPath $icon).Hash -eq $iconBefore) $changes
        } finally {
            if ($guard) { $guard.Dispose() }
            $watcher.Dispose()
            Unregister-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
            Remove-Event -SourceIdentifier $eventId -ErrorAction SilentlyContinue
        }
        $afterProduct = Get-V7InstalledProduct
        Add-Step 'old-registration-preserved' ($afterProduct.version -eq $baseline.version -and $afterProduct.directory -eq $InstallDir) $afterProduct
        Add-Step 'old-engine-preserved' (((Get-FileHash -LiteralPath $enginePath -Algorithm SHA256).Hash.ToLowerInvariant()) -eq $engineBefore) $engineBefore
        $databaseAfterFailure = (Get-FileHash -LiteralPath ([string]$checkpointBefore.data_db) -Algorithm SHA256).Hash.ToLowerInvariant()
        Add-Step 'database-bytes-preserved' ($databaseAfterFailure -eq $checkpointBefore.data_db_sha256) $databaseAfterFailure
        $checkpointAfter = Invoke-CheckpointFixture 'verify-paused' $enginePath (Join-Path $fixtureRoot 'after-rollback.json')
        Add-Step 'task-and-data-preserved' (
            $checkpointAfter.task_id -eq $checkpointBefore.task_id -and
            $checkpointAfter.status -eq 'paused' -and
            [int64]$checkpointAfter.downloaded_bytes -ge [int64]$checkpointBefore.downloaded_bytes
        ) $checkpointAfter
        $registrationAfter = @(Get-RegistrationState)
        Add-Step 'registration-preserved' ((@($registrationAfter) -join "`n") -eq (@($registrationBefore) -join "`n")) $registrationAfter
        Add-Step 'old-application-launches' ($null -ne (Start-InstalledApplication $InstallDir)) $true
    }

    Stop-InstalledProcesses $InstallDir
    $uninstallExit = Invoke-V7ExeUninstall $InstallDir
    Add-Step 'uninstall-exit' ($uninstallExit -eq 0) $uninstallExit
    $installed = $false
    Add-Step 'product-unregistered' ($null -eq (Get-V7InstalledProduct) -and @(Get-RegistrationState).Count -eq 0) $InstallDir
    $result = [ordered]@{ schema = 1; scenario = $Scenario; status = 'passed'; source_commit = [string]$manifest.source_commit; source_tree = [string]$manifest.source_tree; candidate_manifest_sha256 = (Get-FileHash $manifestPath -Algorithm SHA256).Hash.ToLowerInvariant(); candidate_exe_sha256 = $candidateHash; restart_scope = 'application-process-only'; system_reboot = $false; install_dir = $InstallDir; candidate_version = $expectedCandidateVersion; candidate_manifest = $manifestPath; candidate_exe = $candidate; baseline = 'same candidate'; validation_scope = $(if ($Scenario -eq 'Upgrade') { 'in-place reinstall with previous version registration' } else { 'portable rejection and forced file replacement rollback' }); started_at = $started; finished_at = (Get-Date).ToUniversalTime().ToString('o'); steps = $steps }
} catch {
    $result = [ordered]@{ schema = 1; scenario = $Scenario; status = 'failed'; restart_scope = 'application-process-only'; system_reboot = $false; install_dir = $InstallDir; started_at = $started; finished_at = (Get-Date).ToUniversalTime().ToString('o'); error = $_.Exception.Message; steps = $steps }
} finally {
    Stop-InstalledProcesses $InstallDir
    if ($installed) {
        try { [void](Invoke-V7ExeUninstall $InstallDir) } catch { $result.cleanup_error = $_.Exception.Message }
    }
    if (-not $ReportPath) { $ReportPath = Join-Path $artifacts "$($Scenario.ToLowerInvariant()).json" }
    $report = Resolve-FullPath $ReportPath $repo
    New-Item -ItemType Directory -Force -Path (Split-Path $report -Parent) | Out-Null
    $result['application_launch_mode'] = $ApplicationLaunchMode
    [IO.File]::WriteAllText($report, ($result | ConvertTo-Json -Depth 8), $utf8NoBom)
    $result | ConvertTo-Json -Depth 8
    $env:HLS_V7_DATA_DIR = $previousDataDir
    $env:HLS_V7_DOWNLOAD_DIR = $previousDownloadDir
}

if ($result.status -ne 'passed') { exit 1 }
