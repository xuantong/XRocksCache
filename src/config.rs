use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("{path}:{line}: {message}")]
    Parse {
        path: String,
        line: usize,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub disk_type: String,
    pub disk_pl: String,
    pub disk_capacity_gib: i64,
    pub write_rate_mib: usize,
    pub bind: String,
    pub port: u16,
    pub http_bind: String,
    pub http_port: u16,
    pub http_enabled: bool,
    pub dir: String,
    pub log_dir: String,
    pub log_level: String,
    pub log_format: String,
    pub log_retention_days: i32,
    pub active_expire_enabled: bool,
    pub active_expire_bucket_seconds: i32,
    pub active_expire_interval_seconds: i32,
    pub active_expire_cycle_budget_ms: i32,
    pub active_expire_max_deletes_per_cycle: i32,
    pub requirepass: String,
    pub databases: usize,
    pub maxclients: usize,
    pub workers: usize,
    pub compaction_schedule: String,
    pub profile: bool,
}

impl Default for Config {
    fn default() -> Self {
        let workers = crate::store::resources::detect_effective_cpus().clamp(2, 32);
        Self {
            disk_type: "cloud_essd".to_string(),
            disk_pl: "pl1".to_string(),
            disk_capacity_gib: 100,
            write_rate_mib: 35,
            bind: "127.0.0.1".to_string(),
            port: 6666,
            http_bind: "127.0.0.1".to_string(),
            http_port: 8080,
            http_enabled: false,
            dir: "data".to_string(),
            log_dir: "stdout".to_string(),
            log_level: "info".to_string(),
            log_format: "text".to_string(),
            log_retention_days: 15,
            active_expire_enabled: false,
            active_expire_bucket_seconds: 30,
            active_expire_interval_seconds: 10,
            active_expire_cycle_budget_ms: 10,
            active_expire_max_deletes_per_cycle: 1000,
            requirepass: String::new(),
            databases: 16,
            maxclients: 1024,
            workers,
            compaction_schedule: "02:30".to_string(),
            profile: true,
        }
    }
}

impl Config {
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let mut cfg = Self::default();
        let path_ref = path.as_ref();
        if path_ref.as_os_str().is_empty() {
            return Ok(cfg);
        }

        let path_str = path_ref.display().to_string();
        let file = File::open(path_ref)?;
        let reader = BufReader::new(file);

