use std::fmt;
use std::fs;
use std::path::Path;

use crate::store::resources::constrain_resources;
use crate::store::sysinfo::{detect_disk_free_bytes, detect_total_memory_bytes};

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * KIB;
pub const GIB: u64 = 1024 * MIB;

const DEFAULT_UNKNOWN_MEMORY_BYTES: u64 = 4 * GIB;
const DEFAULT_UNKNOWN_DISK_FREE_BYTES: u64 = 100 * GIB;

#[derive(Debug, Clone, Default)]
pub struct ResourceProfile {
    pub cpu_cores: usize,
    pub memory_bytes: u64,
    pub disk_free_bytes: u64,
    pub disk_used_bytes: u64,
    pub disk_budget_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct RocksDBTuning {
    pub auto_tuned: bool,
    pub compression: String,
    pub disk_budget_bytes: u64,
    pub memory_budget_bytes: u64,
    pub block_cache_size_bytes: u64,
    pub write_buffer_size_bytes: u64,
    pub max_write_buffer_number: i32,
    pub min_write_buffer_number_to_merge: i32,
    pub target_file_size_base_bytes: u64,
    pub enable_blob_files: bool,
    pub min_blob_size_bytes: u64,
    pub blob_file_size_bytes: u64,
    pub enable_blob_garbage_collection: bool,
    pub max_background_jobs: i32,
    pub max_subcompactions: i32,
    pub soft_pending_compaction_bytes_limit: u64,
    pub hard_pending_compaction_bytes_limit: u64,
    pub rate_limiter_bytes_per_sec: u64,
    pub periodic_compaction_seconds: i64,
    pub disk_warn_watermark_bytes: u64,
    pub disk_slowdown_watermark_bytes: u64,
    pub disk_reject_watermark_bytes: u64,
    pub disk_reserve_bytes: u64,
}

impl fmt::Display for RocksDBTuning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "compression={} disk_budget={} memory_budget={} block_cache={} write_buffer={} target_file_size={} blob_file_size={} max_background_jobs={} max_subcompactions={}",
            self.compression,
            self.disk_budget_bytes,
            self.memory_budget_bytes,
            self.block_cache_size_bytes,
            self.write_buffer_size_bytes,
            self.target_file_size_base_bytes,
            self.blob_file_size_bytes,
            self.max_background_jobs,
            self.max_subcompactions
        )
    }
}

