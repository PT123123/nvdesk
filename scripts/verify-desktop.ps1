# verify-desktop.ps1 — R1 acceptance (report §10): is the engine really
# rendering UNDER the desktop icons?
#
# 1. Queries the engine pipe for NvStats (topology / fps / memory / cpu /
#    pause bits — the pause bits explain fps=0 before you look for pixels).
# 2. Grabs the COMPOSED virtual screen (CopyFromScreen). When nothing covers
#    the desktop and the engine is unpaused, the wallpaper pixels here ARE the
#    engine's output. Note: PrintWindow(PW_RENDERFULLCONTENT) on Progman does
#    NOT reach DComp visuals on Win11 24H2+ (measured on 25H2, see ADR 0001),
#    so it is kept only as an icon/wallpaper-layer integrity check.
param(
    [string]$Engine = "build\Release\wallpaper-engine.exe",
    [switch]$Demo,
    [switch]$StatsOnly
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

# ---- C# helper: PrintWindow on Progman + pipe client ------------------------
$src = @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

public static class NvDesk {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr FindWindowW(string cls, string title);

    [DllImport("user32.dll")]
    static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);

    [StructLayout(LayoutKind.Sequential)]
    struct RECT { public int L, T, R, B; }

    [DllImport("user32.dll")]
    static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);

    const uint PW_RENDERFULLCONTENT = 0x2;

    public static bool CaptureProgman(string path) {
        IntPtr progman = FindWindowW("Progman", null);
        if (progman == IntPtr.Zero) throw new Exception("Progman not found");
        RECT r;
        GetWindowRect(progman, out r);
        int w = r.R - r.L, h = r.B - r.T;
        using (var bmp = new System.Drawing.Bitmap(w, h))
        using (var g = System.Drawing.Graphics.FromImage(bmp)) {
            IntPtr hdc = g.GetHdc();
            bool ok = PrintWindow(progman, hdc, PW_RENDERFULLCONTENT);
            g.ReleaseHdc(hdc);
            if (!ok) throw new Exception("PrintWindow failed");
            bmp.Save(path, System.Drawing.Imaging.ImageFormat.Png);
        }
        return true;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct NvCmd {
        public uint Ver, Type, Monitor, Flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)]
        public string Path;
        [MarshalAs(UnmanagedType.ByValArray, SizeConst = 4)]
        public int[] A;
        public uint Rgba, Reserved;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct NvStats {
        public uint Ver, Hooked, Topology, Fps;
        public ulong Frames;
        public uint Dropped, Paused, PrivMb, CpuPermille, MediaKind;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)]
        public string Decoder;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateFileW(string name, uint access, uint share,
        IntPtr sa, uint disp, uint flags, IntPtr tmpl);

    [DllImport("kernel32.dll")]
    static extern bool WriteFile(IntPtr h, byte[] buf, uint n, out uint written, IntPtr ov);

    [DllImport("kernel32.dll")]
    static extern bool ReadFile(IntPtr h, byte[] buf, uint n, out uint read, IntPtr ov);

    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr h);

    static byte[] StructToBytes(object s) {
        int size = Marshal.SizeOf(s);
        byte[] b = new byte[size];
        IntPtr p = Marshal.AllocHGlobal(size);
        Marshal.StructureToPtr(s, p, false);
        Marshal.Copy(p, b, 0, size);
        Marshal.FreeHGlobal(p);
        return b;
    }

    static string PauseBits(uint mask) {
        string[] names = { "fullscreen", "lock", "monitor-off", "battery",
                           "remote", "hidden", "no-media", "manual" };
        var list = new System.Collections.Generic.List<string>();
        for (int i = 0; i < names.Length; i++)
            if ((mask & (1u << i)) != 0) list.Add(names[i]);
        return list.Count == 0 ? "none" : string.Join(",", list);
    }

    public static string Stats() {
        IntPtr h = CreateFileW(@"\\.\pipe\nvdesk-engine", 0xC0000000, 0, IntPtr.Zero, 3, 0, IntPtr.Zero);
        if (h == (IntPtr)(-1)) return "engine pipe not available (is wallpaper-engine.exe running?)";
        var cmd = new NvCmd();
        cmd.Ver = 5; cmd.Type = 10; cmd.A = new int[4]; cmd.Path = "";
        byte[] req = StructToBytes(cmd);
        uint w;
        WriteFile(h, req, (uint)req.Length, out w, IntPtr.Zero);
        byte[] rep = new byte[176];
        uint r;
        string result;
        if (ReadFile(h, rep, (uint)rep.Length, out r, IntPtr.Zero) && r == 176) {
            GCHandle gh = GCHandle.Alloc(rep, GCHandleType.Pinned);
            NvStats s = (NvStats)Marshal.PtrToStructure(gh.AddrOfPinnedObject(), typeof(NvStats));
            gh.Free();
            string topo = s.Topology == 1 ? "layered" : (s.Topology == 0 ? "classic" : "none");
            string kind = s.MediaKind == 1 ? "video" : (s.MediaKind == 2 ? "image" : (s.MediaKind == 3 ? "gif" : (s.MediaKind == 4 ? "demo" : "none")));
            result = string.Format(
                "hooked={0} topology={1} fps={2} frames={3} dropped={4} priv_mb={5} cpu={6} permille media={7} decoder={8} paused={9}",
                s.Hooked, topo, s.Fps, s.Frames, s.Dropped, s.PrivMb, s.CpuPermille, kind, s.Decoder, PauseBits(s.Paused));
        } else {
            result = "no stats reply";
        }
        CloseHandle(h);
        return result;
    }

    public static string SendDemo() {
        IntPtr h = CreateFileW(@"\\.\pipe\nvdesk-engine", 0xC0000000, 0, IntPtr.Zero, 3, 0, IntPtr.Zero);
        if (h == (IntPtr)(-1)) return "engine pipe not available";
        var cmd = new NvCmd();
        cmd.Ver = 5; cmd.Type = 1; cmd.A = new int[4]; cmd.Path = ""; // NV_SET_MEDIA empty = demo/none
        byte[] req = StructToBytes(cmd);
        uint w;
        WriteFile(h, req, (uint)req.Length, out w, IntPtr.Zero);
        CloseHandle(h);
        return "NV_SET_MEDIA(\"\") sent";
    }
}
'@

