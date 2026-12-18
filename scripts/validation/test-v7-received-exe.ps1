$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$root = Join-Path $repo ('.tool-cache\test-tmp\received-exe-contract-' + [guid]::NewGuid().ToString('N'))
$candidate = Join-Path $root 'candidate'
$evidence = Join-Path $root 'exe-lifecycle'
New-Item -ItemType Directory -Force -Path $candidate, $evidence | Out-Null
function Write-Json([string]$Path, $Value) { [IO.File]::WriteAllText($Path, ($Value | ConvertTo-Json -Depth 8), [Text.UTF8Encoding]::new($false)) }
try {
    $exe = Join-Path $candidate 'fixture.exe'
    [IO.File]::WriteAllText($exe, 'evidence-contract-fixture')
    $manifestPath = Join-Path $candidate 'ARTIFACT-MANIFEST.json'
    $manifest = @{ source_commit = 'a' * 40; source_tree = 'b' * 40; product_version = '7.0.3'; artifacts = @{ exe = @{ path = 'fixture.exe'; sha256 = (Get-FileHash $exe -Algorithm SHA256).Hash.ToLowerInvariant() } } }
    Write-Json $manifestPath $manifest
    Write-Json (Join-Path $root 'RECEIPT.json') @{ source_commit = $manifest.source_commit; source_tree = $manifest.source_tree; run_url = 'fixture-only' }
    $common = @('install-baseline-exit', 'baseline-registered', 'real-task-checkpoint-created', 'uninstall-exit', 'product-unregistered')
    $names = $common + @('upgrade-exit', 'product-upgraded', 'task-restored-and-resumed', 'resumed-file-sha256', 'registration-present', 'shortcuts-present', 'application-process-restarted')
    $report = @{ schema = 1; scenario = 'Upgrade'; status = 'passed'; source_commit = $manifest.source_commit; source_tree = $manifest.source_tree; candidate_version = $manifest.product_version; candidate_manifest_sha256 = (Get-FileHash $manifestPath -Algorithm SHA256).Hash.ToLowerInvariant(); candidate_exe_sha256 = $manifest.artifacts.exe.sha256; steps = @($names | ForEach-Object { @{ name = $_; passed = $true } }) }
    $reportPath = Join-Path $evidence 'upgrade.json'
    Write-Json $reportPath $report
    & (Join-Path $PSScriptRoot 'verify-v7-received-exe.ps1') -Scenario Upgrade -CandidateManifestPath $manifestPath -EvidenceRoot $evidence | Out-Null
    $rejected = 0
    foreach ($case in @('source', 'manifest', 'exe', 'missing-step', 'failed-step', 'failed-status')) {
        $bad = $report | ConvertTo-Json -Depth 8 | ConvertFrom-Json
        switch ($case) {
            'source' { $bad.source_commit = 'c' * 40 }
            'manifest' { $bad.candidate_manifest_sha256 = '0' * 64 }
            'exe' { $bad.candidate_exe_sha256 = '0' * 64 }
            'missing-step' { $bad.steps = @($bad.steps | Where-Object name -ne 'task-restored-and-resumed') }
            'failed-step' { $bad.steps[0].passed = $false }
            'failed-status' { $bad.status = 'failed' }
        }
        Write-Json $reportPath $bad
        $failed = $false
        try { & (Join-Path $PSScriptRoot 'verify-v7-received-exe.ps1') -Scenario Upgrade -CandidateManifestPath $manifestPath -EvidenceRoot $evidence | Out-Null } catch { $failed = $true }
        if (-not $failed) { throw "Tampered evidence was accepted: $case" }
        $rejected++
    }
    $reportPath = Join-Path $evidence 'failurerollback.json'
    $report.scenario = 'FailureRollback'
    $names = $common + @('portable-rejected', 'locked-shortcut-rollback', 'forced-failure-exit', 'replaced-file-restored', 'old-registration-preserved', 'old-engine-preserved', 'database-bytes-preserved', 'task-and-data-preserved', 'registration-preserved', 'old-application-launches')
    $report.steps = @($names | ForEach-Object { @{ name = $_; passed = $true } })
    Write-Json $reportPath $report
    & (Join-Path $PSScriptRoot 'verify-v7-received-exe.ps1') -Scenario FailureRollback -CandidateManifestPath $manifestPath -EvidenceRoot $evidence | Out-Null
    $report.steps = @($report.steps | Where-Object name -ne 'replaced-file-restored')
    Write-Json $reportPath $report
    $failed = $false
    try { & (Join-Path $PSScriptRoot 'verify-v7-received-exe.ps1') -Scenario FailureRollback -CandidateManifestPath $manifestPath -EvidenceRoot $evidence | Out-Null } catch { $failed = $true }
    if (-not $failed) { throw 'Preflight rejection alone was accepted as rollback evidence.' }
    $rejected++
    Write-Output "Received EXE evidence contract passed: both valid fixtures accepted, $rejected tampered reports rejected. The fixture installer was not executed."
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
