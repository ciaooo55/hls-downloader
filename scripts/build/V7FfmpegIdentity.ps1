function Get-V7ThirdPartyFfmpegSpec {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$ManifestPath
    )

    if (-not (Test-Path -LiteralPath $ManifestPath -PathType Leaf)) {
        throw "Third-party component manifest is missing: $ManifestPath"
    }
    $manifest = Get-Content -LiteralPath $ManifestPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ([int]$manifest.schema -ne 1) {
        throw "Unsupported third-party component manifest schema: $($manifest.schema)"
    }
    $ffmpeg = @($manifest.components | Where-Object { [string]$_.id -eq 'ffmpeg' }) | Select-Object -First 1
    if ($null -eq $ffmpeg) {
        throw "Third-party component manifest is missing required component: ffmpeg"
    }
    foreach ($field in @('version', 'cache_dir', 'archive_name', 'archive_url', 'archive_sha256')) {
        $value = if ($ffmpeg.PSObject.Properties[$field]) { [string]$ffmpeg.$field } else { '' }
        if ([String]::IsNullOrWhiteSpace($value)) {
            throw "Third-party component manifest ffmpeg.$field is missing or empty."
        }
    }
    if ([string]$ffmpeg.archive_sha256 -notmatch '^[0-9a-fA-F]{64}$') {
        throw "Third-party component manifest ffmpeg.archive_sha256 is not a valid SHA-256 digest: $($ffmpeg.archive_sha256)"
    }
    $packagedPaths = @($ffmpeg.packaged_paths)
    if ($packagedPaths.Count -eq 0 -or $packagedPaths -notcontains 'app/resources/ffmpeg.exe') {
        throw "Third-party component manifest ffmpeg.packaged_paths must include app/resources/ffmpeg.exe."
    }
    $binarySha256 = if ($ffmpeg.PSObject.Properties['binary_sha256']) { [string]$ffmpeg.binary_sha256 } else { '' }
    if (-not [String]::IsNullOrWhiteSpace($binarySha256) -and $binarySha256 -notmatch '^[0-9a-fA-F]{64}$') {
        throw "Third-party component manifest ffmpeg.binary_sha256 is not a valid SHA-256 digest: $binarySha256"
    }
    return $ffmpeg
}

function Parse-V7FfmpegVersionBanner {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$VersionOutput
    )

    $firstLine = ''
    foreach ($line in ($VersionOutput -split "`r?`n")) {
        $trimmed = $line.Trim()
        if (-not [String]::IsNullOrWhiteSpace($trimmed)) {
            $firstLine = $trimmed
            break
        }
    }
    if ([String]::IsNullOrWhiteSpace($firstLine)) {
        throw 'FFmpeg -version produced empty output.'
    }
    $bannerMatch = [regex]::Match($firstLine, '(?i)^ffmpeg\s+version\s+(\S+)')
    if (-not $bannerMatch.Success) {
        throw "Unable to parse FFmpeg version banner from -version output: $firstLine"
    }
    $rawVersion = $bannerMatch.Groups[1].Value.Trim()
    $semverMatch = [regex]::Match($rawVersion, '(?i)^n?(\d+\.\d+(?:\.\d+)?)(?:$|[-+_])')
    if (-not $semverMatch.Success) {
        throw "Unable to extract semantic FFmpeg version from token '$rawVersion' (banner: $firstLine)"
    }
    return [ordered]@{
        version = $semverMatch.Groups[1].Value
        raw_version = $rawVersion
        banner_line = $firstLine
    }
}

function Assert-V7FfmpegBinaryIdentity {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$FfmpegPath,
        [Parameter(Mandatory = $true)][string]$ExpectedVersion,
        [string]$ExpectedSha256 = '',
        [string]$WorkingDirectory = '',
        [int]$TimeoutMs = 15000,
        [switch]$IsolatePath
    )

    if (-not (Test-Path -LiteralPath $FfmpegPath -PathType Leaf)) {
        throw "FFmpeg executable is missing: $FfmpegPath"
    }
    $expectedVer = $ExpectedVersion.Trim()
    if ([String]::IsNullOrWhiteSpace($expectedVer)) {
        throw 'ExpectedVersion must be non-empty when verifying FFmpeg identity.'
    }
    $expectedHash = if ([String]::IsNullOrWhiteSpace($ExpectedSha256)) { '' } else { $ExpectedSha256.Trim().ToLowerInvariant() }
    if (-not [String]::IsNullOrWhiteSpace($expectedHash) -and $expectedHash -notmatch '^[0-9a-f]{64}$') {
        throw "Expected FFmpeg SHA-256 is not a valid 64-character hex digest: $ExpectedSha256"
    }

    $workDir = if ([String]::IsNullOrWhiteSpace($WorkingDirectory)) {
        Split-Path -LiteralPath $FfmpegPath -Parent
    } else {
        $WorkingDirectory
    }

    $originalPath = $env:PATH
    $process = $null
    try {
        if ($IsolatePath) {
            $env:PATH = Join-Path $env:WINDIR 'System32'
        }
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $FfmpegPath
        $psi.Arguments = '-version'
        $psi.WorkingDirectory = $workDir
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true

        $process = [System.Diagnostics.Process]::Start($psi)
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit($TimeoutMs)) {
            try { $process.Kill() } catch { }
            throw "Packaged ffmpeg.exe did not finish its -version check within ${TimeoutMs}ms; use a complete static ffmpeg binary."
        }
        $process.WaitForExit()
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        if ($process.ExitCode -ne 0) {
            $detail = if (-not [String]::IsNullOrWhiteSpace($stderr)) { " ($($stderr.Trim()))" } else { '' }
            throw "Packaged ffmpeg.exe failed its -version check with exit $($process.ExitCode)$detail; use a complete static ffmpeg binary."
        }
    } finally {
        if ($null -ne $process) { $process.Dispose() }
        if ($IsolatePath) {
            $env:PATH = $originalPath
        }
    }

    $parsed = Parse-V7FfmpegVersionBanner -VersionOutput $stdout
    if ($parsed.version -ne $expectedVer) {
        throw "Packaged ffmpeg.exe version mismatch: binary reported '$($parsed.version)' (raw '$($parsed.raw_version)'), expected '$expectedVer' per config/release/third-party-components.json."
    }

    $actualSha256 = (Get-FileHash -LiteralPath $FfmpegPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if (-not [String]::IsNullOrWhiteSpace($expectedHash) -and $actualSha256 -ne $expectedHash) {
        throw "Packaged ffmpeg.exe SHA-256 mismatch: expected $expectedHash, got $actualSha256."
    }

    return [ordered]@{
        version = $parsed.version
        raw_version = $parsed.raw_version
        path = 'app/resources/ffmpeg.exe'
        sha256 = $actualSha256
    }
}
