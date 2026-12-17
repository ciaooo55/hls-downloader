[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$CandidateManifestPath
)

$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'This real installer repair test runs only on an isolated GitHub Windows runner.'
}
. (Join-Path $PSScriptRoot 'V7ExeExecution.ps1')
Import-Module (Join-Path $PSScriptRoot '..\release\V7ReleaseScope.psm1') -Force
$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$evidence = Join-Path $repo 'artifacts\v7-productization\custom-pipe-maintenance'
$install = Join-Path $repo '.tool-cache\test-tmp\custom-pipe-maintenance\installed'
$manifestPath = (Resolve-Path -LiteralPath $CandidateManifestPath).Path
$manifest = Get-Content -LiteralPath $manifestPath -Raw -Encoding utf8 | ConvertFrom-Json
$installer = Resolve-V7PackageFile (Split-Path $manifestPath) $manifest.artifacts.exe.path $manifest.artifacts.exe.sha256
if ((Test-Path -LiteralPath $install) -or (Test-Path -LiteralPath $v7NativeKey) -or (Get-V7InstalledProduct)) {
    throw 'Repair validation requires a clean isolated installation.'
}
New-Item -ItemType Directory -Path $evidence -Force | Out-Null
$installed = $false
try {
    $exit = Invoke-V7ExeInstall $installer $install
    if ($exit -ne 0) { throw "Candidate installation failed: $exit" }
    $installed = $true
    & python (Join-Path $PSScriptRoot 'custom_pipe_maintenance_acceptance.py') --installer $installer --engine (Join-Path $install 'app\resources\HLSDownloaderEngine.exe') --report-root $evidence
    if ($LASTEXITCODE -ne 0) { throw 'Custom-pipe repair or checkpoint regression failed.' }
} finally {
    if ($installed) { [void](Invoke-V7ExeUninstall $install) }
}
