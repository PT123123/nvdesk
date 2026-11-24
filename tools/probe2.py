# probe2.py — DPI-aware screen probe (temp copy of probe_screen.py; lives under
# a different name while the stash holds the original untracked file).
import ctypes
import ctypes.wintypes as wt
import sys

user32 = ctypes.windll.user32
gdi32 = ctypes.windll.gdi32
user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))  # PMv2: physical metrics

SM_XV, SM_YV, SM_CXV, SM_CYV = 76, 77, 78, 79
vx = user32.GetSystemMetrics(SM_XV); vy = user32.GetSystemMetrics(SM_YV)
vw = user32.GetSystemMetrics(SM_CXV); vh = user32.GetSystemMetrics(SM_CYV)
print(f"virtual screen: ({vx},{vy}) {vw}x{vh}")

RECT = wt.RECT
EnumWindowsProc = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
user32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(RECT)]
user32.GetWindowRect.restype = wt.BOOL

found = []
def on_window(hwnd, lparam):
    buf = ctypes.create_unicode_buffer(128)
    user32.GetClassNameW(hwnd, buf, 128)
    if "nvdesk" in buf.value:
        r = RECT()
        user32.GetWindowRect(hwnd, r)
        found.append((buf.value, hwnd, bool(user32.IsWindowVisible(hwnd)),
                      (r.left, r.top, r.right, r.bottom)))
    return True
user32.EnumWindows(EnumWindowsProc(on_window), 0)
for cls, hwnd, vis, r in found:
    print(f"{cls} hwnd=0x{hwnd:X} visible={vis} rect=({r[0]},{r[1]})-({r[2]},{r[3]})")

if len(sys.argv) < 2:
    sys.exit(0)
prefix = sys.argv[1]

SRCCOPY, CAPTUREBLT = 0x00CC0020, 0x40000000
sdc = user32.GetDC(None)
mdc = gdi32.CreateCompatibleDC(sdc)
class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [("biSize", ctypes.c_uint32), ("biWidth", ctypes.c_int32),
                ("biHeight", ctypes.c_int32), ("biPlanes", ctypes.c_uint16),
                ("biBitCount", ctypes.c_uint16), ("biCompression", ctypes.c_uint32),
                ("biSizeImage", ctypes.c_uint32), ("biXPelsPerMeter", ctypes.c_int32),
                ("biYPelsPerMeter", ctypes.c_int32), ("biClrUsed", ctypes.c_uint32),
                ("biClrImportant", ctypes.c_uint32)]
class BITMAPINFO(ctypes.Structure):
    _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", ctypes.c_uint32 * 3)]
bi = BITMAPINFO()
bi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
bi.bmiHeader.biWidth = vw
bi.bmiHeader.biHeight = -vh
bi.bmiHeader.biPlanes = 1
bi.bmiHeader.biBitCount = 32
bi.bmiHeader.biCompression = 0
ptr = ctypes.c_void_p()
hbmp = gdi32.CreateDIBSection(sdc, ctypes.byref(bi), 0, ctypes.byref(ptr), None, 0)
old = gdi32.SelectObject(mdc, hbmp)
if not gdi32.BitBlt(mdc, 0, 0, vw, vh, sdc, vx, vy, SRCCOPY | CAPTUREBLT):
    print("BitBlt failed"); sys.exit(1)
gdi32.SelectObject(mdc, old)
buf = ctypes.create_string_buffer(vw * vh * 4)
ctypes.memmove(buf, ptr, vw * vh * 4)
from PIL import Image
img = Image.frombuffer("RGBA", (vw, vh), buf, "raw", "BGRA", 0, 1).convert("RGB")
img.save(f"{prefix}-full.png")
print(f"saved {prefix}-full.png")
for cls, hwnd, vis, r in found:
    if not vis or not cls.startswith("nvdesk_widget_input"):
        continue
    x0, y0, x1, y1 = r
    m = 40
    cx0, cy0 = max(0, x0 - m - vx), max(0, y0 - m - vy)
    cx1, cy1 = min(vw, x1 + m - vx), min(vh, y1 + m - vy)
    if cx1 <= cx0 or cy1 <= cy0:
        continue
    img.crop((cx0, cy0, cx1, cy1)).save(f"{prefix}-crop-{x0}_{y0}.png")
    print(f"saved {prefix}-crop-{x0}_{y0}.png (rect {x0},{y0})")
gdi32.DeleteObject(hbmp)
gdi32.DeleteDC(mdc)
user32.ReleaseDC(None, sdc)
