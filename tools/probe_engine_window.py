# probe_engine_window.py — capture the engine band's OWN content via
# PrintWindow(PW_RENDERFULLCONTENT): renders the window's DComp visuals
# regardless of desktop z-order and DPI virtualization.
import ctypes
import ctypes.wintypes as wt
import sys

user32 = ctypes.windll.user32
user32.SetProcessDPIAware()

RECT = wt.RECT
user32.GetWindowRect.argtypes = [wt.HWND, ctypes.POINTER(RECT)]

PW_RENDERFULLCONTENT = 0x00000002
target = None
EnumWindowsProc = ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
def on_window(hwnd, lparam):
    global target
    buf = ctypes.create_unicode_buffer(128)
    user32.GetClassNameW(hwnd, buf, 128)
    if buf.value == "nvdesk_engine_window":
        target = hwnd
    return True
user32.EnumWindows(EnumWindowsProc(on_window), 0)
if not target:
    print("engine window not found")
    sys.exit(1)

r = RECT()
user32.GetWindowRect(target, r)
w, h = r.right - r.left, r.bottom - r.top
print(f"engine window rect=({r.left},{r.top}) {w}x{h}")

hdc_target = user32.GetDC(target)
hdc = gdi = user32.GetWindowDC(target)
# memory DC + DIB
gdi32 = ctypes.windll.gdi32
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
bi.bmiHeader.biWidth = w
bi.bmiHeader.biHeight = -h
bi.bmiHeader.biPlanes = 1
bi.bmiHeader.biBitCount = 32
bi.bmiHeader.biCompression = 0
ptr = ctypes.c_void_p()
hbmp = gdi32.CreateDIBSection(hdc, ctypes.byref(bi), 0, ctypes.byref(ptr), None, 0)
mdc = gdi32.CreateCompatibleDC(hdc)
old = gdi32.SelectObject(mdc, hbmp)
# PrintWindow into the DIB-backed DC
ok = user32.PrintWindow(target, mdc, PW_RENDERFULLCONTENT)
print(f"PrintWindow ok={ok}")
buf = ctypes.create_string_buffer(w * h * 4)
ctypes.memmove(buf, ptr, w * h * 4)
from PIL import Image
img = Image.frombuffer("RGBA", (w, h), buf, "raw", "BGRA", 0, 1).convert("RGB")
img.save(sys.argv[1] if len(sys.argv) > 1 else ".screenshots\\engine-window.png")
print("saved")
gdi32.SelectObject(mdc, old)
gdi32.DeleteObject(hbmp)
gdi32.DeleteDC(mdc)
user32.ReleaseDC(target, hdc)
