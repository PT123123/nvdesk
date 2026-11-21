# check-imports.ps1 — the "no runtime" compliance gate (report §5/§10).
#
# Asserts that wallpaper-engine.exe imports ONLY system DLLs. Any CLR,
# browser, or interpreter dependency makes the build fail. Run after every
# engine build; CI treats a violation as an error.
param(
    [Parameter(Mandatory = $true)]
    [string]$Exe
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $Exe)) {
    Write-Error "input not found: $Exe"
    exit 2
}

# Locate dumpbin via vswhere (VS2022).
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) {
    Write-Error "vswhere.exe not found; install Visual Studio 2022 with C++ tools"
    exit 2
}
$vsPath = & $vswhere -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vsPath) {
    Write-Error "no MSVC toolset found"
    exit 2
}
$dumpbin = Get-ChildItem -Path "$vsPath\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe" |
    Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName

Write-Host "dumpbin: $dumpbin"

$output = & $dumpbin /nologo /DEPENDENTS $Exe
$imports = $output |
    Where-Object { $_ -match '^    (\S+\.dll)$' } |
    ForEach-Object { ($Matches[1].ToLowerInvariant()) -replace '\.dll$', '' } |
    Sort-Object -Unique

if (-not $imports) {
    Write-Error "no import table parsed from $Exe"
    exit 2
}

# Allowed: Windows system DLLs incl. UCRT and api-ms-* / ext-* set loaders.
$allowedPattern = '^(?:' +
    'kernel32|user32|gdi32|shell32|shlwapi|shcore|advapi32|ole32|oleaut32|oleacc|' +
    'dxgi|d3d11|dcomp|d2d1|dwrite|dwmapi|comctl32|gdiplus|windowscodecs|' +
    'mfplat|mf|mfreadwrite|mfuuid|mfplay|rtworkq|' +
    'wtsapi32|powrprof|psapi|winmm|sechost|ntmarta|msvcp140_atomic_wait|msvcp140_2|' +
    'user32\d*|' +
    'api\-ms\-win\-.*|ext\-ms\-win\-.*|' +
    'ucrtbase|vcruntime140|vcruntime140_1|ntdll|kernelbase|rsaenh|cryptbase|' +
    'bcryptprimitives|msimg32|imm32|uxtheme|propsys|winspool\.drv|comdlg32)$'

$forbidden = @('webview2', 'cef', 'coreclr', 'clr', 'python3', 'node', 'v8', 'libcrypto', 'libssl')
$violations = @()

Write-Host "`nImport table of $([IO.Path]::GetFileName($Exe)):"
foreach ($dll in $imports) {
    $ok = $dll -match $allowedPattern
    $flaggedForbidden = $forbidden | Where-Object { $dll.Contains($_) }
    if ($flaggedForbidden -or -not $ok) {
        $violations += $dll
        Write-Host ("  [X] {0}" -f $dll) -ForegroundColor Red
    } else {
        Write-Host ("  [ok] {0}" -f $dll) -ForegroundColor DarkGray
    }
}

if ($violations.Count -gt 0) {
    Write-Error ("import whitelist violations: " + ($violations -join ", "))
    exit 1
}

Write-Host "`nPASS: all imports are Windows system DLLs (no runtime dependency)." -ForegroundColor Green
exit 0
