//! nvdesk daemon library: the Windows-only sampler and widget modules.
//!
//! The `nvdesk` binary (`src/main.rs`) is a thin async shell around these
//! modules. Keeping them in a library crate lets the criterion benches in
//! `benches/` exercise the real code paths (process snapshots, widget text
//! formatting) instead of copies.

#![cfg(windows)]

pub mod gpu_snapshot;
pub mod nvml_snapshot;
pub mod proc_snapshot;
pub mod video_playlist;
pub mod widget_formatters;
