using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

// win_trace.cs — 高频记录桌面带相关窗口在 Win+D 前后的状态。
public class NvTarget { public IntPtr Hwnd; public string Name; }

public class NvWinTrace
{
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr p);
    public delegate bool EnumProc(IntPtr h, IntPtr p);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetWindow(IntPtr h, uint cmd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll")] public static extern bool PeekMessage(out MSG m, IntPtr h, uint f, uint l, uint r);
    [DllImport("user32.dll")] public static extern bool TranslateMessage(ref MSG m);
    [DllImport("user32.dll")] public static extern IntPtr DispatchMessage(ref MSG m);
    [DllImport("user32.dll", SetLastError = true)]
    public static extern IntPtr SetWinEventHook(uint a, uint b, IntPtr mod, WinEventCb cb, uint pid, uint tid, uint flags);
    [DllImport("user32.dll")] public static extern bool UnhookWinEvent(IntPtr h);

    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
    [StructLayout(LayoutKind.Sequential)] public struct MSG { public IntPtr H; public uint Msg; public IntPtr W; public IntPtr L; public uint Time; public int X; public int Y; }

    public delegate void WinEventCb(IntPtr hook, uint evt, IntPtr hwnd, int idObj, int idChild, uint thread, uint time);

    static int hookCount = 0;
    static readonly object gate = new object();

    static void Cb(IntPtr hook, uint evt, IntPtr hwnd, int o, int c, uint t, uint ms)
    {
        lock (gate) { hookCount++; }
    }

    const uint GW_HWNDPREV = 3;
    const uint EVENT_FOREGROUND = 0x0003, EVENT_MINSTART = 0x0016, EVENT_MINEND = 0x0017;
    const uint WINEVENT_OUTOFCONTEXT = 0, WINEVENT_SKIPOWNPROCESS = 2;

    public static string Run()
    {
        SetProcessDpiAwarenessContext(-4);
        var targets = new List<NvTarget>();
        EnumWindows(delegate(IntPtr h, IntPtr p)
        {
            var cn = new StringBuilder(128); GetClassNameW(h, cn, 128);
            string c = cn.ToString();
            if (c == "nvdesk_boxbg" || c == "nvdesk_boxrim" || c == "nvdesk_boxtitle" ||
                c == "nvdesk_engine_window" || c == "Progman")
                targets.Add(new NvTarget { Hwnd = h, Name = c });
            return true;
        }, IntPtr.Zero);

        IntPtr hook = SetWinEventHook(EVENT_FOREGROUND, EVENT_MINEND, IntPtr.Zero, Cb, 0, 0,
                                      WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);

        var sb = new StringBuilder();
        sb.AppendLine("targets=" + targets.Count + " hook=" + (hook != IntPtr.Zero));
        foreach (var t in targets) sb.AppendLine("  " + t.Name + " " + t.Hwnd);

        long start = DateTime.Now.Ticks;
        int toggleAt = 2000, restoreAt = 5000, end = 7000;
        bool toggled = false, restored = false;

        while ((DateTime.Now.Ticks - start) / 10000 < end)
        {
            long t = (DateTime.Now.Ticks - start) / 10000;
            if (!toggled && t >= toggleAt)
            {
                toggled = true;
                ToggleDesktop();
            }
            if (!restored && t >= restoreAt)
            {
                restored = true;
                ToggleDesktop();
            }

            int iconicCount = CountIconic();
            var line = new StringBuilder();
            line.Append(" iconic=" + iconicCount);
            line.Append(t.ToString().PadLeft(5));
            int hc; lock (gate) { hc = hookCount; }
            line.Append(" hookEvt=" + hc);
            foreach (var tg in targets)
            {
                RECT r; GetWindowRect(tg.Hwnd, out r);
                IntPtr prev = GetWindow(tg.Hwnd, GW_HWNDPREV);
                line.Append(" | ").Append(tg.Name.Replace("nvdesk_", ""))
                    .Append(" vis=").Append(IsWindowVisible(tg.Hwnd) ? 1 : 0)
                    .Append(" icn=").Append(IsIconic(tg.Hwnd) ? 1 : 0)
                    .Append(" (").Append(r.L).Append(",").Append(r.T).Append(",").Append(r.R).Append(",").Append(r.B).Append(")")
                    .Append(" up=").Append(prev);
            }
            sb.AppendLine(line.ToString());

            MSG msg;
            while (PeekMessage(out msg, IntPtr.Zero, 0, 0, 1)) { TranslateMessage(ref msg); DispatchMessage(ref msg); }
            System.Threading.Thread.Sleep(100);
        }
        if (hook != IntPtr.Zero) UnhookWinEvent(hook);
        return sb.ToString();
    }

    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, IntPtr extra);

    static int CountIconic()
    {
        int count = 0;
        EnumWindows(delegate(IntPtr h, IntPtr p)
        {
            if (!IsWindowVisible(h)) return true;
            RECT r; GetWindowRect(h, out r);
            if ((r.R - r.L) * (r.B - r.T) < 50000) return true;
            if (IsIconic(h)) count++;
            return true;
        }, IntPtr.Zero);
        return count;
    }

    static void ToggleDesktop()
    {
        const byte VK_LWIN = 0x5B, VK_D = 0x44;
        const uint KEYEVENTF_KEYUP = 0x0002;
        keybd_event(VK_LWIN, 0, 0, IntPtr.Zero);
        keybd_event(VK_D, 0, 0, IntPtr.Zero);
        keybd_event(VK_D, 0, KEYEVENTF_KEYUP, IntPtr.Zero);
        keybd_event(VK_LWIN, 0, KEYEVENTF_KEYUP, IntPtr.Zero);
    }
}
