// SPDX-License-Identifier: AGPL-3.0-or-later

//! Desktop app mode persistence and selector.
//!
//! On first launch, the user picks "Run Locally" (personal/local) or
//! "Connect to Server" (thin client to a remote URL). The choice
//! is saved to `mode.json` in the app data directory.

use std::path::PathBuf;

/// How the desktop app should operate.
#[derive(Debug, Clone)]
pub enum AppMode {
    /// First launch — no mode chosen yet. Show the selector.
    FirstLaunch,
    /// Personal mode — run the full embedded backend locally.
    Personal,
    /// Remote mode — thin webview client pointed at a server URL.
    Remote { url: String },
}

/// Path to the mode config file.
fn mode_file() -> PathBuf {
    let data_dir = dirs::data_dir()
        .map(|d| d.join("ai.kyomi.desktop"))
        .unwrap_or_else(|| PathBuf::from("./data"));
    data_dir.join("mode.json")
}

/// Load the saved mode, or return `FirstLaunch` if none exists.
///
/// If `mode.json` doesn't exist but `config.toml` does (existing personal
/// install from before mode selector was added), default to Personal.
pub fn load_mode() -> AppMode {
    let path = mode_file();
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => {
            // Check for existing personal install (has config.toml but no mode.json)
            if let Some(parent) = path.parent()
                && parent.join("config.toml").exists()
            {
                return AppMode::Personal;
            }
            return AppMode::FirstLaunch;
        }
    };

    let json: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return AppMode::FirstLaunch,
    };

    match json.get("mode").and_then(|v| v.as_str()) {
        Some("personal") => AppMode::Personal,
        Some("remote") => {
            let url = json
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("https://app.kyomi.ai")
                .to_string();
            AppMode::Remote { url }
        }
        _ => AppMode::FirstLaunch,
    }
}

/// Save the chosen mode to disk.
pub fn save_mode(mode: &AppMode) {
    let path = mode_file();

    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let json = match mode {
        AppMode::Personal => serde_json::json!({ "mode": "personal" }),
        AppMode::Remote { url } => serde_json::json!({ "mode": "remote", "url": url }),
        AppMode::FirstLaunch => return,
    };

    let _ = std::fs::write(&path, serde_json::to_string_pretty(&json).expect("failed to serialize mode config"));
}

/// Reset mode — writes a "choose" sentinel so next launch shows the selector,
/// even if config.toml exists from a previous personal mode install.
pub fn reset_mode() {
    let path = mode_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, r#"{"mode":"choose"}"#);
}
