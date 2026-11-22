# build-release.ps1 — one-shot release build for both halves of nvdesk.
#   1. C++ engine (CMake + MSVC /MT /LTCG)  -> build/Release/wallpaper-engine.exe
#   2. Rust workspace (cargo)               -> target/release/nvdesk.exe (+ nvdesk-ui.exe)
#   3. Import-table compliance gate         -> scripts/check-imports.ps1
param(
    [switch]$SkipCargo,
    [switch]$SkipEngine,
    [switch]$SkipCheck
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$cmake = "$env:ProgramFiles\CMake\bin\cmake.exe"
if (-not (Test-Path $cmake)) { $cmake = "cmake" }

if (-not $SkipEngine) {
    Write-Host "== [1/3] building wallpaper-engine (C++ /MT /LTCG) ==" -ForegroundColor Cyan
    & $cmake -S . -B build -G "Visual Studio 17 2022" -A x64
    & $cmake --build build --config Release
    if ($LASTEXITCODE -ne 0) { Write-Error "engine build failed"; exit 1 }
}

if (-not $SkipCargo) {
    Write-Host "== [2/3] building Rust workspace (cargo --release) ==" -ForegroundColor Cyan
    cargo build --release --workspace
    if ($LASTEXITCODE -ne 0) { Write-Error "cargo build failed"; exit 1 }
    # The daemon looks for the engine next to itself; mirror the layout.
    $rel = Join-Path $root "target\release"
    Copy-Item "$root\build\Release\wallpaper-engine.exe" $rel -Force
}

if (-not $SkipCheck) {
    Write-Host "== [3/3] import-table compliance ==" -ForegroundColor Cyan
    & (Join-Path $PSScriptRoot "check-imports.ps1") "$root\build\Release\wallpaper-engine.exe"
    if ($LASTEXITCODE -ne 0) { exit 1 }
}

Write-Host "`nDONE." -ForegroundColor Green
Write-Host "  engine: $root\build\Release\wallpaper-engine.exe"
Write-Host "  shell : $root\target\release\nvdesk.exe"
