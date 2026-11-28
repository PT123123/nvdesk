using System;
using System.Text;
using System.Runtime.InteropServices;

public class NvZOrder
{
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
    public delegate bool EnumProc(IntPtr h, IntPtr p);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);

    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int L, T, R, B; }

    public static string Dump()
    {
        SetProcessDpiAwarenessContext(-4);
        var sb = new StringBuilder();
        int rank = 0;
        EnumWindows(delegate(IntPtr h, IntPtr p)
        {
            RECT r; GetWindowRect(h, out r);
            int w = r.R - r.L, ht = r.B - r.T;
            bool nearMain = r.L < 2560 && r.R > 0 && r.T < 1440 && r.B > 0;
            if (!nearMain || w < 400 || ht < 300) return true;
            var cn = new StringBuilder(128); GetClassNameW(h, cn, 128);
            sb.AppendLine(rank + " " + cn + " (" + r.L + "," + r.T + ") " + w + "x" + ht);
            rank++;
            return true;
        }, IntPtr.Zero);
        return sb.ToString();
    }
}
