# Build Zapret Manager RS into a single exe.
# Requires Rust (x86_64-pc-windows-gnu) and MinGW-w64 tools (gcc/ld/as/dlltool).
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path

$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
$mingwBin = Join-Path $env:LOCALAPPDATA 'zm-tools\mingw64\bin'
$selfContained = Join-Path $env:USERPROFILE '.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
$env:Path = "$cargoBin;$mingwBin;$selfContained;$env:Path"

# GNU ld cannot handle non-ASCII (Cyrillic) project paths, so keep target dir in an ASCII location.
if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $env:LOCALAPPDATA 'ZapretManagerRS-build'
}

Set-Location $root
& cargo build --release @args
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = Join-Path $env:CARGO_TARGET_DIR 'release\zapret-manager-rs.exe'
if (Test-Path $exe) {
    $dist = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force $dist | Out-Null
    $out = Join-Path $dist 'ZapretManagerRS.exe'
    $f = Get-Item $exe
    try {
        Copy-Item $exe $out -Force -ErrorAction Stop
        Write-Host ("OK: {0} ({1:N2} MB)" -f $out, ($f.Length / 1MB))
    } catch {
        # The running exe is locked: put the build next to it for manual replacement.
        $alt = Join-Path $dist 'ZapretManagerRS.new.exe'
        Copy-Item $exe $alt -Force
        Write-Host ("ZapretManagerRS.exe is running; new build saved as: {0} ({1:N2} MB)" -f $alt, ($f.Length / 1MB))
    }
} else {
    Write-Host "Build output not found: $exe"
    exit 1
}
