use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallLayout {
    Cask,
    Formula,
    Unmanaged,
}

pub fn detect_install_layout(executable: &Path) -> InstallLayout {
    let normalized = executable.to_string_lossy().replace('\\', "/");
    if normalized.contains(".app/Contents/MacOS/") {
        InstallLayout::Cask
    } else if normalized.contains("/Cellar/nvdesk/") || normalized.contains("/opt/homebrew/opt/nvdesk/")
    {
        InstallLayout::Formula
    } else {
        InstallLayout::Unmanaged
    }
}

pub fn update_instruction(layout: InstallLayout) -> &'static str {
    match layout {
        InstallLayout::Cask => "brew upgrade --cask nvdesk",
        InstallLayout::Formula => "brew upgrade nvdesk",
        InstallLayout::Unmanaged => {
            "Install Nvdesk with Homebrew, then use: brew upgrade --cask nvdesk"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_cask_bundle() {
        assert_eq!(
            detect_install_layout(Path::new("/Applications/Nvdesk.app/Contents/MacOS/nvdesk")),
            InstallLayout::Cask
        );
    }

    #[test]
    fn detects_formula_prefixes() {
        assert_eq!(
            detect_install_layout(Path::new("/opt/homebrew/Cellar/nvdesk/1.2.3/bin/nvdesk")),
            InstallLayout::Formula
        );
        assert_eq!(
            detect_install_layout(Path::new("/opt/homebrew/opt/nvdesk/bin/nvdesk")),
            InstallLayout::Formula
        );
    }

    #[test]
    fn chooses_homebrew_instruction() {
        assert_eq!(
            update_instruction(InstallLayout::Cask),
            "brew upgrade --cask nvdesk"
        );
        assert_eq!(
            update_instruction(InstallLayout::Formula),
            "brew upgrade nvdesk"
        );
    }
}
