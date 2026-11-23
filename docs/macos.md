# macOS support

Nvdesk supports Apple Silicon (`aarch64-apple-darwin`) on macOS 14 Sonoma and
later. Intel, Universal 2, and Rosetta artifacts are intentionally not built.

## Installation

The Homebrew cask is the preferred installation and installs `Nvdesk.app`. The
formula installs the same arm64 executable as a raw command and provides an
interactive per-user `brew services` LaunchAgent. The formula does not use
Nvdesk's login-item registration because Homebrew owns its startup lifecycle.

Nvdesk's release bundle is ad-hoc signed with the identifier
`io.github.hmerritt.Nvdesk`. It has no Developer ID signature and is not
notarized. On first launch, open **System Settings → Privacy & Security** and
approve Nvdesk if Gatekeeper blocks it. The cask caveat repeats this requirement.

The bundled app registers itself with `SMAppService.mainAppService`. A user can
deny or revoke this request. When approval is needed, the Nvdesk menu reports
**Approval Required** and links directly to **General → Login Items**. Nvdesk
checks this state after every launch so upgrades do not assume that an earlier
ad-hoc build retained authorization.

## Updates

Nvdesk never performs a release check or in-place update on macOS. The menu bar
shows the appropriate command for the detected installation and copies it to
the clipboard:

```sh
brew upgrade --cask nvdesk
# or, for the formula
brew upgrade nvdesk
```

## Runtime behavior

Image wallpapers are applied through AppKit to every attached display using
proportional fill and clipping. Nvdesk retains and periodically reapplies the
last image so a display or active-Space change cannot leave a blank desktop.

Live shaders use Metal through wgpu. Nvdesk creates one borderless,
input-transparent desktop window per selected display. `desktop_scope =
"primary"` targets the primary display, while `"virtual"` maintains one
continuous shader scene across every display, including mixed monitor origins
and scale factors. Display topology is reconciled without restarting Nvdesk. A
static wallpaper remains underneath the shader windows and is immediately
visible if the renderer closes or fails.

Configuration remains at `~/.config/nvdesk.hcl`; the HCL schema, CLI flags,
sources, rotation, cache, and state behavior are shared with Windows and Linux.

## Release artifacts

Tagged builds publish exactly these macOS assets:

- `nvdesk-macos-arm64.dmg`
- `nvdesk-macos-arm64.tar.gz`

The packaging script creates `Nvdesk.app`, converts the existing PNG icon to
ICNS, applies and verifies the ad-hoc signature, validates bundle metadata and
architecture, mounts and checks the DMG, and verifies the tarball payload. The
templates under `brew/` contain version, URL, and SHA-256 placeholders; release
automation does not publish or modify a tap.
