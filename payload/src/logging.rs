//! Append-only file logger; the log lives in the trainer directory.
#![allow(dead_code)]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn set_dir(dir: PathBuf) {
    let _ = LOG_DIR.set(dir);
}

pub fn log_line(msg: &str) {
    if let Some(dir) = LOG_DIR.get() {
        let path = dir.join("payload.log");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "[{}] {}", unsafe { crate::win::GetTickCount64() }, msg);
        }
    }
}