Add-Type -TypeDefinition $src -ReferencedAssemblies System.Drawing

function Capture-ComposedScreen([string]$path) {
    Add-Type -AssemblyName System.Windows.Forms
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($b.X, $b.Y, 0, 0, $bmp.Size)
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
}

if (-not $StatsOnly) {
    Write-Host "== engine stats =="
    Write-Host ([NvDesk]::Stats())

    if ($Demo) {
        Write-Host "== switching engine to demo gradient =="
        Write-Host ([NvDesk]::SendDemo())
        Start-Sleep -Milliseconds 800
        Write-Host ([NvDesk]::Stats())
    }

    $composed = Join-Path $env:TEMP "nvdesk-desktop.png"
    Capture-ComposedScreen $composed
    Write-Host "== composed virtual screen: $composed =="
    Write-Host "  R1 acceptance: engine unpaused (paused=none) + nothing covering the"
    Write-Host "  desktop => the wallpaper pixels in this PNG are the engine's output."

    $shot = Join-Path $env:TEMP "nvdesk-progman.png"
    [NvDesk]::CaptureProgman($shot) | Out-Null
    Write-Host "== Progman PrintWindow: $shot =="
    Write-Host "  Integrity check only: proves the icon/wallpaper layer still renders."
    Write-Host "  (DComp visuals are NOT reachable via PrintWindow on Win11 24H2+;"
    Write-Host "   engine pixels must be judged from the composed-screen capture.)"
} else {
    Write-Host ([NvDesk]::Stats())
}
