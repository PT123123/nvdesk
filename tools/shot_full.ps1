# shot_full.ps1 — 整个虚拟桌面的 CAPTUREBLT 抓图（含分层/DComp 窗口）。
#
# 与 shotcap.ps1 的差别：先 SetProcessDpiAwarenessContext(-4)（Per-Monitor V2），
# 并用 SM_*VIRTUALSCREEN 取真实物理范围——混合 DPI 多屏下系统级 DPI 感知会把坐标
# 虚拟化，截出来的尺寸和屏序都不可信。
#
# usage: powershell -File tools\shot_full.ps1 <out.png>

param([string]$Out = ".screenshots\full.png")

if (-not ("NvFullShot" -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class NvFullShot {
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
    [DllImport("user32.dll")] public static extern IntPtr GetDC(IntPtr h);
    [DllImport("user32.dll")] public static extern int ReleaseDC(IntPtr h, IntPtr dc);
    [DllImport("gdi32.dll")] public static extern IntPtr CreateCompatibleDC(IntPtr dc);
    [DllImport("gdi32.dll")] public static extern IntPtr CreateCompatibleBitmap(IntPtr dc, int w, int h);
    [DllImport("gdi32.dll")] public static extern IntPtr SelectObject(IntPtr dc, IntPtr o);
    [DllImport("gdi32.dll")] public static extern bool BitBlt(IntPtr d, int x, int y, int w, int h, IntPtr s, int sx, int sy, uint rop);
    [DllImport("gdi32.dll")] public static extern bool DeleteObject(IntPtr o);
    [DllImport("gdi32.dll")] public static extern bool DeleteDC(IntPtr dc);

    public static void Capture(string path) {
        SetProcessDpiAwarenessContext(-4);
        int vx = GetSystemMetrics(76), vy = GetSystemMetrics(77);
        int vw = GetSystemMetrics(78), vh = GetSystemMetrics(79);
        IntPtr sdc = GetDC(IntPtr.Zero);
        IntPtr mdc = CreateCompatibleDC(sdc);
        IntPtr bmp = CreateCompatibleBitmap(sdc, vw, vh);
        IntPtr old = SelectObject(mdc, bmp);
        BitBlt(mdc, 0, 0, vw, vh, sdc, vx, vy, 0x40CC0020u);  // SRCCOPY | CAPTUREBLT
        SelectObject(mdc, old);
        using (var img = System.Drawing.Image.FromHbitmap(bmp)) { img.Save(path); }
        DeleteObject(bmp);
        DeleteDC(mdc);
        ReleaseDC(IntPtr.Zero, sdc);
    }
}
"@ -ReferencedAssemblies System.Drawing
}

if (-not [System.IO.Path]::IsPathRooted($Out)) { $Out = Join-Path (Get-Location).Path $Out }
New-Item -ItemType Directory -Force -Path (Split-Path $Out) | Out-Null
[NvFullShot]::Capture($Out)
Write-Host "saved $Out ($((Get-Item $Out).Length) bytes)"
