[CmdletBinding()]
param(
    [ValidateSet('native', 'browser', 'transfer')]
    [string[]]$Scope = @('native', 'browser', 'transfer')
)

$ErrorActionPreference = 'Stop'
if ($env:HLS_VM_ACCEPTANCE -ne '1') {
    throw 'Full adversarial validation opens native windows and requires the isolated acceptance environment (HLS_VM_ACCEPTANCE=1).'
}
$repo = (Resolve-Path "$PSScriptRoot\..\..").Path
$presenterManifest = Get-Content -LiteralPath (Join-Path $repo 'native_ui\Cargo.toml') -Raw -Encoding UTF8
$presenterSource = Get-Content -LiteralPath (Join-Path $repo 'native_ui\src\hot_main.rs') -Raw -Encoding UTF8
$presenterBuild = Get-Content -LiteralPath (Join-Path $repo 'native_ui\build.rs') -Raw -Encoding UTF8
$presenterUi = Get-Content -LiteralPath (Join-Path $repo 'native_ui\ui\hot.slint') -Raw -Encoding UTF8
$requiredHotWindows = @('ConfirmWindow', 'ProgressWindow', 'CompleteWindow')
$missingHotWindows = @($requiredHotWindows | Where-Object {
    $presenterUi -notmatch ('export\s+component\s+' + [regex]::Escape($_) + '\b')
})
if ($presenterManifest -notmatch 'autobins\s*=\s*false' -or
    $presenterManifest -notmatch 'path\s*=\s*"src/hot_main.rs"' -or
    $presenterSource -match '\bMainWindow\b' -or
    $presenterBuild -notmatch 'ui/hot\.slint' -or
    $presenterUi -notmatch 'export\s*\{[^}]*\bWorkbenchWindow\b[^}]*\}\s*from\s*"workbench\.slint"' -or
    $presenterUi -match '\b(MainWindow|LegalWindow|NewTaskWindow)\b' -or
    $missingHotWindows.Count -gt 0) {
    throw "v7 presenter architecture gate failed: native presenter entry must expose WorkbenchWindow and hot windows ($($requiredHotWindows -join ', '))."
}
# Project build outputs stay inside the repository.
$cacheRoot = Join-Path $repo '.tool-cache\build-cache'
$cargoCommand = Get-Command cargo.exe -ErrorAction SilentlyContinue
$cargo = if ($cargoCommand) { $cargoCommand.Source } else { Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
$env:CARGO_HOME = Join-Path $cacheRoot 'cargo'
$env:CARGO_TARGET_DIR = Join-Path $cacheRoot 'cargo-target'
$pythonCommand = Get-Command python.exe -ErrorAction SilentlyContinue
$pythonExe = if ($env:HLS_V7_PYTHON) { $env:HLS_V7_PYTHON } elseif ($pythonCommand) { $pythonCommand.Source } else { $null }
if ([String]::IsNullOrWhiteSpace($pythonExe)) {
    throw 'python.exe was not found on PATH. Install Python, or set HLS_V7_PYTHON to the interpreter this gate should use.'
}
$reportDirectory = Join-Path $repo 'artifacts\v7-productization\adversarial'
$reportPath = Join-Path $reportDirectory 'latest.json'
$completedGates = [System.Collections.Generic.List[string]]::new()
$result = 'failed'
$failure = ''

function Invoke-Gate {
    param([string]$Name, [scriptblock]$Action)
    Write-Host "[adversarial] $Name"
    & $Action
    if ($LASTEXITCODE -ne 0) {
        throw "Adversarial gate failed: $Name (exit $LASTEXITCODE)"
    }
    [void]$script:completedGates.Add($Name)
}

function Assert-ArchitectureBoundary {
    & (Join-Path $PSScriptRoot 'verify-native-boundaries.ps1')
    if ($LASTEXITCODE -ne 0) { throw 'Native client architecture boundary failed.' }
    $nativeHostSource = Join-Path $repo 'native_clients\src\native_host\transport.rs'
    if (-not (Select-String -LiteralPath $nativeHostSource -Pattern 'connect_or_start_core' -Quiet)) {
        throw 'Native Host cold-start boundary is missing.'
    }
}

Push-Location $repo
try {
    Assert-ArchitectureBoundary
    Invoke-Gate 'Rust Core all-target invariants' {
        & $cargo test --locked --manifest-path native_shell\Cargo.toml --all-targets --quiet -- --test-threads=1
    }
    Invoke-Gate 'Rust lightweight client IPC contract' {
        & $cargo test --locked -p hls-protocol -p hls-client -p hls-native-clients --all-targets --quiet -- --test-threads=1
    }
    Invoke-Gate 'Native UI task model invariants' {
        & $cargo test --locked --manifest-path native_ui\Cargo.toml --quiet
        if ($LASTEXITCODE -ne 0) { throw "Native UI tests failed (exit $LASTEXITCODE)" }
        $presenter = Join-Path $env:CARGO_TARGET_DIR 'debug\hls-downloader-presenter.exe'
        & $cargo build --locked --manifest-path native_ui\Cargo.toml --bin hls-downloader-presenter --quiet
        if ($LASTEXITCODE -ne 0) { throw "v7 presenter build failed (exit $LASTEXITCODE)" }
        if (-not (Test-Path -LiteralPath $presenter)) { throw "v7 presenter missing after build: $presenter" }
        $selfTest = & $presenter --self-test 2>&1 | Out-String
        if ($LASTEXITCODE -ne 0 -or $selfTest -notmatch 'hls-v7-presenter/1 ok') {
            throw "v7 presenter self-test failed: $selfTest"
        }
        $engine = Join-Path $env:CARGO_TARGET_DIR 'debug\hls-downloader-engine.exe'
        & $cargo build --locked --manifest-path Cargo.toml -p hls-native-shell -p hls-native-clients --bin hls-downloader-engine --bin HLSDownloaderNativeHost --quiet
        if ($LASTEXITCODE -ne 0) { throw "v7 engine/Native Host build failed (exit $LASTEXITCODE)" }
        if (-not (Test-Path -LiteralPath $engine)) { throw "v7 engine missing after build: $engine" }
        $nativeHost = Join-Path $env:CARGO_TARGET_DIR 'debug\HLSDownloaderNativeHost.exe'
        if (-not (Test-Path -LiteralPath $nativeHost)) { throw "v7 Native Host missing after build: $nativeHost" }
        & $pythonExe scripts\validation\smoke_v7_presenter.py `
            --presenter $presenter --host $nativeHost --engine $engine
        if ($LASTEXITCODE -ne 0) { throw "v7 hot presenter smoke failed (exit $LASTEXITCODE)" }
        & $pythonExe scripts\validation\smoke_v7_player_process.py --engine $engine
        if ($LASTEXITCODE -ne 0) { throw "v7 player process smoke failed (exit $LASTEXITCODE)" }
    }
    Invoke-Gate 'Native Host cold-start and framed-message boundary' {
        & $pythonExe scripts\validation\smoke_v7_native_host.py `
            --host "$env:CARGO_TARGET_DIR\debug\HLSDownloaderNativeHost.exe" `
            --engine "$env:CARGO_TARGET_DIR\debug\hls-downloader-engine.exe" `
            --report "$repo\artifacts\v7-productization\performance\native-host-cold-start.json"
    }

    if ($Scope -contains 'transfer') {
        Invoke-Gate 'Real Engine Range throughput, memory and publication boundary' {
            & $cargo build --locked --release --manifest-path native_shell\Cargo.toml --bin hls-downloader-engine --quiet
            if ($LASTEXITCODE -ne 0) { throw "v7 release Engine build failed (exit $LASTEXITCODE)" }
            & $pythonExe scripts\validation\smoke_v7_transfer_performance.py `
                --engine "$env:CARGO_TARGET_DIR\release\hls-downloader-engine.exe" `
                --report "$repo\artifacts\v7-productization\performance\real-transfer-latest.json"
        }
    }

    if ($Scope -contains 'browser') {
        Invoke-Gate 'Browser extension Native Messaging contract' {
            $pnpm = if ($env:HLS_V7_PNPM) { $env:HLS_V7_PNPM } else { 'pnpm' }
            Push-Location extension
            try { & $pnpm test } finally { Pop-Location }
        }
    }
    $result = 'passed'
    Write-Host "[adversarial] PASS scopes: $($Scope -join ', ')"
} catch {
    $failure = $_.Exception.Message
    throw
} finally {
    New-Item -ItemType Directory -Force -Path $reportDirectory | Out-Null
    $report = [ordered]@{
        schema = 1
        finished_at = [DateTime]::UtcNow.ToString('o')
        status = $result
        scopes = @($Scope)
        completed_gates = @($completedGates)
        failure = $failure
    } | ConvertTo-Json -Depth 4
    [IO.File]::WriteAllText($reportPath, $report, [Text.UTF8Encoding]::new($false))
    Pop-Location
}
