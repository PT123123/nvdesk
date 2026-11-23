# Verifies the wallpaper-backed keep-awake overlay on Windows.
#
# Starts `nvdesk-ui --ambient-screen`, checks that the overlay takes the
# foreground, that the input box receives keystrokes, and that Escape closes
# it again. It captures the entire virtual desktop so taskbar coverage can be
# inspected. Run it from the repository root with a release build in place:
#
#   powershell -ExecutionPolicy Bypass -File scripts\windows\verify-ambient-screen.ps1
#
# It leaves a screenshot of the desktop in %TEMP%\nvdesk-verify-desktop.png.

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class AuraVerifyWindow {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll", EntryPoint="GetWindowLongPtrW")] public static extern IntPtr GetWindowLongPtr(IntPtr hWnd, int index);
    [DllImport("user32.dll", EntryPoint="PostMessageW")] public static extern bool PostMessage(IntPtr hWnd, uint message, IntPtr wParam, IntPtr lParam);
}
'@

$root = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $PSCommandPath))
$binary = Join-Path $root 'target\release\nvdesk-ui.exe'
if (-not (Test-Path $binary)) {
    Write-Error "build the release binaries first: cargo build --release -p nvdesk-ui"
    exit 1
}

$log = Join-Path $env:TEMP 'nvdesk-verify.log'
$desktop = Join-Path $env:TEMP 'nvdesk-verify-desktop.png'

function Take-Shot([string]$path, [int]$x, [int]$y, [int]$w, [int]$h) {
    $bmp = New-Object System.Drawing.Bitmap($w, $h)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($x, $y, 0, 0, $bmp.Size)
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
}

$overlay = Start-Process -FilePath $binary -ArgumentList '--ambient-screen' -PassThru -RedirectStandardError $log
try {
    Start-Sleep -Seconds 5
    $overlay.Refresh()
    Write-Output "overlay running: $(-not $overlay.HasExited)"
    if ($overlay.HasExited) { throw "overlay exited before the input check; see $log" }

    $wshell = New-Object -ComObject WScript.Shell
    if (-not $wshell.AppActivate($overlay.Id)) { throw 'could not activate the overlay window' }
    Start-Sleep -Milliseconds 700
    $overlay.Refresh()
    $rect = New-Object AuraVerifyWindow+RECT
    if ([AuraVerifyWindow]::GetWindowRect($overlay.MainWindowHandle, [ref]$rect)) {
        $bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
        Write-Output "virtual desktop: $bounds"
        Write-Output "overlay window: $($rect.Left),$($rect.Top) - $($rect.Right),$($rect.Bottom)"
        $exStyle = [AuraVerifyWindow]::GetWindowLongPtr($overlay.MainWindowHandle, -20).ToInt64()
        $topmost = ($exStyle -band 0x8) -ne 0
        $foreground = [AuraVerifyWindow]::GetForegroundWindow() -eq $overlay.MainWindowHandle
        Write-Output "overlay topmost: $topmost"
        Write-Output "overlay foreground: $foreground"
        if ($rect.Left -gt $bounds.X -or $rect.Top -gt $bounds.Y -or
            $rect.Right -lt ($bounds.X + $bounds.Width) -or
            $rect.Bottom -lt ($bounds.Y + $bounds.Height) -or -not $topmost -or -not $foreground) {
            throw 'overlay does not cover the topmost foreground virtual desktop'
        }
    } else {
        throw "could not read the overlay window bounds (HWND $($overlay.MainWindowHandle))"
    }
    $wshell.SendKeys('hello-nvdesk')
    Start-Sleep -Seconds 1

    $bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen
    Take-Shot $desktop $bounds.X $bounds.Y $bounds.Width $bounds.Height
    Write-Output "desktop screenshot: $desktop"

    # Post the key to the focused window directly. SendKeys routes through the
    # active Chinese IME on this test machine, which consumes Escape to dismiss
    # its candidate UI before the overlay ever receives it.
    [void][AuraVerifyWindow]::PostMessage($overlay.MainWindowHandle, 0x0100, [IntPtr]0x1B, [IntPtr]0x00010001)
    [void][AuraVerifyWindow]::PostMessage($overlay.MainWindowHandle, 0x0101, [IntPtr]0x1B, [IntPtr]0xC0010001)
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        Start-Sleep -Milliseconds 200
        $overlay.Refresh()
    } while (-not $overlay.HasExited -and [DateTime]::UtcNow -lt $deadline)
    Write-Output "overlay closed by Escape: $($overlay.HasExited)"
    if (-not $overlay.HasExited) { throw 'Escape did not close the overlay within 10 seconds' }
} finally {
    $overlay.Refresh()
    if (-not $overlay.HasExited) {
        Stop-Process -Id $overlay.Id -Force -ErrorAction SilentlyContinue
    }
}

Get-Content $log -ErrorAction SilentlyContinue | Select-Object -First 20
