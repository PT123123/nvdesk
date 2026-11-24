# -*- coding: utf-8 -*-
"""Runtime probe: locate IDXGIAdapter3::QueryVideoMemoryInfo's real vtable slot.

Walks vtable slots 12..20 of the QI'd IDXGIAdapter3 and calls each as
fn(this, segment_group, *mut 4x u64) -> HRESULT, printing rc + values.
Header (SDK 10.0.26100 dxgi1_4.h) predicts slot 14.
"""
import ctypes
from ctypes import c_void_p, c_uint32, c_uint64, c_int32, POINTER, byref, cast

class GUID(ctypes.Structure):
    _fields_ = [("d1", c_uint32), ("d2", ctypes.c_uint16), ("d3", ctypes.c_uint16),
                ("d4", ctypes.c_uint8 * 8)]

IID_IDXGIFACTORY1 = GUID(0x770AAE78, 0xF26F, 0x4DBA,
                         (0xA8, 0x29, 0x25, 0x3C, 0x83, 0xD1, 0xB3, 0x87))
IID_IDXGIADAPTER3 = GUID(0x645967A4, 0x1392, 0x4310,
                         (0xA7, 0x98, 0x80, 0x53, 0xCE, 0x3E, 0x93, 0xFD))

dxgi = ctypes.WinDLL("dxgi.dll")

factory = c_void_p()
rc = dxgi.CreateDXGIFactory1(byref(IID_IDXGIFACTORY1), byref(factory))
print(f"CreateDXGIFactory1 rc={rc:#x} factory={factory.value:#x}" if rc == 0 else f"create failed rc={rc:#x}")
if rc != 0:
    raise SystemExit(1)

obj = factory.value
vtbl = cast(c_void_p(obj), POINTER(c_void_p)).contents.value
print(f"factory vtbl @ {vtbl:#x}")

# QI (slot 0)
QIFN = ctypes.WINFUNCTYPE(c_int32, c_void_p, POINTER(GUID), POINTER(c_void_p))

def vslot(table, k):
    return ctypes.cast(c_void_p(table + k * 8), POINTER(c_void_p)).contents.value

qi_fn = QIFN(vslot(vtbl, 0))
adapter1 = c_void_p()
ENUM1 = ctypes.WINFUNCTYPE(c_int32, c_void_p, c_uint32, POINTER(c_void_p))
enum1_fn = ENUM1(vslot(vtbl, 12))  # IDXGIFactory1::EnumAdapters1
rc = enum1_fn(obj, 0, byref(adapter1))
print(f"EnumAdapters1 rc={rc:#x} adapter1={adapter1.value if adapter1.value else 0:#x}")
if rc != 0 or not adapter1.value:
    raise SystemExit(1)

adapter3 = c_void_p()
a1_vtbl = cast(adapter1, POINTER(c_void_p)).contents.value
qi_fn_a1 = QIFN(vslot(a1_vtbl, 0))  # QI must come from the object's own vtable
rc = qi_fn_a1(adapter1.value, byref(IID_IDXGIADAPTER3), byref(adapter3))
print(f"QI(Adapter3) rc={rc:#x} adapter3={adapter3.value if adapter3.value else 0:#x}")
if rc != 0:
    raise SystemExit(1)

a3 = adapter3.value
if not a3:
    raise SystemExit(1)
a3_vtbl = cast(c_void_p(a3), POINTER(c_void_p)).contents.value
print(f"adapter3 vtbl @ {a3_vtbl:#x}")
for k in range(0, 22):
    print(f"  vtbl[{k}] = {vslot(a3_vtbl, k):#x}")

INFO = c_uint64 * 4
PROBE = ctypes.WINFUNCTYPE(c_int32, c_void_p, c_uint32, POINTER(INFO))

for k in range(12, 21):
    fn = PROBE(vslot(a3_vtbl, k))
    for group in (0, 1):
        info = INFO(0, 0, 0, 0)
        rc = fn(a3, group, byref(info))
        print(f"slot {k} group={group} rc={rc:#x} usage={info[1]} budget={info[0]}")