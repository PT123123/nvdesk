# card_stats.ps1 — 卡片区域与旁边壁纸的亮度对比，用来判断"透明度好不好看"。
Add-Type -Path (Join-Path $PSScriptRoot "cardsink.cs")
[NvCardSink]::SetProcessDpiAwarenessContext(-4) | Out-Null

Add-Type -AssemblyName System.Drawing

function Stats($name, $x, $y, $w, $h) {
    $b = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($b)
    $g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size $w, $h))
    $g.Dispose()
    $sum = 0.0; $n = 0; $min = 255.0; $max = 0.0
    for ($i = 0; $i -lt $h; $i += 4) {
        for ($j = 0; $j -lt $w; $j += 4) {
            $c = $b.GetPixel($j, $i)
            $l = 0.299 * $c.R + 0.587 * $c.G + 0.114 * $c.B
            $sum += $l; $n++
            if ($l -lt $min) { $min = $l }
            if ($l -gt $max) { $max = $l }
        }
    }
    Write-Host ("{0}: mean={1:N1} min={2:N0} max={3:N0}" -f $name, ($sum / $n), $min, $max)
    $b.Dispose()
}

Stats 'card(MAIN 700,120)'  700 120 900 900
Stats 'wall-left'          40 120 400 900
Stats 'wall-right'         2430 120 120 900
