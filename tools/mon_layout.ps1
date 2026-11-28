Add-Type -AssemblyName System.Windows.Forms
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class M2 { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(int v); }'
[M2]::SetProcessDpiAwarenessContext(-4) | Out-Null
[System.Windows.Forms.Screen]::AllScreens | ForEach-Object {
    Write-Host ($_.DeviceName + ' bounds=(' + $_.Bounds.X + ',' + $_.Bounds.Y + ') ' + $_.Bounds.Width + 'x' + $_.Bounds.Height + ' primary=' + $_.Primary)
}
