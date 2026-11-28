# motion_probe.ps1 — 细粒度运动检测（可指定任意区域，用来避开遮挡窗口）。
#
# usage: powershell -File tools\motion_probe.ps1 [gapMs]
# 区域在脚本内按屏维护；MAIN 只取未被「组件面板」类窗口遮住的边条。

param([int]$GapMs = 2000)

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public class P { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v); }
"@
[P]::SetProcessDpiAwarenessContext(-4) | Out-Null

$rects = @(
    @{ Name = 'DISPLAY1 top';   X = -3000; Y = 200;  W = 800; H = 500 },
    @{ Name = 'DISPLAY1 bottom';X = -3000; Y = 1500; W = 800; H = 400 },
    @{ Name = 'MAIN gapstrip';  X = 200;   Y = 1352; W = 1100; H = 26 },
    @{ Name = 'MAIN leftedge';  X = 2;     Y = 20;   W = 20;   H = 1300 },
    @{ Name = 'DISPLAY3';       X = -4200; Y = 200;  W = 800; H = 500 }
)

function Snap([int]$x, [int]$y, [int]$w, [int]$h) {
    $bmp = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size $w, $h))
    $g.Dispose()
    return $bmp
}

foreach ($r in $rects) {
    $a = Snap $r.X $r.Y $r.W $r.H
    Start-Sleep -Milliseconds $GapMs
    $b = Snap $r.X $r.Y $r.W $r.H
    $sum = 0.0; $big = 0; $n = 0; $mean = 0.0
    for ($i = 0; $i -lt $r.H; $i += 2) {
        for ($j = 0; $j -lt $r.W; $j += 2) {
            $ca = $a.GetPixel($j, $i); $cb = $b.GetPixel($j, $i)
            $d = [Math]::Abs($ca.R - $cb.R) + [Math]::Abs($ca.G - $cb.G) + [Math]::Abs($ca.B - $cb.B)
            $sum += $d; $n++
            if ($d -gt 9) { $big++ }
            $mean += 0.299 * $cb.R + 0.587 * $cb.G + 0.114 * $cb.B
        }
    }
    Write-Host ("{0}: mean={1:N1} meanAbsDiff={2:N2} changed={3:P1}" -f $r.Name, ($mean / $n), ($sum / (3 * $n)), ($big / $n))
    $a.Dispose(); $b.Dispose()
}
