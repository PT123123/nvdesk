# shotcap.ps1 — CAPTUREBLT screen capture (includes layered/DComp windows).
# usage: powershell -File tools\shotcap.ps1 <out.png> [x y w h]
param([string]$Out = ".screenshots\shot.png", [int]$X = -99999, [int]$Y = -99999, [int]$W = 0, [int]$H = 0)
if (-not ("ShotCap" -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class ShotCap {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    [DllImport("user32.dll")] static extern IntPtr GetDC(IntPtr h);
    [DllImport("user32.dll")] static extern int ReleaseDC(IntPtr h, IntPtr dc);
    [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleDC(IntPtr dc);
    [DllImport("gdi32.dll")] static extern IntPtr CreateCompatibleBitmap(IntPtr dc, int w, int h);
    [DllImport("gdi32.dll")] static extern IntPtr SelectObject(IntPtr dc, IntPtr obj);
    [DllImport("gdi32.dll")] static extern bool BitBlt(IntPtr dst, int dx, int dy, int w, int h, IntPtr src, int sx, int sy, uint rop);
    [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr o);
    [DllImport("gdi32.dll")] static extern bool DeleteDC(IntPtr dc);
    // Raw GDI capture: BitBlt rop SRCCOPY|CAPTUREBLT includes layered windows
    // (the engine band with the DComp widgets is WS_EX_LAYERED; a plain
    // SRCCOPY capture skips every layered window and shows an empty desktop).
    public static void Capture(string path, int x, int y, int w, int h) {
        IntPtr sdc = GetDC(IntPtr.Zero);
        IntPtr mdc = CreateCompatibleDC(sdc);
        IntPtr bmp = CreateCompatibleBitmap(sdc, w, h);
        IntPtr old = SelectObject(mdc, bmp);
        BitBlt(mdc, 0, 0, w, h, sdc, x, y, 0x40CC0020u);
        SelectObject(mdc, old);
        using (var img = System.Drawing.Image.FromHbitmap(bmp)) {
            img.Save(path, System.Drawing.Imaging.ImageFormat.Png);
        }
        DeleteObject(bmp);
        DeleteDC(mdc);
        ReleaseDC(IntPtr.Zero, sdc);
    }
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int n);
    public static string VirtualScreen() {
        SetProcessDPIAware();
        return string.Format("virtual={0},{1},{2},{3}",
            GetSystemMetrics(76), GetSystemMetrics(77), GetSystemMetrics(78), GetSystemMetrics(79));
    }
}
"@ -ReferencedAssemblies System.Drawing
}
[ShotCap]::SetProcessDPIAware() | Out-Null
if ($W -le 0 -or $H -le 0) {
    $parts = ([ShotCap]::VirtualScreen() -replace 'virtual=','') -split ','
    $X = [int]$parts[0]; $Y = [int]$parts[1]
    $W = [int]$parts[2]; $H = [int]$parts[3]
}
$dir = Split-Path -Parent $Out
if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
[ShotCap]::Capture($Out, $X, $Y, $W, $H)
Write-Output "saved $Out ($W x $H at $X,$Y)"
