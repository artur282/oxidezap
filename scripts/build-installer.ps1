# Builds the OxideZap Windows installer (Inno Setup 6) from the release build.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts/build-installer.ps1
#   powershell -ExecutionPolicy Bypass -File scripts/build-installer.ps1 -SkipBuild
#   powershell -ExecutionPolicy Bypass -File scripts/build-installer.ps1 -CertificateThumbprint <sha1>
#
# Code signing needs a code-signing certificate installed in the current user's
# certificate store. Without one the installer is built unsigned and Windows
# SmartScreen may warn on first run.

param(
    [switch]$SkipBuild,
    [string]$CertificateThumbprint,
    [string]$OutputDir
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    if (-not $SkipBuild) {
        cargo build --release --locked
        if ($LASTEXITCODE -ne 0) {
            throw 'cargo build --release --locked failed'
        }
    }

    $exe = Join-Path $root 'target\release\oxidezap.exe'
    if (-not (Test-Path $exe)) {
        throw 'target\release\oxidezap.exe is missing; run without -SkipBuild first'
    }

    if (-not $OutputDir) {
        $OutputDir = Join-Path $root 'dist'
    }
    if (-not (Test-Path $OutputDir)) {
        New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
    }

    $bootstrapper = Join-Path $root 'packaging\windows\MicrosoftEdgeWebview2Setup.exe'
    if (-not (Test-Path $bootstrapper)) {
        Write-Host 'Downloading the Microsoft Edge WebView2 bootstrapper...'
        $ProgressPreference = 'SilentlyContinue'
        Invoke-WebRequest -Uri 'https://go.microsoft.com/fwlink/p/?LinkId=2124703' -OutFile $bootstrapper -UseBasicParsing
    }

    $isccCandidates = @(
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
        'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
        'C:\Program Files\Inno Setup 6\ISCC.exe'
    )
    $iscc = $isccCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $iscc) {
        $command = Get-Command iscc -ErrorAction SilentlyContinue
        if ($command) {
            $iscc = $command.Source
        }
    }
    if (-not $iscc) {
        throw 'Inno Setup 6 not found. Install it with: winget install --id JRSoftware.InnoSetup -e'
    }

    $version = (Select-String -Path 'Cargo.toml' -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value

    $signtool = $null
    if ($CertificateThumbprint) {
        $command = Get-Command signtool -ErrorAction SilentlyContinue
        if ($command) {
            $signtool = $command.Source
        }
        if (-not $signtool) {
            throw 'signtool.exe not found; install the Windows SDK or add it to PATH'
        }
        & $signtool sign /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 /sha1 $CertificateThumbprint $exe
        if ($LASTEXITCODE -ne 0) {
            throw 'signing oxidezap.exe failed'
        }
    }

    & $iscc "/DMyAppVersion=$version" "/DMyOutputDir=$OutputDir" 'packaging\windows\oxidezap.iss'
    if ($LASTEXITCODE -ne 0) {
        throw 'Inno Setup compilation failed'
    }

    $installer = Join-Path $OutputDir "oxidezap-v$version-x86_64-windows-setup.exe"
    if (-not (Test-Path $installer)) {
        throw "Inno Setup did not produce $installer"
    }

    if ($signtool) {
        & $signtool sign /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 /sha1 $CertificateThumbprint $installer
        if ($LASTEXITCODE -ne 0) {
            throw 'signing the installer failed'
        }
    }

    Write-Host "Installer: $installer"
} finally {
    Pop-Location
}
