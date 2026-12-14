//! Which executable may register itself to start with Windows.
//!
//! The Electron build registered whatever was running, which unpackaged was the bare
//! `electron.exe`: Windows then started Electron with no app. Here only an installed copy of the
//! app registers itself; a build run from a Cargo output folder does not.

use std::path::{Component, Path};

/// Shown when the switch is used from a development build.
pub const NOT_INSTALLED: &str = "Instale o Smart Home Tray para iniciar com o Windows";

/// False for an executable inside a Cargo output folder (`…/target/release/…`,
/// `…/<name>-targets/debug/…`), true anywhere else.
pub fn is_installed_location(executable: &Path) -> bool {
    let names: Vec<String> = executable
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    let profile = |name: &String| name == "release" || name == "debug";
    let cargo_output = |name: &String| name == "target" || name.ends_with("-target") || name.ends_with("-targets");
    !names.windows(2).any(|pair| cargo_output(&pair[0]) && profile(&pair[1]))
        && !names
            .iter()
            .zip(names.iter().skip(2))
            .any(|(output, profile_dir)| cargo_output(output) && profile(profile_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installed_copy_may_register() {
        for path in [
            "C:/Users/someone/AppData/Local/Smart Home Tray/smart-home-tray.exe",
            "C:/Program Files/Smart Home Tray/smart-home-tray.exe",
            "D:/apps/release/smart-home-tray.exe",
            "D:/target/smart-home-tray.exe",
        ] {
            assert!(is_installed_location(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn a_build_in_a_cargo_output_folder_may_not() {
        for path in [
            "F:/github/smart-home/src-tauri/target/release/smart-home-tray.exe",
            "F:/github/smart-home/src-tauri/target/debug/smart-home-tray.exe",
            "D:/codex-targets/release/smart-home-tray.exe",
            "D:/Codex-Targets/Release/smart-home-tray.exe",
            "/home/dev/app/target/x86_64-pc-windows-msvc/release/smart-home-tray.exe",
            "/home/dev/app/target/release/deps/smart-home-tray.exe",
        ] {
            assert!(!is_installed_location(Path::new(path)), "{path}");
        }
    }
}
