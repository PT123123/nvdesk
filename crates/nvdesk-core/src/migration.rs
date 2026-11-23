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

/// Move the whole legacy data directory (cache/state/log) to the new name.
/// Called once at startup. If the new directory already exists we leave the
/// old one untouched rather than merging — a half-merged cache is worse than
/// two separate directories.
pub fn migrate_data_dir() {
    let (Some(old), Some(new)) = (legacy_data_dir(), current_data_dir()) else {
        return;
    };
    if !old.is_dir() || new.exists() || old == new {
        return;
    }
    if let Some(parent) = new.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            warn!(%error, "cannot create parent for data migration; keeping legacy directory");
            return;
        }
    }
    match std::fs::rename(&old, &new) {
        Ok(()) => info!(from = %old.display(), to = %new.display(), "migrated legacy data directory"),
        Err(error) => warn!(%error, "failed to migrate legacy data directory; keeping old one"),
    }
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
}
