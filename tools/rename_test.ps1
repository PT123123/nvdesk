# rename_test.ps1 — 端到端验证「重命名选中项(&R)」。全实时坐标：
#   GetWindowRgn 读 FILL 窗口 region（=卡片并集，活真值）→ 取最靠下的卡 →
#   卡内像素扫第一格图标 → 点击选中 → 右键卡头 → 卡片菜单 → MN_GETHMENU
#   枚举「重命名选中项」→ 真实点击 → 对话框 → SendInput 完整 Unicode 打名
#   → 回车 → 桌面清单 diff 找被改名项 → 还原。
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;
using System.Text;
public class RenameTest {
  [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
  public delegate bool EnumProc(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern int GetWindowRgn(IntPtr h, IntPtr rgn);
  [DllImport("gdi32.dll")] public static extern IntPtr CreateRectRgn(int a, int b, int c, int d);
  [DllImport("gdi32.dll")] public static extern int GetRegionData(IntPtr h, uint n, IntPtr buf);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr SendMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetMenuStringW(IntPtr h, uint i, StringBuilder s, int n, uint f);
  [DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr h);
  [DllImport("user32.dll")] public static extern bool GetMenuItemRect(IntPtr hWnd, IntPtr h, uint i, out RECT r);
  [DllImport("user32.dll")] public static extern uint SendInput(uint n, IntPtr inputs, int size);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, int d, IntPtr e);
  [StructLayout(LayoutKind.Sequential)]
  public struct KEYBINPUT { public ushort type; public ushort vk; public ushort scan; public uint flags; public uint time; public IntPtr extra; public uint pad0; public uint pad1; }
  static IntPtr KeyPtr(ushort vk, ushort scan, uint flags) {
    var kb = new KEYBINPUT { type = 1, vk = vk, scan = scan, flags = flags, time = 0, extra = IntPtr.Zero, pad0 = 0, pad1 = 0 };
    int size = Marshal.SizeOf(typeof(KEYBINPUT));
    IntPtr p = Marshal.AllocHGlobal(size);
    Marshal.StructureToPtr(kb, p, false);
    return p;
  }
  public static void SendKey(ushort vk, ushort scan, uint flags) {
    int size = Marshal.SizeOf(typeof(KEYBINPUT));
    IntPtr p = KeyPtr(vk, scan, flags);
    SendInput(1, p, size);
    Marshal.FreeHGlobal(p);
  }
  public static void Char(char c) {
    SendKey(0, c, 4);
    SendKey(0, c, 4 | 2);
  }
  public static void Enter() {
    SendKey(0x0D, 0, 0);
    SendKey(0x0D, 0, 2);
  }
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
  public static List<int[]> RegionRects(IntPtr hwnd) {
    var rgn = CreateRectRgn(0, 0, 0, 0);
    if (GetWindowRgn(hwnd, rgn) == 0) return new List<int[]>();
    uint need = (uint)GetRegionData(rgn, 0, IntPtr.Zero);
    var buf = Marshal.AllocHGlobal((int)need);
    GetRegionData(rgn, need, buf);
    int count = Marshal.ReadInt32(buf, 8);
    var rects = new List<int[]>();
    for (int i = 0; i < count; i++) {
      var r = new int[4];
      for (int k = 0; k < 4; k++) r[k] = Marshal.ReadInt32(buf, 32 + i * 16 + k * 4);
      if (r[2] - r[0] > 60 && r[3] - r[1] > 60) rects.Add(r);
    }
    Marshal.FreeHGlobal(buf);
    return rects;
  }
  public static IntPtr Lparam(int x, int y) { return (IntPtr)((y << 16) | (x & 0xFFFF)); }
  public static bool Iconish(Color c) {
    int mx = Math.Max(c.R, Math.Max(c.G, c.B));
    int mn = Math.Min(c.R, Math.Min(c.G, c.B));
    return mx - mn > 50 && mx > 90 && mx < 240;
  }
  public static Point FirstIconIn(Bitmap b, int[] card, int headerBottom) {
    int x0 = Math.Max(4, card[0] + 4), x1 = Math.Min(b.Width, card[2] - 4);
    for (int by = headerBottom; by + 32 < card[3]; by += 8) {
      int n = 0; long sx = 0, sy = 0;
      for (int y = by; y < by + 32; y += 2)
        for (int x = x0; x < x1; x += 2) {
          if (Iconish(b.GetPixel(x, y))) { sx += x; sy += y; n++; }
        }
      if (n >= 40) return new Point((int)(sx / n), (int)(sy / n));
    }
    return Point.Empty;
  }
  public static void Click(int x, int y) {
    SetCursorPos(x, y);
    System.Threading.Thread.Sleep(120);
    mouse_event(2, 0, 0, 0, IntPtr.Zero);
    System.Threading.Thread.Sleep(60);
    mouse_event(4, 0, 0, 0, IntPtr.Zero);
  }
}
'@ -ReferencedAssemblies System.Drawing

$desktop = [Environment]::GetFolderPath('Desktop')
$before = @(Get-ChildItem -LiteralPath $desktop | ForEach-Object { $_.Name } | Sort-Object)

[RenameTest]::SetProcessDpiAwarenessContext(-4) | Out-Null
$fill = [RenameTest]::Find('nvdesk_boxbg')
if ($fill -eq [IntPtr]::Zero) { Write-Host 'FAIL: no card window'; exit 1 }
$rect = New-Object RenameTest+RECT
$base = [RenameTest]::Grab($fill, [ref]$rect)

$body = $null
foreach ($r in [RenameTest]::RegionRects($fill)) {
    if ($null -eq $body -or $r[1] -lt $body[1]) { $body = $r }
}
if ($null -eq $body) { Write-Host 'FAIL: no card region'; exit 2 }
$hx = $body[0] + 12
$hy = $body[1] + 16
Write-Host ("bottom card: {0}  header ({1},{2})" -f ($body -join ','), $hx, $hy)

$icon = [RenameTest]::FirstIconIn($base, $body, $body[1] + 56)
if ($icon.IsEmpty) { Write-Host 'FAIL: no icon in card'; exit 2 }
Write-Host ("icon point: ({0},{1})" -f $icon.X, $icon.Y)
[RenameTest]::PostMessageW($fill, 0x0201, [IntPtr]1, [RenameTest]::Lparam($icon.X, $icon.Y)) | Out-Null
Start-Sleep -Milliseconds 120
[RenameTest]::PostMessageW($fill, 0x0202, [IntPtr]::Zero, [RenameTest]::Lparam($icon.X, $icon.Y)) | Out-Null
Start-Sleep -Milliseconds 250
$selected = [RenameTest]::Grab($fill, [ref]$rect)
$wash = 0
for ($x = $icon.X - 40; $x -lt $icon.X + 40; $x += 2) {
    for ($y = $icon.Y - 40; $y -lt $icon.Y + 40; $y += 2) {
        if ($base.GetPixel($x, $y) -ne $selected.GetPixel($x, $y)) { $wash++ }
    }
}
Write-Host ("selection wash diff = " + $wash)
if ($wash -eq 0) { Write-Host 'FAIL: item was not selected'; exit 3 }

[RenameTest]::PostMessageW($fill, 0x0204, [IntPtr]::Zero, [RenameTest]::Lparam($hx, $hy)) | Out-Null
$menuWnd = [IntPtr]::Zero
for ($i = 0; $i -lt 10; $i++) {
    Start-Sleep -Milliseconds 150
    $menuWnd = [RenameTest]::Find('#32768')
    if ($menuWnd -ne [IntPtr]::Zero) { break }
}
if ($menuWnd -eq [IntPtr]::Zero) { Write-Host 'FAIL: card menu did not open'; exit 4 }
Write-Host 'card menu is open'

$hmenu = [RenameTest]::SendMessageW($menuWnd, 0x01E1, [IntPtr]::Zero, [IntPtr]::Zero)
$count = [RenameTest]::GetMenuItemCount($hmenu)
$target = -1
for ($i = 0; $i -lt $count; $i++) {
    $sb = New-Object System.Text.StringBuilder 256
    [RenameTest]::GetMenuStringW($hmenu, $i, $sb, 256, 0x0FFF) | Out-Null
    if ($sb.ToString().StartsWith('重命名选中项')) { $target = $i }
}
if ($target -lt 0) { Write-Host 'FAIL: rename item missing (selection belongs to another card?)'; exit 5 }
$ir = New-Object RenameTest+RECT
[RenameTest]::GetMenuItemRect([IntPtr]::Zero, $hmenu, $target, [ref]$ir) | Out-Null
$ix = [int]($ir.L + (($ir.R - $ir.L) / 2))
$iy = [int]($ir.T + (($ir.B - $ir.T) / 2))
Write-Host ("rename item at screen ({0},{1})" -f $ix, $iy)
[RenameTest]::Click($ix, $iy)
Start-Sleep -Milliseconds 800

$box = [RenameTest]::Find('nvdesk_renamebox')
if ($box -eq [IntPtr]::Zero) { Write-Host 'FAIL: rename dialog did not open'; exit 6 }
Write-Host 'rename dialog is open'
foreach ($c in 'zzz-改名成功'.ToCharArray()) { [RenameTest]::Char($c); Start-Sleep -Milliseconds 15 }
Start-Sleep -Milliseconds 400
[RenameTest]::Enter()
Start-Sleep -Seconds 2

$after = @(Get-ChildItem -LiteralPath $desktop | ForEach-Object { $_.Name } | Sort-Object)
$gone = Compare-Object $before $after | Where-Object SideIndicator -eq '<='
$came = Compare-Object $before $after | Where-Object SideIndicator -eq '=>'
if ($gone -and $came) {
    $oldName = ($gone | Select-Object -First 1).InputObject
    $newName = ($came | Select-Object -First 1).InputObject
    Write-Host ("PASS: [" + $oldName + "] -> [" + $newName + "]")
    Move-Item -LiteralPath (Join-Path $desktop $newName) -Destination (Join-Path $desktop $oldName) -Force
    Write-Host 'restored'
    Start-Sleep -Seconds 3
} else {
    Write-Host 'FAIL: nothing renamed on disk'
    exit 7
}
