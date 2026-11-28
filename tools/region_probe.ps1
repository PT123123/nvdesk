# region_probe.ps1 — 逐屏采样：内容签名（是否各屏不同）+ 两帧间变化（叠加层是否在动）。
#
# usage: powershell -File tools\region_probe.ps1 [samples] [gapSeconds]

param([int]$Samples = 4, [int]$GapSeconds = 2)

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public class P { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v); }
"@
[P]::SetProcessDpiAwarenessContext(-4) | Out-Null

$rects = @(
    @{ Name = 'DISPLAY1'; X = -3200; Y = 0;     W = 3200; H = 2000 },
    @{ Name = 'MAIN';     X = 0;     Y = 0;     W = 2560; H = 1440 },
    @{ Name = 'DISPLAY3'; X = -4400; Y = -169;  W = 1200; H = 1920 }
)

function Get-Sig([int]$x, [int]$y, [int]$w, [int]$h) {
    $bmp = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size $w, $h))
    $g.Dispose()
    $stepX = [Math]::Max(1, [int]($w / 16)); $stepY = [Math]::Max(1, [int]($h / 16))
    $rows = @(); $sum = 0.0; $n = 0
    for ($i = 0; $i -lt 16; $i++) {
        $row = ''
        for ($j = 0; $j -lt 16; $j++) {
            $c = $bmp.GetPixel([Math]::Min($w - 1, $j * $stepX), [Math]::Min($h - 1, $i * $stepY))
            $lum = [int](0.299 * $c.R + 0.587 * $c.G + 0.114 * $c.B)
            $row += ([char](65 + [Math]::Min(25, [int]($lum / 10))))
            $sum += $lum; $n++
        }
        $rows += $row
    }
    $mean = $sum / $n
    $bmp.Dispose()
    return , @(@{ Rows = $rows; Mean = $mean })
}

$history = @{}
foreach ($r in $rects) { $history[$r.Name] = @() }

for ($s = 0; $s -lt $Samples; $s++) {
    foreach ($r in $rects) {
        $history[$r.Name] += , (Get-Sig $r.X $r.Y $r.W $r.H)
    }
    if ($s -lt $Samples - 1) { Start-Sleep -Seconds $GapSeconds }
}

foreach ($r in $rects) {
    $name = $r.Name
    $sig = $history[$name][0].Rows -join ''
    Write-Host ("=== {0}  mean={1:N1}" -f $name, $history[$name][0].Mean)
    Write-Host ("    sig: {0}" -f ($history[$name][0].Rows[0]))
    Write-Host ("         {0}" -f ($history[$name][0].Rows[8]))
    for ($s = 1; $s -lt $Samples; $s++) {
        $a = $history[$name][$s - 1].Rows; $b = $history[$name][$s].Rows
        $diff = 0
        for ($i = 0; $i -lt 16; $i++) {
            for ($j = 0; $j -lt 16; $j++) { if ($a[$i][$j] -ne $b[$i][$j]) { $diff++ } }
        }
        Write-Host ("    frame{0}->frame{1}: changedCells={2}/256 deltaMean={3:N2}" -f $s, ($s + 1), $diff, ($history[$name][$s].Mean - $history[$name][$s - 1].Mean))
    }
}
