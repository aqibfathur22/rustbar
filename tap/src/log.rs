// log.rs — tiny append-only log at %LOCALAPPDATA%\rustbar\tap.log (explorer.exe has no console),
// shared with rustbar.exe (its lines are tagged [rustbar]).
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentThreadId;

const MAX_BYTES: u64 = 512 * 1024;

fn path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("rustbar");
        std::fs::create_dir_all(&dir).ok()?;
        let p = dir.join("tap.log");
        if std::fs::metadata(&p).is_ok_and(|m| m.len() > MAX_BYTES) {
            let _ = std::fs::rename(&p, dir.join("tap.old.log"));
        }
        Some(p)
    })
    .as_ref()
}

pub fn line(msg: impl AsRef<str>) {
    static LOCK: Mutex<()> = Mutex::new(());
    let Some(p) = path() else { return };
    let t = unsafe { GetLocalTime() };
    let tid = unsafe { GetCurrentThreadId() };
    // One write per line: rustbar.exe appends to the same file.
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{tid:>7}] {}\n",
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond,
        t.wMilliseconds,
        msg.as_ref()
    );
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = f.write_all(line.as_bytes());
    }
}
