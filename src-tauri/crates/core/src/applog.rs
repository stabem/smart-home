//! A small text log next to the setup file, for support. Callers pass ready-made lines and are
//! responsible for keeping secrets out of them.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const FILE_NAME: &str = "app.log";
/// The log starts over when it grows past this size.
const MAX_BYTES: u64 = 512 * 1024;

/// Appends `line` with a Unix timestamp. Failing to log is never an error for the app.
pub fn append(dir: &Path, line: &str) {
    let _ = fs::create_dir_all(dir);
    let path = dir.join(FILE_NAME);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let _ = fs::remove_file(&path);
    }
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let line = line.replace(['\r', '\n'], " ");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{seconds} {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_single_lines_and_creates_the_folder() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("nested");
        append(&dir, "setup: loaded");
        append(&dir, "two\nlines");
        let text = fs::read_to_string(dir.join("app.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with(" setup: loaded"));
        assert!(lines[1].ends_with(" two lines"));
    }
}
