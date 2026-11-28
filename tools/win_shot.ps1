# win_shot.ps1 — PrintWindow(PW_RENDERFULLCONTENT) 只截某个窗口自身的像素，
# 不受上层窗口/壁纸干扰。输出每张卡片的包围盒、不透明占比、以及顶部条带的颜色序列。
param([string]$Class = 'nvdesk_boxbg', [string]$OutPng = '')
$src = @"
using System;
using System.Collections.Generic;
using System.Text;
using System.Runtime.InteropServices;
public class NvWinShot {
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
    public delegate bool EnumProc(IntPtr h, IntPtr p);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
    [DllImport("user32.dll")] public static extern IntPtr GetDC(IntPtr h);
    [DllImport("user32.dll")] public static extern int ReleaseDC(IntPtr h, IntPtr dc);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    public class Win { public IntPtr H; public string C; public int L, T, R, B; }
    public static List<Win> Wins(string want) {
        SetProcessDpiAwarenessContext(-4);
        var list = new List<Win>();
        EnumWindows(delegate(IntPtr h, IntPtr p) {
            var cn = new StringBuilder(128); GetClassNameW(h, cn, 128);
            string c = cn.ToString();
            if (c == want && IsWindowVisible(h)) {
                RECT r; GetWindowRect(h, out r);
                list.Add(new Win { H = h, C = c, L = r.L, T = r.T, R = r.R, B = r.B });
            }
            return true;
        }, IntPtr.Zero);
        return list;
    }
    public static void Shoot(IntPtr hwnd, IntPtr dc, int w, int hh) { PrintWindow(hwnd, dc, 2); }
}
"@
Add-Type -TypeDefinition $src
Add-Type -AssemblyName System.Drawing

$wins = [NvWinShot]::Wins($Class)
if (-not $wins) { Write-Host "no $Class"; exit }
$w = $wins[0]
$w0 = $w.R - $w.L; $h0 = $w.B - $w.T
$b = New-Object System.Drawing.Bitmap $w0, $h0, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$g = [System.Drawing.Graphics]::FromImage($b)
$g.Clear([System.Drawing.Color]::Transparent)
$hdc = $g.GetHdc()
[NvWinShot]::Shoot($w.H, $hdc, $w0, $h0)
$g.ReleaseHdc($hdc)
$g.Dispose()
if ($OutPng) { $b.Save($OutPng) }

# opaque-pixel connected runs per row: report card bounding boxes as horizontal
# bands where >2% of the row is opaque, merged vertically.
$rows = New-Object 'int[]' $h0
for ($y = 0; $y -lt $h0; $y++) {
    $n = 0
    for ($x = 0; $x -lt $w0; $x++) {
        if ($b.GetPixel($x, $y).A -gt 40) { $n++ }
    }
    $rows[$y] = $n
}
$inBand = $false; $bandStart = 0
for ($y = 0; $y -lt $h0; $y++) {
    $on = $rows[$y] -gt [Math]::Max(4, $w0 / 50)
    if ($on -and -not $inBand) { $inBand = $true; $bandStart = $y }
    if ((-not $on) -and $inBand) {
        $inBand = $false
        $minX = $w0; $maxX = 0; $cnt = 0
        for ($yy = $bandStart; $yy -lt $y; $yy += 2) {
            for ($xx = 0; $xx -lt $w0; $xx += 2) {
                if ($b.GetPixel($xx, $yy).A -gt 40) { $cnt++; if ($xx -lt $minX) { $minX = $xx }; if ($xx -gt $maxX) { $maxX = $xx } }
            }
        }
        Write-Host ("card band y=[{0}..{1}] x=[{2}..{3}] opaqueSamples={4}" -f ($bandStart+$w.T), ($y-1+$w.T), ($minX+$w.L), ($maxX+$w.L), $cnt)
    }
}
if ($inBand) { Write-Host ("card band y=[{0}..{1}] (open)" -f ($bandStart+$w.T), ($h0-1+$w.T)) }

# coarse category map of the window's own pixels:
#   ' ' transparent (outside region)   '.' dark body (graphite)
#   'X' opaque near-black              '#' bright (text/icons/rim)
$cols = 96; $rows = 40
for ($i = 0; $i -lt $rows; $i++) {
    $row = ''
    for ($j = 0; $j -lt $cols; $j++) {
        $x = [int]($j * $w0 / $cols); $y = [int]($i * $h0 / $rows)
        $c = $b.GetPixel($x, $y)
        if ($c.A -lt 40) { $row += ' ' }
        elseif ($c.R + $c.G + $c.B -lt 60) { $row += 'X' }
        else {
            $l = 0.299*$c.R + 0.587*$c.G + 0.114*$c.B
            $row += $(if ($l -gt 120) { '#' } else { '.' })
        }
    }
    Write-Host $row
}
$b.Dispose()
