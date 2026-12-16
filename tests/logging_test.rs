#![cfg(feature = "rocksdb-store")]

use std::fs::{self, File};
use std::io::Write;

use chrono::Local;
use tempfile::tempdir;
use xrockscache::logging::{DailyRotateWriter, MAX_LOG_FILE_BYTES};

#[test]
fn test_file_logger_size_rotation() {
    let dir = tempdir().unwrap();
    let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
    let active_path = dir.path().join(format!("xrockscache-{}.log", today));

    let f = File::create(&active_path).unwrap();
    f.set_len(MAX_LOG_FILE_BYTES).unwrap();
    drop(f);

    let mut writer = DailyRotateWriter::new(dir.path(), 2).unwrap();
    writer.write_all(b"rotated\n").unwrap();
    writer.close().unwrap();

    let backup_path = dir.path().join(format!("xrockscache-{}.1.log", today));
    assert_eq!(
        fs::metadata(&backup_path).unwrap().len(),
        MAX_LOG_FILE_BYTES
    );
    let content = fs::read_to_string(&active_path).unwrap();
    assert!(content.contains("rotated"));
}

#[test]
fn test_file_logger_cleans_old_files() {
    let dir = tempdir().unwrap();
    let old_path = dir.path().join("xrockscache-2000-01-01.log");
    fs::write(&old_path, b"old\n").unwrap();

    let mut writer = DailyRotateWriter::new(dir.path(), 1).unwrap();
    writer.write_all(b"new\n").unwrap();
    writer.close().unwrap();

    assert!(!old_path.exists());
}

#[test]
fn test_file_logger_multiple_rotations_with_existing_backups() {
    let dir = tempdir().unwrap();
    let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
    let active_path = dir.path().join(format!("xrockscache-{}.log", today));
    let backup1 = dir.path().join(format!("xrockscache-{}.1.log", today));
    let backup2 = dir.path().join(format!("xrockscache-{}.2.log", today));
    let backup3 = dir.path().join(format!("xrockscache-{}.3.log", today));

    // Pre-populate all backup slots so rotation must overwrite existing destination files
    // cleanly (especially important on Windows where fs::rename fails if dst exists).
    fs::write(&backup1, b"old-backup-1").unwrap();
    fs::write(&backup2, b"old-backup-2").unwrap();
    fs::write(&backup3, b"old-backup-3").unwrap();

    let f = File::create(&active_path).unwrap();
    f.set_len(MAX_LOG_FILE_BYTES).unwrap();
    drop(f);

    let mut writer = DailyRotateWriter::new(dir.path(), 2).unwrap();
    writer.write_all(b"gen-2\n").unwrap();
    writer.close().unwrap();

    assert_eq!(fs::metadata(&backup1).unwrap().len(), MAX_LOG_FILE_BYTES);
    assert_eq!(fs::read_to_string(&backup2).unwrap(), "old-backup-1");
    assert_eq!(fs::read_to_string(&backup3).unwrap(), "old-backup-2");
    assert!(fs::read_to_string(&active_path).unwrap().contains("gen-2"));
}
