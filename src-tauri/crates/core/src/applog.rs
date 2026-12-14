//! A small text log next to the setup file, for support. Callers pass ready-made lines and are
//! responsible for keeping secrets out of them.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const FILE_NAME: &str = "app.log";
/// The log starts over when it grows past this size.
const MAX_BYTES: u64 = 512 * 1024;

/// One writer at a time: lines from concurrent tasks must not run into each other.
static WRITER: Mutex<()> = Mutex::new(());

/// Appends `line` with a Unix timestamp. Failing to log is never an error for the app.
pub fn append(dir: &Path, line: &str) {
    let _one_at_a_time = WRITER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = fs::create_dir_all(dir);
    let path = dir.join(FILE_NAME);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let _ = fs::remove_file(&path);
    }
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    // The whole line goes out in one write.
    let text = format!("{seconds} {}\n", line.replace(['\r', '\n'], " "));
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(text.as_bytes());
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

    #[test]
    fn lines_written_from_many_threads_stay_whole() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_path_buf();
        let writers: Vec<_> = (0..8)
            .map(|writer| {
                let dir = dir.clone();
                std::thread::spawn(move || (0..50).for_each(|n| append(&dir, &format!("writer={writer} line={n} end"))))
            })
            .collect();
        writers.into_iter().for_each(|writer| writer.join().unwrap());
        let text = fs::read_to_string(dir.join("app.log")).unwrap();
        assert_eq!(text.lines().count(), 400);
        assert!(text
            .lines()
            .all(|line| line.matches("writer=").count() == 1 && line.ends_with(" end")));
    }
}
