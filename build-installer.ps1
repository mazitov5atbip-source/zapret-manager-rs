# Build the Inno Setup installer for Zapret Manager RS.
# Requires Inno Setup 6 (ISCC.exe) and dist\ZapretManagerRS.exe from build.ps1.
param(
    [string]$SourceExe = "dist\ZapretManagerRS.exe"
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $root

$cargoToml = Get-Content (Join-Path $root 'Cargo.toml') -Raw
if ($cargoToml -notmatch '(?ms)^\[package\].*?^version\s*=\s*"([^"]+)"') {
    throw 'Cannot read version from Cargo.toml'
}
$version = $Matches[1]

$iscc = Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'
if (-not (Test-Path $iscc)) { $iscc = 'C:\Program Files (x86)\Inno Setup 6\ISCC.exe' }
if (-not (Test-Path $iscc)) { $iscc = 'C:\Program Files\Inno Setup 6\ISCC.exe' }
if (-not (Test-Path $iscc)) { throw 'ISCC.exe (Inno Setup 6) not found' }
if (-not (Test-Path (Join-Path $root $SourceExe))) { throw "Source exe not found: $SourceExe" }

Write-Host "Building installer $version from $SourceExe ..."
& $iscc "/DMyAppVersion=$version" "/DSourceExe=$SourceExe" (Join-Path $root 'installer.iss')
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$out = Join-Path $root "dist\ZapretManagerRS-Setup-$version.exe"
if (Test-Path $out) {
    $f = Get-Item $out
    Write-Host ("OK: {0} ({1:N2} MB)" -f $f.FullName, ($f.Length / 1MB))
} else {
    Write-Host "Installer not found: $out"
    exit 1
}
