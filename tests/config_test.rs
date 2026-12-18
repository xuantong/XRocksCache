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
    assert_eq!(Config::default().databases, 16);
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

    for bad_db in ["0", "-1", "257", "abc"] {
        let path = dir.path().join(format!("bad_db_{}.conf", bad_db));
        fs::write(&path, format!("databases {}\n", bad_db)).unwrap();
        assert!(
            Config::load(&path).is_err(),
            "accepted databases {}",
            bad_db
        );
    }
    for ok_db in [1usize, 16, 256] {
        let path = dir.path().join(format!("ok_db_{}.conf", ok_db));
        fs::write(&path, format!("databases {}\n", ok_db)).unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.databases, ok_db);
    }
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

#[test]
fn test_config_edge_cases_and_all_fields() {
    // Empty path returns default config.
    let def = Config::load("").unwrap();
    assert_eq!(def, Config::default());

    let dir = tempdir().unwrap();
    let full = dir.path().join("full.conf");
    // Include UTF-8 BOM, comments, blank lines, and all keys.
    fs::write(
        &full,
        "\u{feff}# full config\n\
\n\
disk-type cloud_essd\n\
disk-pl PL1\n\
disk-capacity-gib 250\n\
write-rate-mib 64\n\
bind 0.0.0.0\n\
port 7777\n\
dir /tmp/xrc-data\n\
log-dir stderr\n\
log-level warning\n\
log-format text\n\
log-retention-days 0\n\
active-expire-enabled on\n\
active-expire-bucket-seconds 3600\n\
active-expire-interval-seconds 3600\n\
active-expire-cycle-budget-ms 1000\n\
active-expire-max-deletes-per-cycle 500\n\
requirepass my#secret pass\n\
maxclients 2048\n\
workers 8\n\
xrockscache-profile false\n\
http-enabled off\n\
http-bind 127.0.0.1\n\
http-port 9090\n",
    )
    .unwrap();
    let cfg = Config::load(&full).unwrap();
    assert_eq!(cfg.disk_pl, "pl1");
    assert_eq!(cfg.disk_capacity_gib, 250);
    assert_eq!(cfg.write_rate_mib, 64);
    assert_eq!(cfg.bind, "0.0.0.0");
    assert_eq!(cfg.port, 7777);
    assert_eq!(cfg.dir, "/tmp/xrc-data");
    assert_eq!(cfg.log_dir, "stderr");
    assert_eq!(cfg.log_retention_days, 0);
    assert!(cfg.active_expire_enabled);
    assert_eq!(cfg.requirepass, "my#secret pass");
    assert_eq!(cfg.maxclients, 2048);
    assert_eq!(cfg.workers, 8);
    assert!(!cfg.profile);
    assert!(!cfg.http_enabled);
    assert_eq!(cfg.http_port, 9090);

    // `workers auto` resolves dynamically from effective host/cgroup CPU cores.
    let auto_workers = dir.path().join("workers_auto.conf");
    fs::write(&auto_workers, "workers auto\n").unwrap();
    let cfg_auto = Config::load(&auto_workers).unwrap();
    assert!((2..=32).contains(&cfg_auto.workers));

    // `compaction-schedule` defaults to 02:30, supports HH:MM and off/none/disabled.
    assert_eq!(Config::default().compaction_schedule, "02:30");
    for (idx, (raw, expected)) in [
        ("02:30", "02:30"),
        ("00:00", "00:00"),
        ("23:59", "23:59"),
        ("3:05", "03:05"),
        ("off", "off"),
        ("NONE", "off"),
        ("disabled", "off"),
    ]
    .iter()
    .enumerate()
    {
        let p = dir.path().join(format!("sched_ok_{}.conf", idx));
        fs::write(&p, format!("compaction-schedule {}\n", raw)).unwrap();
        let c = Config::load(&p).unwrap();
        assert_eq!(c.compaction_schedule, *expected);
    }
    for (idx, bad_sched) in [
        "compaction-schedule 24:00\n",
        "compaction-schedule 12:60\n",
        "compaction-schedule 2:5\n",
        "compaction-schedule 02:30:00\n",
        "compaction-schedule invalid\n",
    ]
    .iter()
    .enumerate()
    {
        let p = dir.path().join(format!("sched_bad_{}.conf", idx));
        fs::write(&p, bad_sched).unwrap();
        assert!(Config::load(&p).is_err(), "accepted {}", bad_sched);
    }

    // Reject single-token line and invalid numeric/boolean values across all keys.
    for (idx, bad) in [
        "onlykey\n",
        "disk-capacity-gib abc\n",
        "port 0\n",
        "port 65536\n",
        "port abc\n",
        "log-retention-days abc\n",
        "active-expire-bucket-seconds 3601\n",
        "active-expire-bucket-seconds abc\n",
        "active-expire-interval-seconds 3601\n",
        "active-expire-interval-seconds abc\n",
        "active-expire-cycle-budget-ms 1001\n",
        "active-expire-cycle-budget-ms abc\n",
        "active-expire-max-deletes-per-cycle abc\n",
        "maxclients 0\n",
        "maxclients abc\n",
        "workers 0\n",
        "workers abc\n",
        "http-enabled invalid\n",
        "http-port 0\n",
        "http-port 65536\n",
        "http-port abc\n",
    ]
    .iter()
    .enumerate()
    {
        let p = dir.path().join(format!("edge_bad_{}.conf", idx));
        fs::write(&p, bad).unwrap();
        assert!(Config::load(&p).is_err(), "accepted {}", bad);
    }
}
