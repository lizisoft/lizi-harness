$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location -LiteralPath $root
try {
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
        if ($env:CARGO_TARGET_DIR) { $targetDir = $env:CARGO_TARGET_DIR }
    }
    Write-Host '[1/5] Checking workspace targets...'
    cargo check --workspace --all-targets --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo check failed' }

    Write-Host '[2/5] Running workspace tests...'
    cargo test --workspace --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo test failed' }

    Write-Host '[3/5] Testing the browser modules...'
    node --test crates/lizi-web/tests/usage-history.test.cjs
    if ($LASTEXITCODE -ne 0) { throw 'Node UI tests failed' }
    Write-Host '[4/5] Building the CLI and desktop launcher...'
    cargo build --release -p lizi-cli --bins --locked
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

    $distDir = Join-Path $root 'dist'
    [void](New-Item -ItemType Directory -Force -Path $distDir)
    $bins = @('lizi.exe', 'lizi-studio.exe')
    $running = Get-Process -Name lizi,lizi-studio -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and (Split-Path -Parent $_.Path) -eq $distDir }
    if ($running) { throw 'Close the running Lizi Studio service before installation.' }
    $stages = @()
    foreach ($name in $bins) {
        $source = Join-Path (Join-Path $targetDir 'release') $name
        $target = Join-Path $distDir $name
        $stage = Join-Path $distDir ($name + '.' + [Guid]::NewGuid().ToString('N') + '.new')
        Copy-Item -LiteralPath $source -Destination $stage
        $hash = (Get-FileHash -LiteralPath $source).Hash
        if ((Get-FileHash -LiteralPath $stage).Hash -ne $hash) { throw 'Staging failed.' }
        $stages += [PSCustomObject]@{ Stage=$stage; Target=$target; Hash=$hash }
    }
    foreach ($item in $stages) {
        if (Test-Path -LiteralPath $item.Target) {
            [IO.File]::Replace($item.Stage, $item.Target, ($item.Target + '.previous'))
        } else {
            Move-Item -LiteralPath $item.Stage -Destination $item.Target
        }
        if ((Get-FileHash -LiteralPath $item.Target).Hash -ne $item.Hash) {
            throw 'Installed file did not match the release build.'
        }
    }
    Write-Host '[5/5] Release ready. Double-click dist\lizi-studio.exe.'
} finally {
    Pop-Location
}
