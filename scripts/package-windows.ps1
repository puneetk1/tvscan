# Build tvscan for Windows and package it.
#   .\scripts\package-windows.ps1   -> dist\tvscan-<version>-windows-x64.zip
#                                      dist\tvscan-<version>-windows-x64-setup.exe (if Inno Setup is installed)
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")

$version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value

cargo build --release --bins
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

New-Item -ItemType Directory -Force -Path dist | Out-Null
$stage = Join-Path dist "tvscan-$version-windows-x64"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Path $stage | Out-Null
foreach ($f in "tvscan-app.exe", "tvscan-chart.exe", "tvscan.exe") { Copy-Item "target\release\$f" $stage }
Copy-Item README.md, LICENSE, tvscan.example.toml $stage

$zip = "$stage.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path "$stage\*" -DestinationPath $zip
Write-Host "Built $zip"

$iscc = Get-Command iscc -ErrorAction SilentlyContinue
if (-not $iscc) {
    $guess = "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
    if (Test-Path $guess) { $iscc = Get-Item $guess }
}
if ($iscc) {
    & $iscc.Source "/DAppVersion=$version" "/DSourceDir=..\..\target\release" packaging\windows\tvscan.iss
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed" }
    Write-Host "Built dist\tvscan-$version-windows-x64-setup.exe"
} else {
    Write-Host "Inno Setup not found: skipped the installer (the .zip works on its own)."
}
