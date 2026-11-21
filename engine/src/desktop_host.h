#pragma once
#include <windows.h>
#include "nvdesk_abi.h"

// Dual-topology desktop mount.
//
// Classic (Win10 .. Win11 23H2): send 0x052C to Progman to force the second
//   top-level WorkerW, then SetParent() our window into the WorkerW that sits
//   *behind* the one holding SHELLDLL_DefView.
// Raised (Win11 24H2+/25H2, WS_EX_NOREDIRECTIONBITMAP on Progman): 0x052C
//   spawns nothing, so Progman itself is the host — SetParent() our window
//   under Progman and place it below SHELLDLL_DefView.
//
// CRITICAL (measured on 25H2 build 26200): the DComp target MUST be created
// with topmost=FALSE. A child target with topmost=TRUE never composes to the
// screen AND poisons GDI screen captures with blank content. With FALSE the
// wallpaper renders under the icon layer and every capture path (GDI,
// PrintWindow, Desktop Duplication) sees it like any other desktop child.
// The target is also created AFTER the mount (see dcomp_tree attach_target).
//
// The return value of 0x052C is NEVER treated as success; the mount is
// verified by checking GetAncestor() afterwards (per the research report).
class DesktopHost {
public:
    // Resolve the topology EARLY (idempotent; the mount re-resolves).
    bool preflight() { return resolve_host(); }
    // idempotent: safe to call again after explorer restarts / display changes
    bool mount(HWND window);
    void unmount(HWND window);
    NvTopology topology() const { return topology_; }
    HWND host() const { return host_; }
    // TRUE on the raised desktop (24H2+/25H2): the DComp target must be
    // created with topmost=TRUE (attach time), see desktop_host.cpp.
    bool wants_topmost_target() const { return topmost_target_; }
    bool is_attached(HWND window) const;

private:
    bool resolve_host();
    NvTopology topology_ = NV_TOPOLOGY_NONE;
    HWND host_ = nullptr;
    bool topmost_target_ = false;
    bool raised_mounted_ = false;
};
