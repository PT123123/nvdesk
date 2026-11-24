# interaction_test.py — drive the nvdesk widget overlays with synthetic input.
# The probe process is DPI-aware, and the overlay rects it reads are in the
# same physical space, so SetCursorPos at a rect center lands on the overlay.
#
# usage: python tools\interaction_test.py drag|rclick|dblclick|hover <x> <y> [dx dy]
import ctypes
import ctypes.wintypes as wt
import sys
import time

user32 = ctypes.windll.user32
user32.SetProcessDPIAware()
user32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(wt.RECT)]
dwmapi = ctypes.windll.dwmapi

RECT = wt.RECT
user32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(RECT)]
EnumWindowsProc = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)

def physical_rect(hwnd):
    # Hit-testing follows the USER32 rect (with argtypes set this returns the
    # same physical space our synthetic input uses). DWM bounds are the
    # fallback for the transient zeroed-rect read on mixed-DPI boxes.
    r = RECT()
    user32.GetWindowRect(hwnd, r)
    if r.right - r.left <= 0:
        dwmapi.DwmGetWindowAttribute(hwnd, 9, ctypes.byref(r), ctypes.sizeof(r))
    return (r.left, r.top, r.right, r.bottom)

def find_overlays():
    found = []
    def on_window(hwnd, lparam):
        buf = ctypes.create_unicode_buffer(128)
        user32.GetClassNameW(hwnd, buf, 128)
        if buf.value == "nvdesk_widget_input":
            found.append((hwnd, physical_rect(hwnd)))
        return True
    user32.EnumWindows(EnumWindowsProc(on_window), 0)
    return found

def move_to(x, y, steps=12):
    # absolute SetCursorPos steps: deterministic, no pointer acceleration
    cx = wt.POINT()
    user32.GetCursorPos(ctypes.byref(cx))
    for i in range(1, steps + 1):
        nx = cx.x + (x - cx.x) * i // steps
        ny = cx.y + (y - cx.y) * i // steps
        user32.SetCursorPos(nx, ny)
        time.sleep(0.016)
    user32.SetCursorPos(x, y)

MOUSEEVENTF_LEFTDOWN = 0x0002
MOUSEEVENTF_LEFTUP = 0x0004
MOUSEEVENTF_RIGHTDOWN = 0x0008
MOUSEEVENTF_RIGHTUP = 0x0010

def send_mouse(flags):
    # mouse_event: flags-only clicks at the current cursor position — no INPUT
    # struct packing needed, and we position the cursor with SetCursorPos.
    user32.mouse_event(flags, 0, 0, 0, 0)

cmd = sys.argv[1]
x, y = int(sys.argv[2]), int(sys.argv[3])
overlays = find_overlays()
print("overlays:", [(hex(h), r) for h, r in overlays])
target = None
for hwnd, r in overlays:
    if r[0] <= x <= r[2] and r[1] <= y <= r[3]:
        target = (hwnd, r)
        break
if not target:
    print(f"no overlay at ({x},{y})")
    sys.exit(1)
print("target:", hex(target[0]), target[1])

if cmd == "drag":
    dx, dy = int(sys.argv[4]), int(sys.argv[5])
    move_to(x, y)
    time.sleep(0.1)
    send_mouse(MOUSEEVENTF_LEFTDOWN)
    time.sleep(0.1)
    for i in range(1, 13):
        user32.SetCursorPos(x + dx * i // 12, y + dy * i // 12)
        time.sleep(0.016)
    time.sleep(0.1)
    send_mouse(MOUSEEVENTF_LEFTUP)
    time.sleep(0.4)
    moved = [r for h, r in find_overlays() if h == target[0]]
    print("overlay rect after drag:", moved)
elif cmd == "rclick":
    move_to(x, y)
    time.sleep(0.15)
    send_mouse(MOUSEEVENTF_RIGHTDOWN)
    time.sleep(0.06)
    send_mouse(MOUSEEVENTF_RIGHTUP)
    print("right-click sent")
elif cmd == "dblclick":
    move_to(x, y)
    time.sleep(0.15)
    send_mouse(MOUSEEVENTF_LEFTDOWN); send_mouse(MOUSEEVENTF_LEFTUP)
    time.sleep(0.03)
    send_mouse(MOUSEEVENTF_LEFTDOWN); send_mouse(MOUSEEVENTF_LEFTUP)
    print("double-click sent")
elif cmd == "hover":
    move_to(x, y)
    time.sleep(0.3)
    print("hovered")
