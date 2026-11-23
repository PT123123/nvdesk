# Keep-awake overlay (lock screen look)

Windows only. The overlay is a full-screen window that shows the wallpapers the
displays currently have, with a blank input panel centered on the display where
the user invoked it. The overlay mutes the default audio output and keeps the
machine and displays awake while it is open.

**It is a simulation, not a Windows lock screen.** It never asks for a
password, never runs on the secure desktop and never locks the session. While
open, its topmost borderless window covers the virtual desktop, including the
taskbars and other windows. The input is only decorative scratch text; the
overlay can be dismissed with `Esc` or from the tray menu.

Entry points: tray menu → `锁屏（仿真保活）`, or the global hotkey
`Ctrl + Alt + L`. Both toggle: the second press closes the overlay again.
Code lives in `crates/nvdesk-ui/src/ambient_screen.rs`, the UI in
`crates/nvdesk-ui/ui/ambient_screen.slint`.

## What it does

- Paints the wallpaper of every display at the position that display covers,
  so a multi-monitor desktop looks exactly like the one behind it. The
  pictures are read from `IDesktopWallpaper` (the same interface the engine
  writes through) and cropped per display the way the engine's `Fill` style
  crops them.
- Keeps the system and the displays awake with
  `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)`
  for as long as the overlay is open. The request is released when the overlay
  closes, and it dies with the process if the overlay is killed.
- Mutes the default audio output while open and restores the prior mute state
  when it closes. The volume level is not changed.
- Takes the foreground so the input box can be typed into right away. The
  keystrokes that would otherwise be swallowed by the text field are
  intercepted before the focused element sees them, so `Esc` closes the
  overlay from anywhere.
- Centers the panel on the display under the pointer when the tray action or
  global shortcut is invoked. The panel grows to a comfortable size while
  remaining within smaller displays; the wallpaper overlay still covers the
  full virtual desktop so every taskbar stays hidden.
- Shows the system clock and date above the input box, refreshed every
  second. The strings come from `GetTimeFormatEx`/`GetDateFormatEx` with the
  user's locale, so the overlay prints the same clock format the rest of
  Windows prints; seconds are suppressed so the face only changes when the
  minute does.

## The input box

The only visible control is an empty password field: what is typed is masked on
screen, so a stray keystroke cannot leak on a screen somebody else can see.

Nothing typed into it is stored:

- It never reaches the config, the state file, the log or the daemon's socket.
  The overlay runs in its own `nvdesk-ui` process and is not even connected to
  the daemon's IPC socket.
- It lives in the Slint component only, and is wiped when the overlay closes.

The panel footer prints `按 Esc 退出 · 仿锁屏保活，不锁定会话`, so the
simulation states plainly what it is instead of looking like it authenticates.

## Process layout

The overlay runs in its own `nvdesk-ui --ambient-screen` process, so the daemon
keeps running the wallpaper engine and the overlay can be closed at any time.
The daemon keeps the child's handle, so a second request closes the overlay
instead of stacking a second full-screen window; the close is a `WM_CLOSE` to
the overlay's window, which lets it release the keep-awake request on its own.
If the overlay has no window yet, the daemon kills the child instead.

The hotkey is registered by the tray thread with `MOD_NOREPEAT`, so holding
the key down does not toggle the overlay over and over. Another application
may already own `Ctrl + Alt + L`; in that case the registration fails, the
tray logs a warning, and the overlay stays reachable through the tray menu.

## Verifying it by hand

```powershell
cargo build --release -p nvdesk-ui
powershell -ExecutionPolicy Bypass -File scripts\windows\verify-ambient-screen.ps1
```

The script starts the overlay, types into the input box, takes a screenshot of
the fullscreen overlay and checks that `Esc` closes the overlay again.