        for (idx, line_res) in reader.lines().enumerate() {
            let line_no = idx + 1;
            let raw = line_res?;
            let line = raw.trim_start_matches('\u{feff}').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // Only full-line comments are supported so '#' inside passwords is not truncated.
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 2 {
                return Err(parse_err(&path_str, line_no, "invalid config line"));
            }
            let key = fields[0].to_ascii_lowercase();
            let value = fields[1..].join(" ");

            match key.as_str() {
                "disk-type" => {
                    if value != "cloud_essd" {
                        return Err(parse_err(
                            &path_str,
                            line_no,
                            "only cloud_essd is supported",
                        ));
                    }
                    cfg.disk_type = value;
                }
                "disk-pl" => {
                    if !value.eq_ignore_ascii_case("pl1") {
                        return Err(parse_err(&path_str, line_no, "only ESSD PL1 is supported"));
                    }
                    cfg.disk_pl = value.to_ascii_lowercase();
                }
                "disk-capacity-gib" => {
                    let v: i64 = value.parse().map_err(|_| {
                        parse_err(&path_str, line_no, "disk-capacity-gib must be at least 20")
                    })?;
                    if v < 20 {
                        return Err(parse_err(
                            &path_str,
                            line_no,
                            "disk-capacity-gib must be at least 20",
                        ));
                    }
                    cfg.disk_capacity_gib = v;
                }
                "write-rate-mib" => {
                    let v: i64 = value
                        .parse()
                        .map_err(|_| parse_err(&path_str, line_no, "invalid write-rate-mib"))?;
                    if !(1..=1024).contains(&v) {
                        return Err(parse_err(&path_str, line_no, "invalid write-rate-mib"));
                    }
                    cfg.write_rate_mib = v as usize;
                }
                "bind" => cfg.bind = value,
                "port" => {
                    let v: i32 = value
                        .parse()
                        .map_err(|_| parse_err(&path_str, line_no, "invalid port"))?;
                    if !(1..=65535).contains(&v) {
                        return Err(parse_err(&path_str, line_no, "invalid port"));
                    }
                    cfg.port = v as u16;
                }
                "dir" => cfg.dir = value,
                "log-dir" => cfg.log_dir = value,
                "log-level" => {
                    let v = value.to_ascii_lowercase();
                    match v.as_str() {
                        "debug" | "info" | "warn" | "warning" | "error" => cfg.log_level = v,
                        _ => {
                            return Err(parse_err(
                                &path_str,
                                line_no,
                                "invalid log-level (expected debug, info, warn, warning, or error)",
                            ));
                        }
                    }
                }
                "log-format" => {
                    let v = value.to_ascii_lowercase();
                    match v.as_str() {
                        "text" | "json" => cfg.log_format = v,
                        _ => {
                            return Err(parse_err(
                                &path_str,
                                line_no,
                                "invalid log-format (expected text or json)",
                            ));
                        }
                    }
                }
                "log-retention-days" => {
                    let v: i32 = value
                        .parse()
                        .map_err(|_| parse_err(&path_str, line_no, "invalid log-retention-days"))?;
                    if v < 0 {
                        return Err(parse_err(&path_str, line_no, "invalid log-retention-days"));
                    }
                    cfg.log_retention_days = v;
                }
                "active-expire-enabled" => {
                    cfg.active_expire_enabled = parse_bool(&value).ok_or_else(|| {
                        parse_err(&path_str, line_no, "invalid active-expire-enabled")
                    })?;
                }
                "active-expire-bucket-seconds" => {
                    let v: i32 = value.parse().map_err(|_| {
                        parse_err(&path_str, line_no, "invalid active-expire-bucket-seconds")
                    })?;
                    if !(1..=3600).contains(&v) {
                        return Err(parse_err(
                            &path_str,
                            line_no,
                            "invalid active-expire-bucket-seconds",
                        ));
                    }
                    cfg.active_expire_bucket_seconds = v;
                }
                "active-expire-interval-seconds" => {
                    let v: i32 = value.parse().map_err(|_| {
                        parse_err(&path_str, line_no, "invalid active-expire-interval-seconds")
                    })?;
                    if !(1..=3600).contains(&v) {
                        return Err(parse_err(
                            &path_str,
                            line_no,
                            "invalid active-expire-interval-seconds",
                        ));
                    }
                    cfg.active_expire_interval_seconds = v;
                }
                "active-expire-cycle-budget-ms" => {
                    let v: i32 = value.parse().map_err(|_| {
                        parse_err(&path_str, line_no, "invalid active-expire-cycle-budget-ms")
                    })?;
                    if !(1..=1000).contains(&v) {
                        return Err(parse_err(
                            &path_str,
                            line_no,
                            "invalid active-expire-cycle-budget-ms",
                        ));
                    }
                    cfg.active_expire_cycle_budget_ms = v;
                }
                "active-expire-max-deletes-per-cycle" => {
                    let v: i32 = value.parse().map_err(|_| {
                        parse_err(
                            &path_str,
                            line_no,
                            "invalid active-expire-max-deletes-per-cycle",
                        )
                    })?;
                    if v <= 0 {
                        return Err(parse_err(
                            &path_str,
                            line_no,
                            "invalid active-expire-max-deletes-per-cycle",
                        ));
                    }
                    cfg.active_expire_max_deletes_per_cycle = v;
                }
                "requirepass" => cfg.requirepass = value,
                "databases" => {
                    let v: i64 = value
                        .parse()
                        .map_err(|_| parse_err(&path_str, line_no, "invalid databases"))?;
                    if !(1..=256).contains(&v) {
                        return Err(parse_err(
                            &path_str,
                            line_no,
                            "databases must be between 1 and 256",
                        ));
                    }
                    cfg.databases = v as usize;
                }
                "maxclients" => {
                    let v: i64 = value
                        .parse()
                        .map_err(|_| parse_err(&path_str, line_no, "invalid maxclients"))?;
                    if v <= 0 {
                        return Err(parse_err(&path_str, line_no, "invalid maxclients"));
                    }
                    cfg.maxclients = v as usize;
                }
                "workers" => {
                    if value.eq_ignore_ascii_case("auto") {
                        cfg.workers = crate::store::resources::detect_effective_cpus().clamp(2, 32);
                    } else {
                        let v: i64 = value
                            .parse()
                            .map_err(|_| parse_err(&path_str, line_no, "invalid workers"))?;
                        if v <= 0 {
                            return Err(parse_err(&path_str, line_no, "invalid workers"));
                        }
                        cfg.workers = v as usize;
                    }
                }
                "compaction-schedule" => match parse_compaction_schedule(&value) {
                    Ok(Some((h, m))) => {
                        cfg.compaction_schedule = format!("{:02}:{:02}", h, m);
                    }
                    Ok(None) => {
                        cfg.compaction_schedule = "off".to_string();
                    }
                    Err(msg) => {
                        return Err(parse_err(&path_str, line_no, &msg));
                    }
                },
                "xrockscache-profile" => {
                    cfg.profile = value.eq_ignore_ascii_case("yes")
                        || value.eq_ignore_ascii_case("true")
                        || value == "1";
                }
                "http-enabled" => {
                    cfg.http_enabled = parse_bool(&value)
                        .ok_or_else(|| parse_err(&path_str, line_no, "invalid http-enabled"))?;
                }
                "http-bind" => cfg.http_bind = value,
                "http-port" => {
                    let v: i32 = value
                        .parse()
                        .map_err(|_| parse_err(&path_str, line_no, "invalid http-port"))?;
                    if !(1..=65535).contains(&v) {
                        return Err(parse_err(&path_str, line_no, "invalid http-port"));
                    }
                    cfg.http_port = v as u16;
                }
                _ => {
                    return Err(parse_err(
                        &path_str,
                        line_no,
                        &format!("unknown config key {:?}", key),
                    ));
                }
            }
        }

