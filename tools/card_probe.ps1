# card_probe.ps1 — 找到 nvdesk 卡片窗口的真实矩形，逐卡渲染亮度 ASCII 图并
# 报告关键颜色（最亮像素=标题文字，最饱和像素=强调色）。
$src = @"
using System;
using System.Collections.Generic;
using System.Text;
using System.Runtime.InteropServices;
public class NvCardProbe {
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
    public delegate bool EnumProc(IntPtr h, IntPtr p);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    public class Win { public string C; public int L, T, R, B; }
    public static List<Win> Cards() {
        SetProcessDpiAwarenessContext(-4);
        var list = new List<Win>();
        EnumWindows(delegate(IntPtr h, IntPtr p) {
            var cn = new StringBuilder(128); GetClassNameW(h, cn, 128);
            string c = cn.ToString();
            if (c.StartsWith("nvdesk_") && IsWindowVisible(h)) {
                RECT r; GetWindowRect(h, out r);
                list.Add(new Win { C = c, L = r.L, T = r.T, R = r.R, B = r.B });
            }
            return true;
        }, IntPtr.Zero);
        return list;
    }
}
"@
Add-Type -TypeDefinition $src

Add-Type -AssemblyName System.Drawing

$wins = [NvCardProbe]::Cards()
foreach ($w in $wins) {
    Write-Host ("win {0} ({1},{2})-({3},{4}) {5}x{6}" -f $w.C, $w.L, $w.T, $w.R, $w.B, ($w.R-$w.L), ($w.B-$w.T))
}

$fills = $wins | Where-Object { $_.C -eq 'nvdesk_boxbg' }
if (-not $fills) { Write-Host 'no visible boxbg'; exit }

$w = $fills[0]
$w0 = [Math]::Max(1, $w.R - $w.L); $h0 = [Math]::Max(1, $w.B - $w.T)
$b = New-Object System.Drawing.Bitmap $w0, $h0
$g = [System.Drawing.Graphics]::FromImage($b)
$g.CopyFromScreen($w.L, $w.T, 0, 0, (New-Object System.Drawing.Size $w0, $h0))
$g.Dispose()

$chars = ' .:-=+*#%@'
$cols = 72; $rows = 34
$bright = @(0,0,0); $bl = 0.0
$vivid = @(0,0,0); $vs = -1.0
for ($i = 0; $i -lt $rows; $i++) {
    $row = ''
    for ($j = 0; $j -lt $cols; $j++) {
        $x = [int]($j * $w0 / $cols); $y = [int]($i * $h0 / $rows)
        $c = $b.GetPixel($x, $y)
        $l = 0.299*$c.R + 0.587*$c.G + 0.114*$c.B
        if ($l -gt $bl) { $bl = $l; $bright = @($c.R,$c.G,$c.B) }
        $mx = [Math]::Max($c.R,[Math]::Max($c.G,$c.B)); $mn = [Math]::Min($c.R,[Math]::Min($c.G,$c.B))
        $s = ($mx - $mn)
        if ($s -gt $vs) { $vs = $s; $vivid = @($c.R,$c.G,$c.B) }
        $row += $chars[[Math]::Min(9,[int]($l/26))]
    }
    Write-Host $row
}
Write-Host ("brightest=({0},{1},{2}) vivid=({3},{4},{5}) sat={6:N0}" -f $bright[0],$bright[1],$bright[2],$vivid[0],$vivid[1],$vivid[2],$vs)

# bright-pixel census: a leftover white title pill would show up as a large
# contiguous bright block; header TEXT stays a thin minority.
$nb = 0; $sx = 0; $sy = 0
for ($y = 0; $y -lt $h0; $y += 2) {
    for ($x = 0; $x -lt $w0; $x += 2) {
        $c = $b.GetPixel($x, $y)
        $l = 0.299*$c.R + 0.587*$c.G + 0.114*$c.B
        if ($l -gt 200) { $nb++; $sx += $x; $sy += $y }
    }
}
Write-Host ("bright(>200) count={0} centroid=({1:N0},{2:N0})" -f $nb, ($(if($nb){$sx/$nb}else{0})), ($(if($nb){$sy/$nb}else{0})))

# horizontal scan through the first card header (text/accent-bar row)
foreach ($yy in @(60, 70, 90)) {
    $line = "row y=$yy : "
    for ($x = 0; $x -lt [Math]::Min(700, $w0); $x += 14) {
        $c = $b.GetPixel($x, $yy)
        $line += ("{0:X2}{1:X2}{2:X2} " -f $c.R, $c.G, $c.B)
    }
    Write-Host $line
}
# vertical scan through the left edge of the first card (rim + body gradient)
$col = "col x=580 : "
for ($y = 0; $y -lt [Math]::Min(400, $h0); $y += 12) {
    $c = $b.GetPixel(580, $y)
    $col += ("{0:X2}{1:X2}{2:X2} " -f $c.R, $c.G, $c.B)
}
Write-Host $col
$b.Dispose()
