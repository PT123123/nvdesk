//! nvdesk-bridge: the Rust side of the C++/Rust hybrid (report route B).
//!
//! * [`abi`] — byte-exact mirror of `engine/src/nvdesk_abi.h`
//! * [`engine_client`] — named-pipe client + wallpaper-engine.exe lifecycle
//! * [`lyrics`] — SMTC → LRCLIB → per-line feed into the engine
//! * [`icons`] — desktop-icon show/hide via `WM_COMMAND 0x7402`

pub mod abi;

#[cfg(windows)]
pub mod boxbg;
#[cfg(windows)]
pub mod engine_client;
#[cfg(windows)]
pub mod icons;
pub mod input_probe;
#[cfg(windows)]
pub mod lyrics;
#[cfg(windows)]
pub mod organizer;
#[cfg(windows)]
pub mod shell_menu;
