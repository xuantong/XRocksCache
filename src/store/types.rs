use std::time::Duration;

use crate::store::tuning::RocksDBTuning;

/// Product guardrails (not RocksDB hard limits) to protect low-cost 2C4G/4C8G cache nodes.
pub const MAX_KEY_BYTES: usize = 512 * 1024;
pub const MAX_VALUE_BYTES: usize = 5 * 1024 * 1024;

/// Maximum TTL enforced by the cache contract: 15 days.
pub const MAX_TTL: Duration = Duration::from_secs(15 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetMode {
    Always,
    NX,
    XX,
}

impl Default for SetMode {
    fn default() -> Self {
        Self::Always
    }
}

#[derive(Debug, Clone, Default)]
pub struct SetOptions {
    pub ttl: Option<Duration>,
    pub mode: SetMode,
    pub get: bool,
    pub keep_ttl: bool,
}

#[derive(Debug, Clone)]
pub struct ExpirationConfig {
    pub enabled: bool,
    pub bucket_size: Duration,
    pub interval: Duration,
    pub cycle_budget: Duration,
    pub max_deletes_per_cycle: usize,
}

impl Default for ExpirationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bucket_size: Duration::from_secs(30),
            interval: Duration::from_secs(10),
            cycle_budget: Duration::from_millis(10),
            max_deletes_per_cycle: 1000,
        }
    }
}

pub const DEFAULT_DATABASES: usize = 16;
pub const MAX_DATABASES: usize = 256;

#[derive(Debug, Clone)]
pub struct StoreOptions {
    pub write_rate_mib: usize,
    pub databases: usize,
    pub compaction_schedule: String,
    pub expiration: ExpirationConfig,
    pub tuning: Option<RocksDBTuning>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            write_rate_mib: 0,
            databases: 0,
            compaction_schedule: "02:30".to_string(),
            expiration: ExpirationConfig::default(),
            tuning: None,
        }
    }
}
