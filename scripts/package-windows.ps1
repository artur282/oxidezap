# Builds the portable Windows package: a zip with oxidezap.exe, README and
# LICENSE. The WebView2 runtime is a prerequisite (preinstalled on Windows 11;
# install the Evergreen runtime on Windows 10).
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1
#   powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1 -SkipBuild

param(
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    if (-not $SkipBuild) {
        cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed"
        }
    }

    $version = (Select-String -Path 'Cargo.toml' -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value
    $name = "oxidezap-$version-windows-x64"
    $dist = Join-Path $root "dist\$name"
    Remove-Item $dist -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force -Path $dist | Out-Null

    Copy-Item 'target\release\oxidezap.exe' $dist
    Copy-Item 'README.md' $dist
    Copy-Item 'LICENSE' $dist

    $zip = Join-Path $root "dist\$name.zip"
    Remove-Item $zip -Force -ErrorAction SilentlyContinue
    Compress-Archive -Path "$dist\*" -DestinationPath $zip

    Write-Host "Portable build: $zip"
    Write-Host "Run it with: $dist\oxidezap.exe"
} finally {
    Pop-Location
}
