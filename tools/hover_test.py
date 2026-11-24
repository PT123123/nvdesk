# hover_test.py — read LWA alpha of one widget overlay before/while hovering.
# usage: python tools\hover_test.py <rect_left> ; hovers its center after a
# idle move elsewhere. Prints GetLayeredWindowAttributes transitions.
import ctypes
import ctypes.wintypes as wt
import sys
import time

user32 = ctypes.windll.user32
user32.SetProcessDPIAware()
user32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]
dwmapi = ctypes.windll.dwmapi

left = int(sys.argv[1])
target = None
EnumWindowsProc = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)

def on_w(hwnd, lp):
    global target
    buf = ctypes.create_unicode_buffer(128)
    user32.GetClassNameW(hwnd, buf, 128)
    if buf.value == "nvdesk_widget_input":
        # hit-testing follows the USER32 rect; if it reads as zeroed (a
        # mixed-DPI query glitch) fall back to the DWM physical bounds.
        r = wt.RECT()
        user32.GetWindowRect(hwnd, ctypes.byref(r))
        rect = (r.left, r.top, r.right, r.bottom)
        if rect[2] - rect[0] <= 0:
            r2 = wt.RECT()
            dwmapi.DwmGetWindowAttribute(hwnd, 9, ctypes.byref(r2), ctypes.sizeof(r2))
            rect = (r2.left, r2.top, r2.right, r2.bottom)
        if rect[0] == left:
            target = (hwnd, rect)
    return True

user32.EnumWindows(EnumWindowsProc(on_w), 0)
if not target:
    print("no overlay with left =", left)
    sys.exit(1)
hwnd, rect = target
cx = (rect[0] + rect[2]) // 2
cy = (rect[1] + rect[3]) // 2
print("target", hex(hwnd), rect, "center", (cx, cy))

def alpha():
    a = wt.DWORD(); c = wt.COLORREF(); f = wt.DWORD()
    ok = user32.GetLayeredWindowAttributes(hwnd, ctypes.byref(c), ctypes.byref(a), ctypes.byref(f))
    return (a.value, f.value) if ok else None

print("alpha idle:", alpha())
user32.SetCursorPos(-2600, 400)
time.sleep(0.6)
print("alpha away:", alpha())
user32.SetCursorPos(cx, cy)
time.sleep(0.5)
print("alpha hover:", alpha())
time.sleep(1.2)
user32.SetCursorPos(-2600, 400)
time.sleep(0.8)
print("alpha after leave:", alpha())
