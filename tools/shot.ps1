# shot.ps1 — capture the whole virtual screen to a PNG (DPI-aware coordinates).
# usage: powershell -File tools\shot.ps1 <out.png>
param([string]$Out = ".screenshots\shot.png")
Add-Type -TypeDefinition @"
using System.Runtime.InteropServices;
public class DpiHelper {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
"@
[DpiHelper]::SetProcessDPIAware() | Out-Null
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
$vs = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap([int]$vs.Width, [int]$vs.Height)
$g = [System.Drawing.Graphics]::FromImage($bmp)
# CAPTUREBLT: include layered windows — the engine band (DComp widgets) is
# WS_EX_LAYERED, and a plain SourceCopy BitBlt skips every layered window.
$g.CopyFromScreen([int]$vs.X, [int]$vs.Y, 0, 0, $bmp.Size, [System.Drawing.CopyPixelOperation]::SourceCopy -bor [System.Drawing.CopyPixelOperation]::CaptureBlt)
$g.Dispose()
$dir = Split-Path -Parent $Out
if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
Write-Output "saved $Out ($([int]$vs.Width)x$([int]$vs.Height) at $([int]$vs.X),$([int]$vs.Y))"
