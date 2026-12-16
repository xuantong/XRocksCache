use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{Duration, Local, NaiveDate};
use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;

pub const MAX_LOG_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const LOG_BACKUPS: usize = 3;

#[derive(Debug, Clone)]
pub struct LogConfig {
    pub dir: String,
    pub level: String,
    pub format: String,
    pub retention_days: i32,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            dir: "stdout".to_string(),
            level: "info".to_string(),
            format: "text".to_string(),
            retention_days: 15,
        }
    }
}

pub fn parse_level(level: &str) -> Level {
    match level.trim().to_ascii_lowercase().as_str() {
        "debug" => Level::DEBUG,
        "warn" | "warning" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    }
}

/// Initializes the global tracing subscriber according to `LogConfig`.
/// Returns an optional handle to the daily rotating file writer so callers can flush/close it cleanly.
pub fn init(cfg: &LogConfig) -> io::Result<Option<SharedRotateWriter>> {
    let level = parse_level(&cfg.level);
    let is_json = cfg.format.trim().eq_ignore_ascii_case("json");
    let dir_trimmed = cfg.dir.trim().to_ascii_lowercase();

    match dir_trimmed.as_str() {
        "" | "stdout" => {
            if is_json {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .json()
                    .with_writer(io::stdout)
                    .try_init();
            } else {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .with_ansi(false)
                    .with_writer(io::stdout)
                    .try_init();
            }
            Ok(None)
        }
        "stderr" => {
            if is_json {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .json()
                    .with_writer(io::stderr)
                    .try_init();
            } else {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .with_ansi(false)
                    .with_writer(io::stderr)
                    .try_init();
            }
            Ok(None)
        }
        _ => {
            let writer = SharedRotateWriter::new(&cfg.dir, cfg.retention_days)?;
            let make_writer = writer.clone();
            if is_json {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .json()
                    .with_writer(make_writer)
                    .try_init();
            } else {
                let _ = tracing_subscriber::fmt()
                    .with_max_level(level)
                    .with_ansi(false)
                    .with_writer(make_writer)
                    .try_init();
            }
            Ok(Some(writer))
        }
    }
}

#[derive(Clone)]
pub struct SharedRotateWriter {
    inner: Arc<Mutex<DailyRotateWriter>>,
}

impl SharedRotateWriter {
    pub fn new<P: AsRef<Path>>(dir: P, retention_days: i32) -> io::Result<Self> {
        let writer = DailyRotateWriter::new(dir, retention_days)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(writer)),
        })
    }

    pub fn close(&self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.close()
    }
}

impl Write for SharedRotateWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.flush()
    }
}

impl<'a> MakeWriter<'a> for SharedRotateWriter {
    type Writer = SharedRotateWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

pub struct DailyRotateWriter {
    dir: PathBuf,
    retention_days: i32,
    current_date: String,
    file: Option<File>,
    size: u64,
}

impl DailyRotateWriter {
    pub fn new<P: AsRef<Path>>(dir: P, retention_days: i32) -> io::Result<Self> {
        let dir_path = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir_path)?;
        let mut writer = Self {
            dir: dir_path,
            retention_days,
            current_date: String::new(),
            file: None,
            size: 0,
        };
        writer.rotate_if_needed(Local::now().date_naive())?;
        Ok(writer)
    }

    pub fn close(&mut self) -> io::Result<()> {
        if let Some(mut f) = self.file.take() {
            f.flush()?;
        }
        Ok(())
    }

    fn rotate_if_needed(&mut self, today: NaiveDate) -> io::Result<()> {
        let date = today.format("%Y-%m-%d").to_string();
        if self.file.is_some() && self.current_date == date {
            return Ok(());
        }
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
        }
        let path = self.dir.join(format!("xrockscache-{}.log", date));
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        self.file = Some(file);
        self.size = size;
        self.current_date = date;
        self.cleanup_old(today)
    }

    fn rotate_size(&mut self) -> io::Result<()> {
        if let Some(mut f) = self.file.take() {
            f.flush()?;
        }
        let base = format!("xrockscache-{}", self.current_date);
        let oldest = self.dir.join(format!("{}.{}.log", base, LOG_BACKUPS));
        remove_if_exists(&oldest)?;
        for i in (1..LOG_BACKUPS).rev() {
            let src = self.dir.join(format!("{}.{}.log", base, i));
            let dst = self.dir.join(format!("{}.{}.log", base, i + 1));
            if src.exists() {
                remove_if_exists(&dst)?;
                fs::rename(&src, &dst)?;
            }
        }
        let active = self.dir.join(format!("{}.log", base));
        let first_backup = self.dir.join(format!("{}.1.log", base));
        if active.exists() {
            remove_if_exists(&first_backup)?;
            fs::rename(&active, &first_backup)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&active)?;
        self.file = Some(file);
        self.size = 0;
        Ok(())
    }

    fn cleanup_old(&self, today: NaiveDate) -> io::Result<()> {
        if self.retention_days <= 0 {
            return Ok(());
        }
        let cutoff = today - Duration::days(self.retention_days as i64);
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str() {
                if let Some(date) = parse_log_date(name) {
                    if date < cutoff {
                        let path = entry.path();
                        if let Err(err) = fs::remove_file(&path) {
                            if err.kind() != io::ErrorKind::NotFound {
                                return Err(err);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl Write for DailyRotateWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let today = Local::now().date_naive();
        self.rotate_if_needed(today)?;
        let len = buf.len() as u64;
        if len > MAX_LOG_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log record exceeds size limit",
            ));
        }
        if self.size + len > MAX_LOG_FILE_BYTES {
            self.rotate_size()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "log file closed"))?;
        let n = file.write(buf)?;
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        Ok(())
    }
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn parse_log_date(name: &str) -> Option<NaiveDate> {
    let rest = name.strip_prefix("xrockscache-")?.strip_suffix(".log")?;
    let date_part = if rest.len() > 10 {
        if rest.as_bytes()[10] != b'.' {
            return None;
        }
        let backup: usize = rest[11..].parse().ok()?;
        if backup < 1 || backup > LOG_BACKUPS {
            return None;
        }
        &rest[..10]
    } else {
        rest
    };
    NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_daily_rollover_cleanup_skips_dirs_and_remove_if_exists_err() {
        let dir = tempfile::tempdir().unwrap();
        // Create a subdirectory inside log dir so cleanup_old hits the is_dir() continue branch.
        let subdir = dir.path().join("xrockscache-2000-01-01.log");
        fs::create_dir(&subdir).unwrap();
        // remove_if_exists on a directory returns an error (not NotFound).
        assert!(remove_if_exists(&subdir).is_err());

        let mut writer = DailyRotateWriter::new(dir.path(), 2).unwrap();
        writer.write_all(b"day1\n").unwrap();
        // Simulate rotating to the next calendar day.
        let tomorrow = Local::now().date_naive() + Duration::days(1);
        writer.rotate_if_needed(tomorrow).unwrap();
        assert_eq!(writer.current_date, tomorrow.format("%Y-%m-%d").to_string());
        let tomorrow_file = dir
            .path()
            .join(format!("xrockscache-{}.log", tomorrow.format("%Y-%m-%d")));
        assert!(tomorrow_file.exists());
        // Writing again rotates cleanly back to Local::now() date.
        writer.write_all(b"day2\n").unwrap();
        writer.close().unwrap();
    }
}
