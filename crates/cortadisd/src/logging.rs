//! Structured logs: one JSON object per line in `logs/daemon.log`, rotated
//! by size (`daemon.log.1` .. `daemon.log.N`), so disk use stays under
//! `max_bytes * (files + 1)`.

use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

pub struct RotatingFile {
    path: PathBuf,
    file: File,
    size: u64,
    max_bytes: u64,
    files: u32,
}

impl RotatingFile {
    pub fn open(path: PathBuf, max_bytes: u64, files: u32) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            size,
            max_bytes,
            files,
        })
    }

    pub fn write_line(&mut self, line: &[u8]) -> std::io::Result<()> {
        let len = line.len() as u64 + 1;
        if self.size > 0 && self.size + len > self.max_bytes {
            self.rotate()?;
        }
        self.file.write_all(line)?;
        self.file.write_all(b"\n")?;
        self.size += len;
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        if self.files == 0 {
            self.file.set_len(0)?;
        } else {
            let _ = fs::remove_file(numbered(&self.path, self.files));
            for n in (1..self.files).rev() {
                let _ = fs::rename(numbered(&self.path, n), numbered(&self.path, n + 1));
            }
            fs::rename(&self.path, numbered(&self.path, 1))?;
            self.file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
        }
        self.size = 0;
        Ok(())
    }
}

pub fn numbered(path: &Path, n: u32) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

struct Logger {
    level: LevelFilter,
    out: Mutex<RotatingFile>,
    stderr: bool,
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        m.level() <= self.level
    }

    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let line = serde_json::json!({
            "ts": rfc3339(SystemTime::now()),
            "level": level_name(r.level()),
            "target": r.target(),
            "msg": r.args().to_string(),
        })
        .to_string();
        if let Ok(mut f) = self.out.lock() {
            let _ = f.write_line(line.as_bytes());
        }
        if self.stderr {
            eprintln!("{line}");
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.out.lock() {
            let _ = f.file.flush();
        }
    }
}

fn level_name(l: Level) -> &'static str {
    match l {
        Level::Error => "error",
        Level::Warn => "warn",
        Level::Info => "info",
        Level::Debug => "debug",
        Level::Trace => "trace",
    }
}

pub fn init(log_file: &Path, level: &str, max_bytes: u64, files: u32) -> Result<(), String> {
    let level: LevelFilter = level
        .parse()
        .map_err(|_| format!("bad log level {level:?}"))?;
    let dir = log_file.parent().unwrap_or(log_file);
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let out = RotatingFile::open(log_file.to_path_buf(), max_bytes, files)
        .map_err(|e| format!("{}: {e}", log_file.display()))?;
    let logger = Logger {
        level,
        out: Mutex::new(out),
        stderr: std::io::stderr().is_terminal(),
    };
    log::set_boxed_logger(Box::new(logger)).map_err(|e| e.to_string())?;
    log::set_max_level(level);
    Ok(())
}

/// UTC timestamp like 2026-12-28T16:00:00.123Z.
pub fn rfc3339(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamp() {
        let t = UNIX_EPOCH + Duration::from_millis(1_798_473_600_123);
        assert_eq!(rfc3339(t), "2026-12-28T16:00:00.123Z");
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn rotation_caps_size() {
        let dir = std::env::temp_dir().join(format!("cortadis-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.log");
        let mut f = RotatingFile::open(path.clone(), 100, 2).unwrap();
        for _ in 0..50 {
            f.write_line(&[b'x'; 30]).unwrap();
        }
        assert!(fs::metadata(&path).unwrap().len() <= 100);
        assert!(numbered(&path, 1).exists());
        assert!(numbered(&path, 2).exists());
        assert!(!numbered(&path, 3).exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
