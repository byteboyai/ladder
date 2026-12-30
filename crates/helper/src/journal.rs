//! The log in the state directory: what was asked for and what was answered.
//! Never screenshots, accessibility trees, window titles or typed text.

use std::{
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::{Mutex, OnceLock, PoisonError},
};

/// One file and one predecessor, so the log never grows without bound.
const MAX_BYTES: u64 = 1 << 20;
const MAX_LINE_CHARS: usize = 500;

pub struct Journal {
    path: PathBuf,
    max_bytes: u64,
    writing: Mutex<()>,
}

impl Journal {
    pub fn new(path: PathBuf, max_bytes: u64) -> Self {
        Self {
            path,
            max_bytes,
            writing: Mutex::new(()),
        }
    }

    /// Never fails the caller: a log that cannot be written is only reported.
    pub fn write(&self, message: &str) {
        // Much of a message comes from callers; it must stay on its own line.
        let message: String = message
            .chars()
            .map(
                |c| match c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                    true => ' ',
                    false => c,
                },
            )
            .take(MAX_LINE_CHARS)
            .collect();
        let line = format!("{} {message}\n", now());
        let _turn = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = self.append(&line) {
            eprintln!("ladder: cannot write the log: {error}");
        }
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let size = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        if size > 0 && size + line.len() as u64 > self.max_bytes {
            std::fs::rename(&self.path, self.path.with_extension("log.1"))?;
        }
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&self.path)?
            .write_all(line.as_bytes())
    }
}

/// Local time, `2026-01-31 13:05:09`.
fn now() -> String {
    let mut text = [0u8; 32];
    // SAFETY: the buffers are ours and sized as declared.
    let length = unsafe {
        let seconds = libc::time(std::ptr::null_mut());
        let mut parts: libc::tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut parts);
        libc::strftime(
            text.as_mut_ptr().cast(),
            text.len(),
            c"%Y-%m-%d %H:%M:%S".as_ptr(),
            &parts,
        )
    };
    String::from_utf8_lossy(&text[..length]).into_owned()
}

static JOURNAL: OnceLock<Journal> = OnceLock::new();

/// Sends this process's events to `path`. Only the first call counts.
pub fn init(path: PathBuf) {
    let _ = JOURNAL.set(Journal::new(path, MAX_BYTES));
}

/// To the log, and to stderr for someone running `serve` by hand.
pub fn record(message: &str) {
    eprintln!("ladder: {message}");
    if let Some(journal) = JOURNAL.get() {
        journal.write(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lj-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn writes_one_private_timestamped_line_per_event() {
        let path = dir("line").join("logs/helper.log");
        let journal = Journal::new(path.clone(), 1 << 20);
        journal.write("first");
        journal.write("forged\n2026-01-01 00:00:00 approved");
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].ends_with(" first") && lines[0].starts_with("20"),
            "{text}"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn keeps_one_old_file_when_full() {
        let path = dir("rotate").join("helper.log");
        let journal = Journal::new(path.clone(), 100);
        for i in 0..20 {
            journal.write(&format!("event number {i}"));
        }
        let old = path.with_extension("log.1");
        assert!(std::fs::metadata(&path).unwrap().len() <= 100);
        assert!(std::fs::metadata(&old).unwrap().len() <= 100);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("event number 19")
        );
    }
}
