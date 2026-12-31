param(
    [switch]$SkipBuild,
    [switch]$RequireInstaller,
    [string]$VsixPath,
    [string]$DistDir,
    [switch]$PortableOnly
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$verify = Join-Path $PSScriptRoot 'verify-distribution.py'
Push-Location -LiteralPath $root
try {
    if ($PortableOnly -and $RequireInstaller) { throw 'Choose either -PortableOnly or -RequireInstaller.' }
    if (-not $SkipBuild) {
        & (Join-Path $PSScriptRoot 'build-release.ps1') -RequireInstaller:$RequireInstaller -VsixPath $VsixPath -DistDir $DistDir -PortableOnly:$PortableOnly
        return
    }

    $version = python -I -B -X utf8 $verify version
    if ($LASTEXITCODE -ne 0) { throw 'Could not determine workspace version' }
    $extName = python -I -B -X utf8 $verify vsix-name
    if ($LASTEXITCODE -ne 0) { throw 'VS Code extension version does not match the release' }

    $iscc = $null
    if (-not $PortableOnly) {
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
    }
    if (-not $iscc -and $RequireInstaller) {
        throw 'Inno Setup (iscc.exe) not found, and -RequireInstaller was specified.'
    }

    $distDir = if ($DistDir) {
        $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($DistDir)
    } else {
        Join-Path $root 'dist'
    }
    $releaseDir = Join-Path $distDir 'release'
    $packageName = "Lizi-Studio-v$version-windows-x64"
    if (-not $iscc -and (Test-Path -LiteralPath (Join-Path $releaseDir "$packageName-setup.exe"))) {
        throw 'Packaging without an installer would mix release versions. Use a separate -DistDir; the existing same-version installer and portable release were preserved.'
    }
    $stageRoot = Join-Path $distDir ('.stage-package-' + [Guid]::NewGuid().ToString('N'))
    $stageDir = Join-Path $stageRoot $packageName
    $stageDistDir = Join-Path $stageDir 'dist'
    $assetsDir = Join-Path $stageRoot 'assets'
    [void](New-Item -ItemType Directory -Force -Path $stageDistDir, $assetsDir)
    $published = $false
    try {
        foreach ($bin in @('lizi.exe', 'lizi-studio.exe')) {
            $source = Join-Path $distDir $bin
            Copy-Item -LiteralPath $source -Destination $stageDistDir
            if ((Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath (Join-Path $stageDistDir $bin)).Hash) {
                throw "Binary changed during staging: $bin"
            }
        }
        python -I -B -X utf8 $verify binaries --bin-dir $stageDistDir
        if ($LASTEXITCODE -ne 0) { throw 'Release binaries do not match the current source' }

        python -I -B -X utf8 $verify stage-common --stage $stageDir
        if ($LASTEXITCODE -ne 0) { throw 'Could not stage portable release files' }
        Copy-Item -LiteralPath (Join-Path $root 'start-lizi.bat') -Destination $stageDir

        $releaseVsix = Join-Path $assetsDir $extName
        if ($VsixPath) {
            Copy-Item -LiteralPath $VsixPath -Destination $releaseVsix
        } else {
            python -I -B -X utf8 (Join-Path $PSScriptRoot 'package-vsix.py') --output $releaseVsix
            if ($LASTEXITCODE -ne 0) { throw 'VSIX packaging failed' }
        }
        python -I -B -X utf8 $verify vsix --path $releaseVsix
        if ($LASTEXITCODE -ne 0) { throw 'VSIX does not match the current extension source' }
        Copy-Item -LiteralPath $releaseVsix -Destination (Join-Path $stageDir "editors\vscode\$extName")

        $zipName = "$packageName.zip"
        $zipPath = Join-Path $assetsDir $zipName
        Compress-Archive -LiteralPath $stageDir -DestinationPath $zipPath -CompressionLevel Optimal
        python -I -B -X utf8 $verify windows-zip --path $zipPath --stage $stageDir
        if ($LASTEXITCODE -ne 0) { throw 'Portable ZIP verification failed' }
        $assets = @($zipName)
        if (-not $PortableOnly) { $assets += $extName }

        if ($iscc) {
            $issPath = Join-Path $root 'packaging\windows-installer.iss'
            & $iscc "/DAppVersion=$version" "/DSourceDistDir=$stageDistDir" "/DOutputDir=$assetsDir" $issPath
            if ($LASTEXITCODE -ne 0) { throw "Inno Setup compiler failed with exit code $LASTEXITCODE" }

            $installerName = "$packageName-setup.exe"
            $installerPath = Join-Path $assetsDir $installerName
            $installer = Get-Item -LiteralPath $installerPath
            if ($installer.Length -eq 0) { throw 'Installer is empty' }
            $info = $installer.VersionInfo
            # Inno Setup pads its fixed-width version resources with trailing spaces.
            # Check both version strings after removing only the padding.
            $fileVersion = ([string]$info.FileVersion).TrimEnd([char]' ')
            $productVersion = ([string]$info.ProductVersion).TrimEnd([char]' ')
            if ($fileVersion -ne "$version.0" -or $productVersion -notin @($version, "$version.0")) {
                throw "Unexpected installer version: FileVersion=$fileVersion, ProductVersion=$productVersion"
            }
            Write-Host "[Verified] Installer versions: $fileVersion / $productVersion"
            $assets += $installerName
        } elseif ($PortableOnly) {
            Write-Host '[Portable only] Verified ZIP includes the VSIX. No standalone VSIX or installer will be produced.'
        } else {
            Write-Warning 'Inno Setup is unavailable. This build produces the portable ZIP and VSIX only. The SHA256 manifest will list only the files generated in this run.'
        }

        # Recheck the source and staged binaries after archiving and compiling the installer.
        python -I -B -X utf8 $verify binaries --bin-dir $stageDistDir
        if ($LASTEXITCODE -ne 0) { throw 'The source changed during packaging' }
        $manifestName = 'SHA256SUMS-windows-x64.txt'
        python -I -B -X utf8 $verify manifest --directory $assetsDir --name $manifestName @assets
        if ($LASTEXITCODE -ne 0) { throw 'Could not verify release checksums' }
        python -I -B -X utf8 $verify publish --stage $assetsDir --destination $releaseDir --manifest $manifestName
        if ($LASTEXITCODE -ne 0) { throw 'Could not replace release assets' }
        $published = $true
        foreach ($name in $assets + $manifestName) {
            Write-Host "[Windows Package] Verified: $(Join-Path $releaseDir $name)"
        }
    } finally {
        if (Test-Path -LiteralPath $stageRoot) {
            $actualStage = (Resolve-Path -LiteralPath $stageRoot).Path
            if ((Split-Path -Parent $actualStage) -ne (Resolve-Path -LiteralPath $distDir).Path -or
                (Split-Path -Leaf $actualStage) -notmatch '^\.stage-package-[a-f0-9]{32}$') { throw 'Invalid staging path' }
            try {
                Remove-Item -LiteralPath $actualStage -Recurse -Force
            } catch {
                if (-not $published) { throw }
                Write-Warning "Release verified, but staging cleanup failed: $actualStage"
            }
        }
    }
} finally {
    Pop-Location
}
