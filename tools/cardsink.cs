using System;
using System.Runtime.InteropServices;

public class NvCardSink
{
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v);
}
