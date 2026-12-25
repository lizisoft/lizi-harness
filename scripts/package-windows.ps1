param(
    [switch]$SkipBuild,
    [switch]$RequireInstaller,
    [string]$VsixPath
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location -LiteralPath $root
try {
    $cargoToml = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw -Encoding UTF8
    if ($cargoToml -match '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"') {
        $version = $Matches[1]
    } else {
        throw 'Could not determine workspace version from Cargo.toml'
    }

    if (-not $SkipBuild) {
        & (Join-Path $PSScriptRoot 'build-release.ps1')
    }

    $distDir = Join-Path $root 'dist'
    foreach ($bin in @('lizi.exe', 'lizi-studio.exe')) {
        $binPath = Join-Path $distDir $bin
        if (-not (Test-Path -LiteralPath $binPath)) {
            throw "Missing release binary: $binPath"
        }
    }

    $releaseDir = Join-Path $distDir 'release'
    [void](New-Item -ItemType Directory -Force -Path $releaseDir)

    $packageName = "Lizi-Studio-v$version-windows-x64"
    $stageRoot = Join-Path $releaseDir (".stage-" + [Guid]::NewGuid().ToString('N'))
    $stageDir = Join-Path $stageRoot $packageName
    $stageDistDir = Join-Path $stageDir 'dist'
    [void](New-Item -ItemType Directory -Force -Path $stageDistDir)

    try {
        Copy-Item -LiteralPath (Join-Path $distDir 'lizi-studio.exe') -Destination $stageDistDir
        Copy-Item -LiteralPath (Join-Path $distDir 'lizi.exe') -Destination $stageDistDir
        Copy-Item -LiteralPath (Join-Path $root 'start-lizi.bat') -Destination $stageDir
        Copy-Item -LiteralPath (Join-Path $root 'README.md') -Destination $stageDir
        Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination $stageDir
        Copy-Item -LiteralPath (Join-Path $root 'LIZI.md') -Destination $stageDir
        $stageDocs = Join-Path $stageDir 'docs'
        [void](New-Item -ItemType Directory -Path $stageDocs)
        Copy-Item -LiteralPath (Join-Path $root 'README.en.md') -Destination $stageDir
        $files = @(
            'clients\remote\relay.py',
            'evals\run.py', 'evals\cases.py', 'scripts\verify-evals.py',
            'sdk\lizi-extension.schema.json', 'extensions\examples\review-workflow\lizi-extension.json',
            'editors\vscode\README.md'
        )
        $files += @(Get-ChildItem -LiteralPath (Join-Path $root 'docs') -File -Filter '*.md' | ForEach-Object { "docs\$($_.Name)" })
        $files += @('docs\screenshots\review.png', 'docs\screenshots\welcome.png', 'docs\screenshots\approval.png', 'docs\screenshots\diff.png', 'docs\screenshots\studio-21.png', 'docs\screenshots\settings-21.png', 'docs\screenshots\review-22.png')
        foreach ($file in $files) {
            $dest = Join-Path $stageDir $file
            [void](New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest))
            Copy-Item -LiteralPath (Join-Path $root $file) -Destination $dest
        }
        if ($VsixPath) {
            $extension = Get-Content -LiteralPath (Join-Path $root 'editors\vscode\package.json') -Raw -Encoding UTF8 | ConvertFrom-Json
            $extName = "$($extension.name)-$($extension.version).vsix"
            Copy-Item -LiteralPath $VsixPath -Destination (Join-Path $stageDir "editors\vscode\$extName")
            $releaseVsix = Join-Path $releaseDir $extName
            $srcFull = (Resolve-Path -LiteralPath $VsixPath).Path
            $dstFull = [IO.Path]::GetFullPath($releaseVsix)
            if ($srcFull -ne $dstFull) {
                Copy-Item -LiteralPath $VsixPath -Destination $releaseVsix -Force
            }
        }

        $zipPath = Join-Path $releaseDir "$packageName.zip"
        $newArchive = Join-Path $stageRoot 'archive.zip'
        Compress-Archive -LiteralPath $stageDir -DestinationPath $newArchive -CompressionLevel Optimal
        if (Test-Path -LiteralPath $zipPath) {
            [IO.File]::Replace($newArchive, $zipPath, (Join-Path $stageRoot 'previous.zip'))
        } else {
            Move-Item -LiteralPath $newArchive -Destination $zipPath
        }
        Write-Host "[Windows Package] Created portable zip: $zipPath"
    } finally {
        if (Test-Path -LiteralPath $stageRoot) {
            $actualStage = (Resolve-Path -LiteralPath $stageRoot).Path
            if ((Split-Path -Parent $actualStage) -ne (Resolve-Path -LiteralPath $releaseDir).Path -or
                (Split-Path -Leaf $actualStage) -notmatch '^\.stage-[a-f0-9]{32}$') { throw 'Invalid staging path' }
            Remove-Item -LiteralPath $actualStage -Recurse -Force
        }
    }

    $iscc = $null
    $isccCmd = Get-Command iscc -ErrorAction SilentlyContinue
    if ($isccCmd) {
        $iscc = $isccCmd.Source
    } else {
        foreach ($candidate in @(
            'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
            'C:\Program Files\Inno Setup 6\ISCC.exe'
        )) {
            if (Test-Path -LiteralPath $candidate) {
                $iscc = $candidate
                break
            }
        }
    }

    if ($iscc) {
        $issPath = Join-Path $root 'packaging\windows-installer.iss'
        & $iscc "/DAppVersion=$version" "/DSourceDistDir=$distDir" "/DOutputDir=$releaseDir" $issPath
        if ($LASTEXITCODE -ne 0) {
            throw "Inno Setup compiler failed with exit code $LASTEXITCODE"
        }
        $installerPath = Join-Path $releaseDir "$packageName-setup.exe"
        if (-not (Test-Path -LiteralPath $installerPath)) {
            throw "Expected installer was not produced: $installerPath"
        }
        Write-Host "[Windows Package] Created installer: $installerPath"
    } elseif ($RequireInstaller) {
        throw 'Inno Setup (iscc.exe) not found, and -RequireInstaller was specified.'
    } else {
        Write-Warning 'Inno Setup (iscc.exe) not found; skipped installer .exe generation (portable .zip created).'
    }
} finally {
    Pop-Location
}
