// SPDX-License-Identifier: AGPL-3.0-or-later

//! Files the web app downloads (the PDF export), saved by the desktop app.
//!
//! WKWebView cancels a download when the window has no download handler. This
//! one saves the file to the Downloads folder under a name that is not taken,
//! and tells the person where it went, or that it failed, through a toast in
//! the web app (`kyomi:download-saved` and `kyomi:download-failed`, handled by
//! `ToastProvider`).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tauri::webview::DownloadEvent;
use tauri::{Manager, Webview, Wry};

/// Where each download that is under way is being written, by URL. macOS does
/// not report the path when a download finishes.
#[derive(Default)]
pub struct Downloads(Mutex<HashMap<String, PathBuf>>);

/// `name` inside `folder`, numbered `name (1).pdf`, `name (2).pdf`, ... when a
/// file of that name is already there.
pub fn free_path(folder: &Path, name: &OsStr) -> PathBuf {
    let first = folder.join(name);
    if !first.exists() {
        return first;
    }
    let name = Path::new(name);
    let stem = name.file_stem().unwrap_or(name.as_os_str()).to_string_lossy();
    let extension = name
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let mut number = 1;
    loop {
        let path = folder.join(format!("{stem} ({number}){extension}"));
        if !path.exists() {
            return path;
        }
        number += 1;
    }
}

/// The path to save a download to, given the folder and the path the webview
/// suggests (only its file name is kept).
fn destination_in(folder: Option<PathBuf>, suggested: &Path) -> Result<PathBuf, String> {
    let name = suggested
        .file_name()
        .ok_or_else(|| "Download failed: the file has no name.".to_string())?;
    let folder = folder.ok_or_else(|| {
        "Download failed: this computer has no Downloads folder.".to_string()
    })?;
    Ok(free_path(&folder, name))
}

fn finished_message(path: Option<&Path>, success: bool) -> String {
    match (path, success) {
        (Some(path), true) => format!("Saved to {}", path.display()),
        (Some(path), false) => format!("Download failed: {} was not saved.", path.display()),
        (None, true) => "Saved to your Downloads folder.".to_string(),
        (None, false) => "Download failed.".to_string(),
    }
}

/// The script that shows `message` in the web app.
fn toast_script(ok: bool, message: &str) -> String {
    let event = if ok {
        "kyomi:download-saved"
    } else {
        "kyomi:download-failed"
    };
    // A JSON string is a JavaScript string literal.
    let detail = serde_json::Value::String(message.to_string());
    format!("window.dispatchEvent(new CustomEvent('{event}', {{ detail: {detail} }}));")
}

fn tell(webview: &Webview<Wry>, ok: bool, message: &str) {
    if let Err(error) = webview.eval(toast_script(ok, message)) {
        tracing::error!(%error, message, "could not show the download result");
    }
}

/// The main window's download handler.
pub fn handle(webview: Webview<Wry>, event: DownloadEvent<'_>) -> bool {
    let downloads = webview.state::<Downloads>();
    match event {
        DownloadEvent::Requested { url, destination } => {
            match destination_in(dirs::download_dir(), destination) {
                Ok(path) => {
                    *destination = path.clone();
                    if let Ok(mut underway) = downloads.0.lock() {
                        underway.insert(url.to_string(), path);
                    }
                    true
                }
                Err(message) => {
                    tracing::warn!(%message, "download refused");
                    tell(&webview, false, &message);
                    false
                }
            }
        }
        DownloadEvent::Finished { url, path, success } => {
            let saved = downloads
                .0
                .lock()
                .ok()
                .and_then(|mut underway| underway.remove(url.as_str()))
                .or(path);
            tell(&webview, success, &finished_message(saved.as_deref(), success));
            true
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("kyomi-download-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&path).expect("folder");
            Self(path)
        }

        fn touch(&self, name: &str) {
            std::fs::write(self.0.join(name), b"old").expect("file");
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_free_name_is_kept() {
        let folder = Folder::new("free");
        assert_eq!(
            free_path(&folder.0, OsStr::new("Revenue.pdf")),
            folder.0.join("Revenue.pdf")
        );
    }

    #[test]
    fn a_taken_name_is_numbered_and_nothing_is_overwritten() {
        let folder = Folder::new("taken");
        folder.touch("Q3.v2.pdf");
        assert_eq!(
            free_path(&folder.0, OsStr::new("Q3.v2.pdf")),
            folder.0.join("Q3.v2 (1).pdf")
        );
        folder.touch("Q3.v2 (1).pdf");
        assert_eq!(
            free_path(&folder.0, OsStr::new("Q3.v2.pdf")),
            folder.0.join("Q3.v2 (2).pdf")
        );
    }

    #[test]
    fn a_name_without_an_extension_is_numbered() {
        let folder = Folder::new("bare");
        folder.touch("export");
        assert_eq!(
            free_path(&folder.0, OsStr::new("export")),
            folder.0.join("export (1)")
        );
    }

    #[test]
    fn only_the_suggested_file_name_is_used() {
        let folder = Folder::new("suggested");
        assert_eq!(
            destination_in(Some(folder.0.clone()), Path::new("/elsewhere/Revenue.pdf")),
            Ok(folder.0.join("Revenue.pdf"))
        );
    }

    #[test]
    fn a_download_that_cannot_be_saved_says_why() {
        assert!(destination_in(None, Path::new("a.pdf"))
            .expect_err("no folder")
            .contains("Downloads folder"));
        assert!(destination_in(Some(PathBuf::from("/tmp")), Path::new("/"))
            .expect_err("no name")
            .contains("no name"));
    }

    #[test]
    fn the_result_says_where_the_file_went_or_that_it_failed() {
        let path = Path::new("/Users/a/Downloads/Revenue.pdf");
        assert_eq!(
            finished_message(Some(path), true),
            "Saved to /Users/a/Downloads/Revenue.pdf"
        );
        assert_eq!(
            finished_message(Some(path), false),
            "Download failed: /Users/a/Downloads/Revenue.pdf was not saved."
        );
    }

    #[test]
    fn a_message_cannot_break_out_of_the_script() {
        let script = toast_script(true, "a'); alert(\"x\n");
        let literal = script
            .strip_prefix("window.dispatchEvent(new CustomEvent('kyomi:download-saved', { detail: ")
            .and_then(|rest| rest.strip_suffix(" }));"))
            .expect("script shape");
        let message: String = serde_json::from_str(literal).expect("a string literal");
        assert_eq!(message, "a'); alert(\"x\n");
        assert!(toast_script(false, "no").contains("'kyomi:download-failed'"));
    }
}
