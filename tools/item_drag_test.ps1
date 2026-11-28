# item_drag_test.ps1 — 端到端验证虚拟卡片的「拖拽文件换卡」交互：
#   1. 找 nvdesk_boxbg 窗口，PrintWindow 取自身像素；
#   2. 在左/右半区各找一个图标色块质心（图标=高饱和彩色，卡身=暗石墨，标题=白色低饱和）；
#   3. 注入 WM_LBUTTONDOWN → WM_MOUSEMOVE… → WM_LBUTTONUP，模拟真实手势；
#   4. 对比 group-overrides.txt 前后差异（拖拽成功应新增 label→目标卡）。
# 用法: powershell -File tools/item_drag_test.ps1 [-ExpectNoChange]
param([switch]$ExpectNoChange)

$ErrorActionPreference = 'Stop'
$src = @"
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;
using System.Text;
public class DragTest {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  // FindWindowW is unreliable on this machine for shell-adjacent classes
  // (Progman included) — enumerate and compare class names instead, exactly
  // like card_probe.ps1.
  public static IntPtr Find(string want) {
    IntPtr found = IntPtr.Zero;
    EnumWindows(delegate(IntPtr h, IntPtr p) {
      var cn = new StringBuilder(128); GetClassNameW(h, cn, 128);
      if (cn.ToString() == want) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
  public static Bitmap Grab(IntPtr h, out RECT r) {
    GetWindowRect(h, out r);
    int w = r.R - r.L, hh = r.B - r.T;
    var bmp = new Bitmap(w, hh, PixelFormat.Format32bppArgb);
    var g = Graphics.FromImage(bmp); var dc = g.GetHdc();
    PrintWindow(h, dc, 2); g.ReleaseHdc(dc); g.Dispose();
    return bmp;
  }
  public static Point Centroid(Bitmap b, int x0, int x1) {
    // Densest 32px block wins: a plain average over the half would land
    // BETWEEN two cards' icon clusters — in a gap where neither item_under
    // nor card_at hits, and the injected gesture then does nothing at all.
    long[] sx = new long[1]; long[] sy = new long[1]; int[] best = new int[1];
    int bx0 = 0, by0 = 0;
    for (int by = 0; by + 32 <= b.Height; by += 32)
      for (int bx = x0; bx + 32 <= x1; bx += 32) {
        int n = 0;
        for (int y = by; y < by + 32; y += 2)
          for (int x = bx; x < bx + 32; x += 2) {
            Color c = b.GetPixel(x, y);
            int mx = Math.Max(c.R, Math.Max(c.G, c.B));
            int mn = Math.Min(c.R, Math.Min(c.G, c.B));
            if (mx - mn > 50 && mx > 90 && mx < 240) n++;
          }
        if (n > best[0]) { best[0] = n; bx0 = bx; by0 = by; }
      }
    if (best[0] < 20) return Point.Empty;
    // Centroid within the winning block only.
    long ax = 0, ay = 0; int cnt = 0;
    for (int y = by0; y < by0 + 32; y++)
      for (int x = bx0; x < bx0 + 32; x++) {
        Color c = b.GetPixel(x, y);
        int mx = Math.Max(c.R, Math.Max(c.G, c.B));
        int mn = Math.Min(c.R, Math.Min(c.G, c.B));
        if (mx - mn > 50 && mx > 90 && mx < 240) { ax += x; ay += y; cnt++; }
      }
    if (cnt == 0) return Point.Empty;
    return new Point((int)(ax / cnt), (int)(ay / cnt));
  }
  public static IntPtr Lparam(int x, int y) { return (IntPtr)((y << 16) | (x & 0xFFFF)); }
}
"@
Add-Type -TypeDefinition $src -ReferencedAssemblies System.Drawing

[DragTest]::SetProcessDpiAwarenessContext(-4) | Out-Null
$hwnd = [DragTest]::Find('nvdesk_boxbg')
if ($hwnd -eq [IntPtr]::Zero) { Write-Host 'FAIL: nvdesk_boxbg window not found'; exit 1 }

$rect = New-Object DragTest+RECT
$bmp = [DragTest]::Grab($hwnd, [ref]$rect)
Write-Host ("window rect=({0},{1})-({2},{3})" -f $rect.L, $rect.T, $rect.R, $rect.B)

$mid = [int]($bmp.Width / 2)
$srcPt = [DragTest]::Centroid($bmp, 0, $mid)
$dstPt = [DragTest]::Centroid($bmp, $mid, $bmp.Width)
$bmp.Dispose()
if ($srcPt.IsEmpty -or $dstPt.IsEmpty) { Write-Host 'FAIL: no icon clusters found (cards empty or all one card)'; exit 2 }
Write-Host ("source cell=({0},{1})  target cell=({2},{3})" -f $srcPt.X, $srcPt.Y, $dstPt.X, $dstPt.Y)

$ovr = Join-Path $env:LOCALAPPDATA 'nvdesk\group-overrides.txt'
if (-not (Test-Path $ovr)) { New-Item -ItemType File -Path $ovr -Force | Out-Null }
$before = @(Get-Content $ovr -ErrorAction SilentlyContinue)

# Inject the gesture: press → wander (cross the threshold) → glide → release.
$WM_LBUTTONDOWN = 0x0201; $WM_MOUSEMOVE = 0x0200; $WM_LBUTTONUP = 0x0202; $MK_LBUTTON = 1
[DragTest]::PostMessageW($hwnd, $WM_LBUTTONDOWN, [IntPtr]$MK_LBUTTON, [DragTest]::Lparam($srcPt.X, $srcPt.Y)) | Out-Null
Start-Sleep -Milliseconds 60
$steps = 14
for ($i = 1; $i -le $steps; $i++) {
  $x = $srcPt.X + [int](($dstPt.X - $srcPt.X) * $i / $steps)
  $y = $srcPt.Y + [int](($dstPt.Y - $srcPt.Y) * $i / $steps)
  [DragTest]::PostMessageW($hwnd, $WM_MOUSEMOVE, [IntPtr]$MK_LBUTTON, [DragTest]::Lparam($x, $y)) | Out-Null
  Start-Sleep -Milliseconds 40
}
[DragTest]::PostMessageW($hwnd, $WM_LBUTTONUP, [IntPtr]::Zero, [DragTest]::Lparam($dstPt.X, $dstPt.Y)) | Out-Null
Start-Sleep -Seconds 3

$after = @(Get-Content $ovr -ErrorAction SilentlyContinue)
$added = Compare-Object $before $after | Where-Object SideIndicator -eq '=>'
if ($added) {
  if ($ExpectNoChange) { Write-Host 'FAIL: overrides changed but none expected:'; $added | ForEach-Object { Write-Host ("  + " + $_.InputObject) }; exit 3 }
  Write-Host 'PASS: override persisted:'
  $added | ForEach-Object { Write-Host ("  + " + $_.InputObject) }
} elseif ($ExpectNoChange) {
  Write-Host 'PASS: no override change (as expected)'
} else {
  Write-Host 'WARN: no override change — either the drop landed on the source card, or the gesture did not engage. Check window/geometry.'
}
