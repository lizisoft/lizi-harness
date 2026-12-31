param(
    [switch]$RequireInstaller,
    [switch]$SkipPackage,
    [string]$VsixPath,
    [string]$DistDir,
    [switch]$PortableOnly
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$verify = Join-Path $PSScriptRoot 'verify-distribution.py'
$previousFingerprint = $env:LIZI_BUILD_SOURCE_SHA256
$stageRoot = $null
$preserveStage = $false
$installed = $false
Push-Location -LiteralPath $root
try {
    if ($PortableOnly -and $RequireInstaller) { throw 'Choose either -PortableOnly or -RequireInstaller.' }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        $env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
    }
    $json = cargo metadata --format-version 1 --no-deps --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    $metadata = ($json -join [Environment]::NewLine) | ConvertFrom-Json
    # Respect the workspace's configured Cargo directory, including local Windows settings.
    $targetDir = $metadata.target_directory
    if (-not $env:CARGO_TARGET_DIR -and ($targetDir -match '[^\x00-\x7F]')) {
        if (Test-Path -LiteralPath 'D:\.lizi-target') {
            $env:CARGO_TARGET_DIR = 'D:\.lizi-target'
        } elseif ($env:LOCALAPPDATA) {
            $env:CARGO_TARGET_DIR = Join-Path $env:LOCALAPPDATA 'lizi-harness-target'
        }
    }

    $env:LIZI_BUILD_SOURCE_SHA256 = python -I -B -X utf8 $verify fingerprint
    if ($LASTEXITCODE -ne 0 -or $env:LIZI_BUILD_SOURCE_SHA256 -notmatch '^[0-9a-f]{64}$') {
        throw 'Could not fingerprint the current build inputs'
    }

    Write-Host '[1/5] Checking workspace targets...'
    cargo check --workspace --all-targets --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo check failed' }

    Write-Host '[2/5] Running workspace tests...'
    cargo test --workspace --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo test failed' }

    Write-Host '[3/5] Testing the browser modules...'
    node --test crates/lizi-web/tests/usage-history.test.cjs scripts/verify-engineering.cjs
    if ($LASTEXITCODE -ne 0) { throw 'Node UI tests failed' }

    Write-Host '[4/5] Building the CLI and desktop launcher...'
    $buildOutput = cargo build --release -p lizi-cli --bins --locked --message-format=json-render-diagnostics
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    # Consume the exact executables returned by this Cargo invocation.
    $executables = @{}
    foreach ($line in $buildOutput) {
        $message = $line | ConvertFrom-Json
        if ($message.reason -eq 'compiler-artifact' -and $message.executable -and
            $message.target.kind -contains 'bin' -and $message.target.name -in @('lizi', 'lizi-studio')) {
            $executables[$message.target.name + '.exe'] = $message.executable
        }
    }

    $distDir = if ($DistDir) {
        $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($DistDir)
    } else {
        Join-Path $root 'dist'
    }
    [void](New-Item -ItemType Directory -Force -Path $distDir)
    $bins = @('lizi.exe', 'lizi-studio.exe')
    $running = Get-Process -Name lizi,lizi-studio -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and (Split-Path -Parent $_.Path) -eq $distDir }
    if ($running) { throw 'Close the running Lizi Studio service before installation.' }

    $stageRoot = Join-Path $distDir ('.stage-build-' + [Guid]::NewGuid().ToString('N'))
    $stageDir = Join-Path $stageRoot 'bin'
    $backups = Join-Path $stageRoot 'backups'
    [void](New-Item -ItemType Directory -Force -Path $stageDir, $backups)
    foreach ($name in $bins) {
        $source = $executables[$name]
        if (-not $source) { throw "Cargo did not return the release executable: $name" }
        $stage = Join-Path $stageDir $name
        Copy-Item -LiteralPath $source -Destination $stage
        if ((Get-FileHash -LiteralPath $stage).Hash -ne (Get-FileHash -LiteralPath $source).Hash) {
            throw "Binary changed during staging: $name"
        }
    }
    python -I -B -X utf8 $verify binaries --bin-dir $stageDir
    if ($LASTEXITCODE -ne 0) { throw 'New binaries do not match the current source' }

    Write-Host '[5/5] Installing the verified binaries and packaging the release...'
    $replaced = @()
    try {
        foreach ($name in $bins) {
            $target = Join-Path $distDir $name
            $stage = Join-Path $stageDir $name
            $hash = (Get-FileHash -LiteralPath $stage).Hash
            if (Test-Path -LiteralPath $target) {
                [IO.File]::Replace($stage, $target, (Join-Path $backups $name))
            } else {
                Move-Item -LiteralPath $stage -Destination $target
            }
            $replaced += $name
            if ((Get-FileHash -LiteralPath $target).Hash -ne $hash) {
                throw "Installed file did not match the release build: $name"
            }
        }

        if (-not $SkipPackage) {
            & (Join-Path $PSScriptRoot 'package-windows.ps1') -SkipBuild -RequireInstaller:$RequireInstaller -VsixPath $VsixPath -DistDir $distDir -PortableOnly:$PortableOnly
        }
    } catch {
        # Roll back the complete binary pair if packaging or either replacement fails.
        try {
            foreach ($name in $replaced) {
                $target = Join-Path $distDir $name
                $backup = Join-Path $backups $name
                if (Test-Path -LiteralPath $backup) {
                    [IO.File]::Replace($backup, $target, (Join-Path $stageRoot "failed-$name"))
                } else {
                    Remove-Item -LiteralPath $target
                }
            }
        } catch {
            $preserveStage = $true
            throw "Could not restore the previous binaries. Backups retained in $backups. $_"
        }
        throw
    }

    foreach ($name in $replaced) {
        $backup = Join-Path $backups $name
        if (Test-Path -LiteralPath $backup) {
            try {
                Copy-Item -LiteralPath $backup -Destination (Join-Path $distDir "$name.previous") -Force
            } catch {
                $preserveStage = $true
                Write-Warning "Previous binary retained in $backups because its .previous copy could not be written."
            }
        }
    }
    $installed = $true
    Write-Host "Release ready. Double-click $(Join-Path $distDir 'lizi-studio.exe')."
} finally {
    if (-not $preserveStage -and $stageRoot -and (Test-Path -LiteralPath $stageRoot)) {
        $actualStage = (Resolve-Path -LiteralPath $stageRoot).Path
        if ((Split-Path -Parent $actualStage) -ne (Resolve-Path -LiteralPath $distDir).Path -or
            (Split-Path -Leaf $actualStage) -notmatch '^\.stage-build-[a-f0-9]{32}$') { throw 'Invalid build staging path' }
        try {
            Remove-Item -LiteralPath $actualStage -Recurse -Force
        } catch {
            if (-not $installed) { throw }
            Write-Warning "Release verified, but build staging cleanup failed: $actualStage"
        }
    }
    $env:LIZI_BUILD_SOURCE_SHA256 = $previousFingerprint
    Pop-Location
}
