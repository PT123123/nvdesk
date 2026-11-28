# ghost_probe.ps1 — 用 SendInput 真实输入验证拖拽幽灵：
#   1. 找 nvdesk_boxbg，取基准位图；
#   2. 在左半区找最密图标块，SendInput 移过去按下；
#   3. 分步真实移动（穿越阈值→幽灵应随光标绘制）；
#   4. 中途 PrintWindow 截图存盘，报告与基准的像素差（>0 = 幽灵可见）；
#   5. 松开（落点可指定），报告释放后是否复原。
# 用法: powershell -File tools/ghost_probe.ps1 [-Dx 360] [-Dy -72] [-KeepOverride]
param(
    [int]$Dx = 360,
    [int]$Dy = -72,
    [switch]$KeepOverride
)
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;
using System.Text;
public class GhostProbe {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, int d, IntPtr e);
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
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
    var bmp = new Bitmap(r.R - r.L, r.B - r.T, PixelFormat.Format32bppArgb);
    var g = Graphics.FromImage(bmp); var dc = g.GetHdc();
    PrintWindow(h, dc, 2); g.ReleaseHdc(dc); g.Dispose();
    return bmp;
  }
  public static void MoveTo(int sx, int sy) {
    int vx = GetSystemMetrics(76), vy = GetSystemMetrics(77);
    int vw = GetSystemMetrics(78), vh = GetSystemMetrics(79);
    uint nx = (uint)((sx - vx) * 65535 / vw);
    uint ny = (uint)((sy - vy) * 65535 / vh);
    mouse_event(0x4001, nx, ny, 0, IntPtr.Zero);
  }
  public static Point Densest(Bitmap b, int x0, int x1) {
    int best = 0, bx0 = 0, by0 = 0;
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
        if (n > best) { best = n; bx0 = bx; by0 = by; }
      }
    return best < 20 ? Point.Empty : new Point(bx0 + 16, by0 + 16);
  }
}
'@ -ReferencedAssemblies System.Drawing

$ovr = Join-Path $env:LOCALAPPDATA 'nvdesk\group-overrides.txt'
if (-not (Test-Path $ovr)) { New-Item -ItemType File -Path $ovr -Force | Out-Null }
$before = @(Get-Content $ovr -ErrorAction SilentlyContinue)

[GhostProbe]::SetProcessDpiAwarenessContext(-4) | Out-Null
$h = [GhostProbe]::Find('nvdesk_boxbg')
if ($h -eq [IntPtr]::Zero) { Write-Host 'FAIL: boxbg window not found'; exit 1 }
$rect = New-Object GhostProbe+RECT
$base = [GhostProbe]::Grab($h, [ref]$rect)
$p = [GhostProbe]::Densest($base, 0, [int]($base.Width / 2))
if ($p.IsEmpty) { Write-Host 'FAIL: no icon cluster'; exit 2 }
$sx = $rect.L + $p.X
$sy = $rect.T + $p.Y
Write-Host ("drag from screen ({0},{1}), delta ({2},{3})" -f $sx, $sy, $Dx, $Dy)

[GhostProbe]::MoveTo($sx, $sy)
Start-Sleep -Milliseconds 150
[GhostProbe]::mouse_event(0x0002, 0, 0, 0, [IntPtr]::Zero)   # LEFTDOWN
Start-Sleep -Milliseconds 150
for ($i = 1; $i -le 10; $i++) {
    [GhostProbe]::MoveTo($sx + [int]($Dx * $i / 10), $sy + [int]($Dy * $i / 10))
    Start-Sleep -Milliseconds 45
}
$mid = [GhostProbe]::Grab($h, [ref]$rect)
$mid.Save((Join-Path $PSScriptRoot '..\build\test-shots\ghost_mid.png'), [Drawing.Imaging.ImageFormat]::Png)
[GhostProbe]::mouse_event(0x0004, 0, 0, 0, [IntPtr]::Zero)   # LEFTUP
Start-Sleep -Milliseconds 500
$after = [GhostProbe]::Grab($h, [ref]$rect)

function Diff-Count($a, $b) {
    $n = 0
    for ($x = 0; $x -lt $a.Width; $x += 2) {
        for ($y = 0; $y -lt $a.Height; $y += 2) {
            if ($a.GetPixel($x, $y) -ne $b.GetPixel($x, $y)) { $n++ }
        }
    }
    $n
}
$diffMid = Diff-Count $base $mid
$diffAfter = Diff-Count $base $after
Write-Host ("mid-drag diff = {0}   (0 = ghost missing)" -f $diffMid)
Write-Host ("after-release diff = {0}   (layout changed by regroup = expected > 0)" -f $diffAfter)

$afterOvr = @(Get-Content $ovr -ErrorAction SilentlyContinue)
$changed = Compare-Object $before $afterOvr
if ($changed) { Write-Host 'overrides changed:'; $changed | ForEach-Object { Write-Host ("  " + $_.SideIndicator + " " + $_.InputObject) } }

if (-not $KeepOverride) {
    # 恢复测试前的 override 状态（拖进卡的动作会留痕）
    if ($before.Count -eq 0) { Remove-Item $ovr -ErrorAction SilentlyContinue } else { Set-Content -Path $ovr -Value $before }
    Write-Host 'overrides restored (daemon picks it up on next rescan/restart)'
}
$base.Dispose(); $mid.Dispose(); $after.Dispose()
