#![cfg(feature = "rocksdb-store")]

use std::fs;
use tempfile::tempdir;
use xrockscache::config::Config;

#[test]
fn test_load_logging_and_http_options() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("xrockscache.conf");
    fs::write(
        &path,
        "log-dir logs\n\
log-level debug\n\
log-format json\n\
log-retention-days 7\n\
active-expire-enabled no\n\
active-expire-bucket-seconds 60\n\
active-expire-interval-seconds 15\n\
active-expire-cycle-budget-ms 20\n\
active-expire-max-deletes-per-cycle 2000\n\
http-enabled yes\n\
http-bind 0.0.0.0\n\
http-port 8081\n",
    )
    .unwrap();

    let cfg = Config::load(&path).unwrap();
    assert_eq!(cfg.log_dir, "logs");
    assert_eq!(cfg.log_level, "debug");
    assert_eq!(cfg.log_format, "json");
    assert_eq!(cfg.log_retention_days, 7);
    assert!(!cfg.active_expire_enabled);
    assert_eq!(cfg.active_expire_bucket_seconds, 60);
    assert_eq!(cfg.active_expire_interval_seconds, 15);
    assert_eq!(cfg.active_expire_cycle_budget_ms, 20);
    assert_eq!(cfg.active_expire_max_deletes_per_cycle, 2000);
    assert!(cfg.http_enabled);
    assert_eq!(cfg.http_bind, "0.0.0.0");
    assert_eq!(cfg.http_port, 8081);
}

#[test]
fn test_write_rate_config() {
    assert_eq!(Config::default().write_rate_mib, 35);
    let dir = tempdir().unwrap();
    for bad in ["0", "-1", "1025", "bad"] {
        let path = dir.path().join(format!("bad_{}.conf", bad));
        fs::write(&path, format!("write-rate-mib {}\n", bad)).unwrap();
        assert!(Config::load(&path).is_err(), "accepted {}", bad);
    }
    let ok_path = dir.path().join("ok.conf");
    fs::write(&ok_path, "write-rate-mib 20\n").unwrap();
    let cfg = Config::load(&ok_path).unwrap();
    assert_eq!(cfg.write_rate_mib, 20);
}

#[test]
fn test_essd_pl1_baseline() {
    let cfg = Config::default();
    assert_eq!(cfg.disk_type, "cloud_essd");
    assert_eq!(cfg.disk_pl, "pl1");
    assert_eq!(cfg.disk_capacity_gib, 100);

    let dir = tempdir().unwrap();
    for (idx, line) in [
        "disk-pl pl0\n",
        "disk-type cloud_ssd\n",
        "disk-capacity-gib 19\n",
    ]
    .iter()
    .enumerate()
    {
        let path = dir.path().join(format!("essd_{}.conf", idx));
        fs::write(&path, line).unwrap();
        assert!(Config::load(&path).is_err(), "accepted {}", line);
    }
}

#[test]
fn test_missing_unknown_and_password_hash() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("missing.conf");
    assert!(Config::load(&missing).is_err());

    let typo = dir.path().join("typo.conf");
    fs::write(&typo, "requrepass secret\n").unwrap();
    assert!(Config::load(&typo).is_err());

    let pass = dir.path().join("pass.conf");
    fs::write(&pass, "requirepass secret#suffix\n").unwrap();
    let cfg = Config::load(&pass).unwrap();
    assert_eq!(cfg.requirepass, "secret#suffix");
}

#[test]
fn test_reject_invalid_retention_and_active_expire() {
    let dir = tempdir().unwrap();
    for (idx, content) in [
        "log-retention-days -1\n",
        "active-expire-enabled maybe\n",
        "active-expire-bucket-seconds 0\n",
        "active-expire-interval-seconds 0\n",
        "active-expire-cycle-budget-ms 0\n",
        "active-expire-max-deletes-per-cycle 0\n",
    ]
    .iter()
    .enumerate()
    {
        let path = dir.path().join(format!("inv_{}.conf", idx));
        fs::write(&path, content).unwrap();
        assert!(Config::load(&path).is_err(), "accepted {}", content);
    }
}

#[test]
fn test_validate_log_level_and_format() {
    let dir = tempdir().unwrap();
    for (idx, level) in ["debug", "info", "warn", "warning", "error", "WARN"]
        .iter()
        .enumerate()
    {
        let path = dir.path().join(format!("lvl_ok_{}.conf", idx));
        fs::write(&path, format!("log-level {}\n", level)).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.log_level, level.to_ascii_lowercase());
    }
    for (idx, fmt) in ["text", "json", "JSON"].iter().enumerate() {
        let path = dir.path().join(format!("fmt_ok_{}.conf", idx));
        fs::write(&path, format!("log-format {}\n", fmt)).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.log_format, fmt.to_ascii_lowercase());
    }
    for (idx, bad) in [
        "log-level trace\n",
        "log-level fatal\n",
        "log-level inf\n",
        "log-format yaml\n",
        "log-format plain\n",
    ]
    .iter()
    .enumerate()
    {
        let path = dir.path().join(format!("log_bad_{}.conf", idx));
        fs::write(&path, bad).unwrap();
        assert!(Config::load(&path).is_err(), "accepted {}", bad);
    }
}
