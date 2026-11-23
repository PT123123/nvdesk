//! One-time migration from the legacy `aura` paths to `nvdesk`.
//!
//! The project was renamed after users had already saved wallpapers, state and
//! settings under the old names. On first launch after the rename this module
//! moves those files so nothing is lost. It is deliberately best-effort: a
//! migration failure must never stop the daemon from starting — the old data
//! stays in place and can be moved by hand later.

use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Legacy config file (`~/.config/aura.hcl`).
pub fn legacy_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".config").join("aura.hcl"))
}

/// Legacy data directory (`%LOCALAPPDATA%\aura`).
#[cfg(windows)]
pub fn legacy_data_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|root| root.join("aura"))
}

#[cfg(not(windows))]
pub fn legacy_data_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|root| root.join("aura"))
}

/// Current data directory (`%LOCALAPPDATA%\nvdesk`), matching config.rs.
pub fn current_data_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|root| root.join("nvdesk"))
}

/// Migrate the config file. Only acts when the caller is using the default
/// path (an explicit `--config` must never be redirected) and the new file
/// does not exist yet.
///
/// Returns the path the caller should actually use.
pub fn migrate_config(default_new: &Path) -> PathBuf {
    let Some(old) = legacy_config_path() else {
        return default_new.to_path_buf();
    };
    if old == default_new || !old.is_file() || default_new.is_file() {
        return default_new.to_path_buf();
    }

    if let Some(parent) = default_new.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            warn!(%error, "cannot create config directory for migration; keeping legacy config");
            return old;
        }
    }
    match std::fs::rename(&old, default_new) {
        Ok(()) => {
            info!(from = %old.display(), to = %default_new.display(), "migrated legacy config");
            default_new.to_path_buf()
        }
        Err(error) => {
            // Cross-device rename can fail; a copy still preserves the data.
            match std::fs::copy(&old, default_new) {
                Ok(_) => {
                    info!(from = %old.display(), to = %default_new.display(), "copied legacy config");
                    default_new.to_path_buf()
                }
                Err(copy_error) => {
                    warn!(%error, %copy_error, "failed to migrate legacy config; keeping old path");
                    old
                }
            }
        }
    }
}

/// Move legacy data (cache/state/log) into the new directory.
///
/// The `nvdesk` directory often already exists on an upgraded machine (the
/// engine writes its INI, icon layouts and lyrics there), while the old
/// `aura` directory still holds the downloaded wallpaper cache and state.
/// So this is a *merge*, not an all-or-nothing rename:
///
/// - fast path: if the new directory is absent, rename the whole tree;
/// - otherwise: move each entry across, skipping anything that already
///   exists at the destination so newer files are never overwritten.
pub fn migrate_data_dir() {
    let (Some(old), Some(new)) = (legacy_data_dir(), current_data_dir()) else {
        return;
    };
    if !old.is_dir() || old == new {
        return;
    }
    if let Some(parent) = new.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            warn!(%error, "cannot create parent for data migration; keeping legacy directory");
            return;
        }
    }
    if !new.exists() {
        match std::fs::rename(&old, &new) {
            Ok(()) => {
                info!(from = %old.display(), to = %new.display(), "migrated legacy data directory");
            }
            Err(error) => warn!(%error, "failed to migrate legacy data directory; keeping old one"),
        }
        return;
    }

    // Merge mode: new dir already exists (common on real upgrades).
    let moved = merge_dir(&old, &new);
    if moved > 0 {
        info!(from = %old.display(), to = %new.display(), moved, "merged legacy data into nvdesk directory");
    }
}

/// Move every entry from `old` into `new` that does not already exist there.
/// Returns the number of entries moved. Newer files at the destination are
/// never overwritten; their legacy counterparts are left for manual review.
fn merge_dir(old: &Path, new: &Path) -> usize {
    let entries = match std::fs::read_dir(old) {
        Ok(entries) => entries,
        Err(error) => {
            warn!(%error, "cannot list legacy data directory; skipping migration");
            return 0;
        }
    };
    let mut moved = 0usize;
    for entry in entries.flatten() {
        let src = entry.path();
        let dst = new.join(entry.file_name());
        if dst.exists() {
            continue;
        }
        match std::fs::rename(&src, &dst) {
            Ok(()) => moved += 1,
            Err(error) => warn!(%error, path = %src.display(), "failed to migrate legacy data entry"),
        }
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_migration_is_a_noop_when_new_file_exists() {
        let tmp = std::env::temp_dir().join(format!("nvdesk-migration-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let new = tmp.join("nvdesk.hcl");
        std::fs::write(&new, "new").unwrap();
        // No legacy file in this dir, so legacy_config_path() (the real home
        // path) is unrelated — the function must simply keep `new`.
        assert_eq!(migrate_config(&new), new);
        let _ = std::fs::remove_file(&new);
        let _ = std::fs::remove_dir(&tmp);
    }

    #[test]
    fn merge_dir_moves_missing_entries_and_keeps_newer_ones() {
        // Simulate a real upgrade: nvdesk/ already exists with engine.ini,
        // aura/ still holds state.json and a cache/ tree.
        let tmp = std::env::temp_dir().join(format!("nvdesk-merge-test-{}", std::process::id()));
        let old = tmp.join("aura");
        let new = tmp.join("nvdesk");
        std::fs::create_dir_all(old.join("cache")).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("cache").join("wallpaper.jpg"), b"cached").unwrap();
        std::fs::write(old.join("state.json"), b"old-state").unwrap();
        std::fs::write(new.join("engine.ini"), b"new-ini").unwrap();

        assert_eq!(merge_dir(&old, &new), 2);
        assert!(new.join("cache").join("wallpaper.jpg").is_file());
        assert_eq!(std::fs::read(new.join("state.json")).unwrap(), b"old-state");
        // Newer destination file untouched.
        assert_eq!(std::fs::read(new.join("engine.ini")).unwrap(), b"new-ini");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_dir_does_not_overwrite_an_existing_file() {
        let tmp = std::env::temp_dir().join(format!("nvdesk-merge-test2-{}", std::process::id()));
        let old = tmp.join("aura");
        let new = tmp.join("nvdesk");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("state.json"), b"old").unwrap();
        std::fs::write(new.join("state.json"), b"newer").unwrap();

        assert_eq!(merge_dir(&old, &new), 0);
        assert_eq!(std::fs::read(new.join("state.json")).unwrap(), b"newer");
        assert!(old.join("state.json").is_file()); // legacy copy kept

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