pub fn detect_resource_profile<P: AsRef<Path>>(dir: P) -> ResourceProfile {
    let dir_path = if dir.as_ref().as_os_str().is_empty() {
        Path::new("data")
    } else {
        dir.as_ref()
    };

    let mut cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    let mut memory_bytes = detect_total_memory_bytes();
    (memory_bytes, cpu_cores) = constrain_resources(memory_bytes, cpu_cores);
    let disk_free_bytes = detect_disk_free_bytes(dir_path);
    let disk_used_bytes = dir_size_bytes(&dir_path.join("rocksdb"));

    ResourceProfile {
        cpu_cores,
        memory_bytes,
        disk_free_bytes,
        disk_used_bytes,
        disk_budget_bytes: 0,
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

pub fn build_rocksdb_tuning(mut profile: ResourceProfile) -> RocksDBTuning {
    if profile.cpu_cores == 0 {
        profile.cpu_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
    }
    if profile.memory_bytes == 0 {
        profile.memory_bytes = DEFAULT_UNKNOWN_MEMORY_BYTES;
    }
    if profile.disk_free_bytes == 0 {
        profile.disk_free_bytes = DEFAULT_UNKNOWN_DISK_FREE_BYTES;
    }

    let available = profile
        .disk_free_bytes
        .saturating_add(profile.disk_used_bytes);
    let max_disk_budget = available.saturating_mul(80) / 100;
    let mut disk_budget = profile.disk_budget_bytes;
    if disk_budget == 0 || disk_budget > max_disk_budget {
        disk_budget = max_disk_budget;
    }
    disk_budget = disk_budget.min(500 * GIB);

    let memory_budget = (profile.memory_bytes.saturating_mul(35) / 100).min(3 * GIB);
    // Read-heavy allocation: dedicate 70% of RocksDB memory budget to Block Cache
    // and 20% to WriteBuffer (with ~60% of host RAM left to OS Page Cache for Blob files).
    let block_cache_size = (memory_budget.saturating_mul(70) / 100).min(2 * GIB);
    let write_buffer_total = memory_budget.saturating_mul(20) / 100;
    let write_buffer_size =
        round_down_power_of_two(write_buffer_total / 3).clamp(32 * MIB, 256 * MIB);

    let target_file_size = round_up_power_of_two(disk_budget / 1024).clamp(64 * MIB, 256 * MIB);
    let blob_file_size = (target_file_size.saturating_mul(4)).clamp(256 * MIB, 1 * GIB);

    let max_background_jobs = (profile.cpu_cores as i32 + 1).clamp(3, 6);
    let max_subcompactions = ((profile.cpu_cores / 4) as i32).clamp(1, 2);

    let soft_pending = (disk_budget.saturating_mul(5) / 100).min(8 * GIB);
    let hard_pending = (disk_budget.saturating_mul(10) / 100).min(16 * GIB);
    // Base background compaction/flush budget derived from disk capacity.
    // Store::open_with_options also ensures it stays >= 2x foreground write-rate-mib.
    let rate_limiter = (disk_budget / 7200).clamp(16 * MIB, 128 * MIB);

    RocksDBTuning {
        auto_tuned: true,
        compression: "lz4".to_string(),
        disk_budget_bytes: disk_budget,
        memory_budget_bytes: memory_budget,
        block_cache_size_bytes: block_cache_size,
        write_buffer_size_bytes: write_buffer_size,
        max_write_buffer_number: 4,
        min_write_buffer_number_to_merge: 1,
        target_file_size_base_bytes: target_file_size,
        enable_blob_files: true,
        min_blob_size_bytes: 16 * KIB,
        blob_file_size_bytes: blob_file_size,
        enable_blob_garbage_collection: true,
        max_background_jobs,
        max_subcompactions,
        soft_pending_compaction_bytes_limit: soft_pending,
        hard_pending_compaction_bytes_limit: hard_pending,
        rate_limiter_bytes_per_sec: rate_limiter,
        periodic_compaction_seconds: 12 * 60 * 60,
        disk_warn_watermark_bytes: disk_budget.saturating_mul(85) / 100,
        disk_slowdown_watermark_bytes: disk_budget.saturating_mul(90) / 100,
        disk_reject_watermark_bytes: disk_budget.saturating_mul(95) / 100,
        disk_reserve_bytes: (available / 10).min(2 * GIB),
    }
}

fn round_down_power_of_two(v: u64) -> u64 {
    if v == 0 {
        return 0;
    }
    1u64 << (63 - v.leading_zeros())
}

fn round_up_power_of_two(v: u64) -> u64 {
    if v <= 1 {
        return 1;
    }
    let p = round_down_power_of_two(v);
    if p == v {
        v
    } else {
        p << 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tuning_helpers_and_dir_size() {
        assert_eq!(round_down_power_of_two(0), 0);
        assert_eq!(round_down_power_of_two(100), 64);
        assert_eq!(round_up_power_of_two(0), 1);
        assert_eq!(round_up_power_of_two(1), 1);
        assert_eq!(round_up_power_of_two(64), 64);
        assert_eq!(round_up_power_of_two(65), 128);

        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("rocksdb/sub");
        fs::create_dir_all(&nested).unwrap();
        fs::write(dir.path().join("rocksdb/a.sst"), vec![0u8; 100]).unwrap();
        fs::write(nested.join("b.blob"), vec![0u8; 250]).unwrap();

        let profile = detect_resource_profile(dir.path());
        assert_eq!(profile.disk_used_bytes, 350);

        let custom = build_rocksdb_tuning(ResourceProfile {
            cpu_cores: 8,
            memory_bytes: 16 * GIB,
            disk_free_bytes: 200 * GIB,
            disk_used_bytes: 0,
            disk_budget_bytes: 50 * GIB,
        });
        assert_eq!(custom.disk_budget_bytes, 50 * GIB);
    }
}
