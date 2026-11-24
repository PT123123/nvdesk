# -*- coding: utf-8 -*-
"""Probe 2: enumerate all adapters, print descriptions, try QVMI on each."""
import ctypes
from ctypes import c_void_p, c_uint32, c_uint64, c_int32, c_uint16, c_wchar, c_size_t, POINTER, byref, cast

class GUID(ctypes.Structure):
    _fields_ = [("d1", c_uint32), ("d2", c_uint16), ("d3", ctypes.c_uint16),
                ("d4", ctypes.c_uint8 * 8)]

IID_IDXGIFACTORY1 = GUID(0x770AAE78, 0xF26F, 0x4DBA,
                         (0xA8, 0x29, 0x25, 0x3C, 0x83, 0xD1, 0xB3, 0x87))
IID_IDXGIADAPTER3 = GUID(0x645967A4, 0x1392, 0x4310,
                         (0xA7, 0x98, 0x80, 0x53, 0xCE, 0x3E, 0x93, 0xFD))

dxgi = ctypes.WinDLL("dxgi.dll")
factory = c_void_p()
rc = dxgi.CreateDXGIFactory1(byref(IID_IDXGIFACTORY1), byref(factory))
assert rc == 0, hex(rc)
obj = factory.value
vtbl = cast(c_void_p(obj), POINTER(c_void_p)).contents.value

def vslot(table, k):
    return ctypes.cast(c_void_p(table + k * 8), POINTER(c_void_p)).contents.value

def vtable_of(ptr):
    return cast(ptr, POINTER(c_void_p)).contents.value

QIFN = ctypes.WINFUNCTYPE(c_int32, c_void_p, POINTER(GUID), POINTER(c_void_p))
ENUM1 = ctypes.WINFUNCTYPE(c_int32, c_void_p, c_uint32, POINTER(c_void_p))
enum1_fn = ENUM1(vslot(vtbl, 12))
qi_factory = QIFN(vslot(vtbl, 0))

# DXGI_ADAPTER_DESC1
class DXGI_ADAPTER_DESC1(ctypes.Structure):
    _fields_ = [("Description", c_wchar * 128), ("VendorId", c_uint32),
                ("DeviceId", c_uint32), ("SubSysId", c_uint32), ("Revision", c_uint32),
                ("DedicatedVideoMemory", c_size_t), ("DedicatedSystemMemory", c_size_t),
                ("SharedSystemMemory", c_size_t), ("AdapterLuid", c_uint64),
                ("Flags", c_uint32)]

GETDESC1 = ctypes.WINFUNCTYPE(c_int32, c_void_p, POINTER(DXGI_ADAPTER_DESC1))
INFO = c_uint64 * 4
PROBE = ctypes.WINFUNCTYPE(c_int32, c_void_p, c_uint32, POINTER(INFO))
RELEASE = ctypes.WINFUNCTYPE(c_uint32, c_void_p)

i = 0
while True:
    a1 = c_void_p()
    rc = enum1_fn(obj, i, byref(a1))
    if rc != 0 or not a1.value:
        break
    a1_vt = vtable_of(c_void_p(a1.value))
    qi_a1 = QIFN(vslot(a1_vt, 0))
    desc = DXGI_ADAPTER_DESC1()
    getdesc1 = GETDESC1(vslot(a1_vt, 10))  # IDXGIAdapter1::GetDesc1 = slot 10 per header
    rc2 = getdesc1(a1.value, byref(desc))
    name = "".join(desc.Description).rstrip("\x00") if rc2 == 0 else f"<desc rc={rc2:#x}>"
    a3 = c_void_p()
    qi_a1(a1.value, byref(IID_IDXGIADAPTER3), byref(a3))
    line = f"adapter[{i}] luid={desc.AdapterLuid:#x}: {name!r} VendorId={desc.VendorId:#06x} DedicatedVideoMemory={desc.DedicatedVideoMemory/1048576:.0f}MB"
    if a3.value:
        a3_vt = vtable_of(c_void_p(a3.value))
        # QueryVideoMemoryInfo(NodeIndex, SegmentGroup, pInfo) — NodeIndex first!
        qvmi = ctypes.WINFUNCTYPE(c_int32, c_void_p, c_uint32, c_uint32, POINTER(INFO))(vslot(a3_vt, 14))
        for group in (0, 1):
            info = INFO(0, 0, 0, 0)
            rc3 = qvmi(a3.value, 0, group, byref(info))
            line += f" | QVMI(g{group}) rc={rc3 & 0xFFFFFFFF:#x} usage={info[1]/1048576:.1f}MB budget={info[0]/1048576:.1f}MB"
    else:
        line += " | no Adapter3"
    print(line)
    rel = RELEASE(vslot(a1_vt, 2))
    rel(a1.value)
    i += 1
print(f"total adapters: {i}")
