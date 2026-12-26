//! The bundled Windows App SDK brings WinUI's own strings in some 90
//! languages next to the exe. This app has its texts in its code, so all but
//! the English fallback are removed after they were placed.
//!
//! (The naui build script puts them back only when it runs again, which is
//! why this runs after it.)

use std::path::Path;

fn is_language(name: &str) -> bool {
    let mut parts = name.split('-');
    // e.g. "en-us", "zh-CN", "ca-Es-VALENCIA", "sr-Latn-BA".
    let Some(language) = parts.next() else {
        return false;
    };
    matches!(parts.next(), Some(region) if (2..=4).contains(&region.len()) && region.bytes().all(|b| b.is_ascii_alphabetic()))
        && language.len() == 2
        && language.bytes().all(|b| b.is_ascii_lowercase())
        && parts.next().is_none()
        && name != "en-us"
        && name != "en-En"
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out_dir = std::env::var_os("OUT_DIR").map(std::path::PathBuf::from);
    let Some(out_dir) = out_dir else {
        return;
    };
    // `<profile>\build\definerc-<hash>\out` -> `<profile>`.
    let Some(profile) = out_dir.ancestors().nth(3) else {
        return;
    };
    trim(profile);
}

/// Removes every language folder but the English fallback.
fn trim(profile: &Path) {
    let Ok(entries) = std::fs::read_dir(profile) else {
        return;
    };
    for entry in entries.flatten() {
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_dir && !name.eq_ignore_ascii_case("en-us") && is_language(name) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_language;

    #[test]
    fn languages_only() {
        for name in ["en-us", "zh-CN", "zh-TW", "ca-Es-VALENCIA", "sr-Latn-BA", "nb-NO"] {
            assert!(is_language(name), "{name}");
        }
        for name in [
            "en-us", "build", "deps", "examples", "incremental", "naui-winappsdk", "Microsoft.UI.Xaml",
            "naui-winappsdk-packages", "DefinerC.exe", "en", "nb",
        ] {
            assert!(!is_language(name), "{name}");
        }
    }
}