        Ok(cfg)
    }
}

fn parse_err(path: &str, line: usize, message: &str) -> ConfigError {
    ConfigError::Parse {
        path: path.to_string(),
        line,
        message: message.to_string(),
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "yes" | "true" | "1" | "on" => Some(true),
        "no" | "false" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// Parses daily local compaction schedule (`HH:MM` 24-hour clock, or `off`/`none`/`disabled`).
pub fn parse_compaction_schedule(raw: &str) -> Result<Option<(u32, u32)>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("disabled")
    {
        return Ok(None);
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err(
            "invalid compaction-schedule (expected HH:MM in 24-hour format or off)".to_string(),
        );
    }
    if parts[0].len() > 2 || parts[1].len() != 2 {
        return Err(
            "invalid compaction-schedule (expected HH:MM in 24-hour format or off)".to_string(),
        );
    }
    let hour: u32 = parts[0].parse().map_err(|_| {
        "invalid compaction-schedule (expected HH:MM in 24-hour format or off)".to_string()
    })?;
    let minute: u32 = parts[1].parse().map_err(|_| {
        "invalid compaction-schedule (expected HH:MM in 24-hour format or off)".to_string()
    })?;
    if hour > 23 || minute > 59 {
        return Err(
            "invalid compaction-schedule (hour must be 00-23, minute must be 00-59)".to_string(),
        );
    }
    Ok(Some((hour, minute)))
}
