use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rocksdb::compaction_filter::Decision;
use rocksdb::{
    BlockBasedOptions, Cache, DBCompactionStyle, DBCompressionType, FlushOptions, Options,
    ReadOptions, WriteBatch, WriteOptions, DB,
};
use tracing::{error, info, warn};

use crate::store::sysinfo::detect_disk_free_bytes;
use crate::store::tuning::{build_rocksdb_tuning, detect_resource_profile, RocksDBTuning, MIB};
use crate::store::types::{
    SetMode, SetOptions, StoreOptions, MAX_KEY_BYTES, MAX_TTL, MAX_VALUE_BYTES,
};
use crate::store::write_limit::WriteLimiter;

pub const ENCODED_HEADER_BYTES: usize = 20;
pub const RECORD_VERSION: u8 = 1;
pub const VALUE_MAGIC: [u8; 4] = *b"XRC1";
const NUM_STRIPES: usize = 256;

#[derive(Debug, Default)]
struct DiskState {
    cached_usage_bytes: u64,
    cached_free_bytes: u64,
    sample_failed: bool,
    checked_at: Option<Instant>,
    oldest_sst_age_seconds: i64,
    last_watermark_log_level: String,
    last_watermark_logged_at: Option<Instant>,
}

struct DiskStopSignal {
    stopped: Mutex<bool>,
    cvar: Condvar,
}

impl DiskStopSignal {
    fn new() -> Self {
        Self {
            stopped: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn signal(&self) {
        let mut guard = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cvar.notify_all();
    }

    fn wait_timeout(&self, dur: Duration) -> bool {
        let guard = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = self
            .cvar
            .wait_timeout(guard, dur)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

pub struct Store {
    write_limiter: WriteLimiter,
    lifecycle: RwLock<Option<DB>>,
    stripes: Box<[Mutex<()>; NUM_STRIPES]>,
    dir: PathBuf,
    tuning: RocksDBTuning,
    disk_state: Arc<Mutex<DiskState>>,
    disk_stop: Arc<DiskStopSignal>,
    disk_thread: Mutex<Option<JoinHandle<()>>>,
}

struct StripeGuards<'a> {
    _guards: Vec<MutexGuard<'a, ()>>,
}

impl Store {
    pub fn open<P: AsRef<Path>>(dir: P) -> Result<Self, String> {
        Self::open_with_options(dir, StoreOptions::default())
    }

    pub fn open_with_options<P: AsRef<Path>>(
        dir: P,
        mut opts: StoreOptions,
    ) -> Result<Self, String> {
        if opts.write_rate_mib == 0 {
            opts.write_rate_mib = 35;
        }
        if opts.write_rate_mib < 1 || opts.write_rate_mib > 1024 {
            return Err("invalid write rate".to_string());
        }

        let base_dir = if dir.as_ref().as_os_str().is_empty() {
            PathBuf::from("data")
        } else {
            dir.as_ref().to_path_buf()
        };
        fs::create_dir_all(&base_dir).map_err(|e| e.to_string())?;

        let tuning = match opts.tuning {
            Some(t) if !t.compression.is_empty() => t,
            _ => build_rocksdb_tuning(detect_resource_profile(&base_dir)),
        };

        let db_path = base_dir.join("rocksdb");
        fs::create_dir_all(&db_path).map_err(|e| e.to_string())?;

        let mut db_opts = Options::default();
        db_opts.create_if_missing(true);

        // Apply broad RocksDB presets first, then apply XRocksCache's explicit auto-tuned values.
        db_opts.optimize_for_point_lookup(tuning.block_cache_size_bytes / MIB);
        db_opts.optimize_level_style_compaction(
            (tuning.write_buffer_size_bytes * tuning.max_write_buffer_number as u64) as usize,
        );

        let mut table_opts = BlockBasedOptions::default();
        let cache = Cache::new_lru_cache(tuning.block_cache_size_bytes as usize);
        table_opts.set_block_cache(&cache);
        table_opts.set_cache_index_and_filter_blocks(true);
        table_opts.set_bloom_filter(10.0, false);
        db_opts.set_block_based_table_factory(&table_opts);

        db_opts.set_max_open_files(256);
        db_opts.set_max_log_file_size((16 * MIB) as usize);
        db_opts.set_keep_log_file_num(4);
        db_opts.set_compression_type(DBCompressionType::Lz4);
        db_opts.set_bottommost_compression_type(DBCompressionType::Lz4);
        db_opts.set_compaction_style(DBCompactionStyle::Level);
        db_opts.set_write_buffer_size(tuning.write_buffer_size_bytes as usize);
        db_opts.set_max_write_buffer_number(tuning.max_write_buffer_number);
        db_opts.set_min_write_buffer_number_to_merge(tuning.min_write_buffer_number_to_merge);
        db_opts.set_target_file_size_base(tuning.target_file_size_base_bytes);
        db_opts.set_max_background_jobs(tuning.max_background_jobs);
        db_opts.set_max_subcompactions(tuning.max_subcompactions as u32);
        db_opts.set_soft_pending_compaction_bytes_limit(
            tuning.soft_pending_compaction_bytes_limit as usize,
        );
        db_opts.set_hard_pending_compaction_bytes_limit(
            tuning.hard_pending_compaction_bytes_limit as usize,
        );
        db_opts.set_periodic_compaction_seconds(tuning.periodic_compaction_seconds as u64);

        if tuning.enable_blob_files {
            db_opts.set_enable_blob_files(true);
            db_opts.set_min_blob_size(tuning.min_blob_size_bytes);
            db_opts.set_blob_file_size(tuning.blob_file_size_bytes);
            db_opts.set_blob_compression_type(DBCompressionType::Lz4);
            if tuning.enable_blob_garbage_collection {
                db_opts.set_enable_blob_gc(true);
                db_opts.set_blob_gc_age_cutoff(0.25);
                db_opts.set_blob_gc_force_threshold(0.5);
            }
        }

        if tuning.rate_limiter_bytes_per_sec > 0 {
            db_opts.set_ratelimiter(tuning.rate_limiter_bytes_per_sec as i64, 100 * 1000, 10);
        }

        // TTL compaction filter handles lazy physical reclamation during compaction.
        // Read paths still decode expires_at_ms so expiration visibility is always immediate.
        db_opts.set_compaction_filter(
            "xrockscache.ttl.compaction_filter",
            |_level, _key, value| {
                if value.len() < ENCODED_HEADER_BYTES || value[0..4] != VALUE_MAGIC {
                    return Decision::Keep;
                }
                let expires_at_ms = u64::from_le_bytes(value[8..16].try_into().unwrap());
                if expires_at_ms == 0 {
                    return Decision::Keep;
                }
                let now_ms = now_unix_ms() as u64;
                if expires_at_ms <= now_ms {
                    Decision::Remove
                } else {
                    Decision::Keep
                }
            },
        );

        let db = DB::open(&db_opts, &db_path).map_err(|e| e.to_string())?;

        let disk_state = Arc::new(Mutex::new(DiskState::default()));
        refresh_disk_usage(&db_path, &disk_state);

        let disk_stop = Arc::new(DiskStopSignal::new());
        let bg_dir = db_path.clone();
        let bg_state = Arc::clone(&disk_state);
        let bg_stop = Arc::clone(&disk_stop);
        let handle = thread::Builder::new()
            .name("xrc-disk-sampler".to_string())
            .spawn(move || loop {
                if bg_stop.wait_timeout(Duration::from_secs(1)) {
                    break;
                }
                refresh_disk_usage(&bg_dir, &bg_state);
            })
            .map_err(|e| e.to_string())?;

        let stripes: Vec<Mutex<()>> = (0..NUM_STRIPES).map(|_| Mutex::new(())).collect();
        let stripes: Box<[Mutex<()>; NUM_STRIPES]> = stripes
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());

        info!(dir = %db_path.display(), tuning = %tuning, "rocksdb store opened");

        Ok(Self {
            write_limiter: WriteLimiter::new((opts.write_rate_mib as i64) * 1024 * 1024),
            lifecycle: RwLock::new(Some(db)),
            stripes,
            dir: db_path,
            tuning,
            disk_state,
            disk_stop,
            disk_thread: Mutex::new(Some(handle)),
        })
    }

    pub fn close(&self) -> Result<(), String> {
        let mut db_guard = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
        self.disk_stop.signal();
        if let Some(handle) = self
            .disk_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        // Drop DB handle cleanly.
        let _ = db_guard.take();
        Ok(())
    }

    pub fn flush(&self) -> Result<(), String> {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let mut fopts = FlushOptions::default();
        fopts.set_wait(true);
        db.flush_opt(&fopts).map_err(|e| e.to_string())
    }

    pub fn compact_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<(), String> {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        db.compact_range(start, end);
        if rocks_property_int(db, "rocksdb.background-errors") != 0 {
            return Err("ERR rocksdb background error".to_string());
        }
        Ok(())
    }

    pub fn set(
        &self,
        key: &[u8],
        value: &[u8],
        mut opts: SetOptions,
    ) -> Result<(Option<Vec<u8>>, bool), String> {
        validate_key_value(key, value)?;
        if let Some(ttl) = opts.ttl {
            validate_ttl(ttl)?;
        }
        if opts.keep_ttl && opts.ttl.is_some() {
            return Err("ERR syntax error".to_string());
        }
        if opts.ttl.is_none() {
            opts.ttl = Some(MAX_TTL);
        }

        self.write_limiter
            .wait((key.len() + value.len() + ENCODED_HEADER_BYTES) as i64)?;

        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let _lock = self.lock_keys(&[key]);

        let now_ms = now_unix_ms();

        // Fast path: unconditional SET without GET or KEEPTTL avoids an extra point lookup.
        if opts.mode == SetMode::Always && !opts.get && !opts.keep_ttl {
            let expires_at = opts
                .ttl
                .filter(|d| !d.is_zero())
                .map(|d| now_ms.saturating_add(d.as_millis() as i64))
                .unwrap_or(0);
            self.ensure_disk_write_allowed()?;
            put_raw(db, key, &encode_value(value, expires_at))?;
            return Ok((None, true));
        }

        let existing = get_live_record(db, key, now_ms)?;
        match opts.mode {
            SetMode::NX => {
                if let Some(rec) = existing {
                    return Ok((Some(rec.value), false));
                }
            }
            SetMode::XX => {
                if existing.is_none() {
                    return Ok((None, false));
                }
            }
            SetMode::Always => {}
        }

        let expires_at = if let Some(old_exp) = existing
            .as_ref()
            .filter(|_| opts.keep_ttl)
            .map(|r| r.expires_at_ms)
            .filter(|&exp| exp > 0)
        {
            old_exp
        } else if let Some(ttl) = opts.ttl.filter(|d| !d.is_zero()) {
            now_ms.saturating_add(ttl.as_millis() as i64)
        } else {
            0
        };

        self.ensure_disk_write_allowed()?;
        put_raw(db, key, &encode_value(value, expires_at))?;
        Ok((existing.map(|r| r.value), true))
    }

    pub fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.get_with_error(key).ok().flatten()
    }

    pub fn get_with_error(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        Ok(get_live_record(db, key, now_unix_ms())?.map(|r| r.value))
    }

    pub fn mget(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, String> {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let _lock = self.lock_keys(keys);

        let now_ms = now_unix_ms();
        let mut results = Vec::with_capacity(keys.len());
        let mut total = 0usize;
        for key in keys {
            if let Some(rec) = get_live_record(db, key, now_ms)? {
                total = total.saturating_add(rec.value.len());
                if total > 16 * 1024 * 1024 {
                    return Err("ERR MGET response exceeds 16MiB".to_string());
                }
                results.push(Some(rec.value));
            } else {
                results.push(None);
            }
        }
        Ok(results)
    }

    pub fn mset(&self, pairs: &[(&[u8], &[u8])]) -> Result<(), String> {
        let mut total_bytes: i64 = 0;
        for (key, value) in pairs {
            validate_key_value(key, value)?;
            total_bytes += (key.len() + value.len() + ENCODED_HEADER_BYTES) as i64;
        }
        self.write_limiter.wait(total_bytes)?;

        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let keys: Vec<&[u8]> = pairs.iter().map(|(k, _)| *k).collect();
        let _lock = self.lock_keys(&keys);

        self.ensure_disk_write_allowed()?;

        let mut batch = WriteBatch::default();
        let expires_at = now_unix_ms().saturating_add(MAX_TTL.as_millis() as i64);
        for (key, value) in pairs {
            batch.put(key, encode_value(value, expires_at));
        }

        let write_opts = make_write_options();
        db.write_opt(batch, &write_opts).map_err(|e| e.to_string())
    }

    pub fn del(&self, keys: &[&[u8]]) -> Result<i64, String> {
        // DEL is kept as a recovery path under disk pressure and bypasses write-rate limiting.
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let _lock = self.lock_keys(keys);

        let mut batch = WriteBatch::default();
        let mut seen: HashSet<&[u8]> = HashSet::with_capacity(keys.len());
        let mut removed = 0i64;
        let now_ms = now_unix_ms();

        for key in keys {
            if !seen.insert(*key) {
                continue;
            }
            if get_live_record(db, key, now_ms)?.is_none() {
                continue;
            }
            batch.delete(key);
            removed += 1;
        }

        let write_opts = make_write_options();
        db.write_opt(batch, &write_opts)
            .map_err(|e| e.to_string())?;
        Ok(removed)
    }

    pub fn exists(&self, keys: &[&[u8]]) -> i64 {
        self.exists_with_error(keys).unwrap_or(0)
    }

    pub fn exists_with_error(&self, keys: &[&[u8]]) -> Result<i64, String> {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let _lock = self.lock_keys(keys);

        let mut count = 0i64;
        let now_ms = now_unix_ms();
        for key in keys {
            if get_live_record(db, key, now_ms)?.is_some() {
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn expire(&self, key: &[u8], ttl: Duration) -> Result<bool, String> {
        validate_key_value(key, &[])?;
        validate_ttl(ttl)?;

        if ttl.is_zero() {
            let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
            let db = guard
                .as_ref()
                .ok_or_else(|| "ERR store closed".to_string())?;
            let _lock = self.lock_keys(&[key]);
            if get_live_record(db, key, now_unix_ms())?.is_none() {
                return Ok(false);
            }
            delete_raw(db, key)?;
            return Ok(true);
        }

        // Observe current value size before sleeping on write_limiter so we charge the actual
        // record size instead of the 5MiB worst case, and never sleep while holding a stripe lock.
        let mut charged = {
            let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
            let db = guard
                .as_ref()
                .ok_or_else(|| "ERR store closed".to_string())?;
            let Some(rec) = get_live_record(db, key, now_unix_ms())? else {
                return Ok(false);
            };
            key.len() + rec.value.len() + ENCODED_HEADER_BYTES
        };
        self.write_limiter.wait(charged as i64)?;

        loop {
            let needed = {
                let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
                let db = guard
                    .as_ref()
                    .ok_or_else(|| "ERR store closed".to_string())?;
                let _lock = self.lock_keys(&[key]);
                let now_ms = now_unix_ms();
                let Some(rec) = get_live_record(db, key, now_ms)? else {
                    return Ok(false);
                };
                let actual = key.len() + rec.value.len() + ENCODED_HEADER_BYTES;
                if actual <= charged {
                    self.ensure_disk_write_allowed()?;
                    let expires_at = now_ms.saturating_add(ttl.as_millis() as i64);
                    put_raw(db, key, &encode_value(&rec.value, expires_at))?;
                    return Ok(true);
                }
                actual
            };
            // Rare race: key was concurrently overwritten with a larger value. Charge only delta.
            self.write_limiter.wait((needed - charged) as i64)?;
            charged = needed;
        }
    }

    pub fn ttl(&self, key: &[u8]) -> (Duration, bool, bool) {
        self.ttl_with_error(key)
            .unwrap_or((Duration::ZERO, false, false))
    }

    pub fn ttl_with_error(&self, key: &[u8]) -> Result<(Duration, bool, bool), String> {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let now_ms = now_unix_ms();
        let Some(rec) = get_live_record(db, key, now_ms)? else {
            return Ok((Duration::ZERO, false, false));
        };
        if rec.expires_at_ms == 0 {
            return Ok((Duration::ZERO, true, false));
        }
        let remaining_ms = rec.expires_at_ms.saturating_sub(now_ms);
        if remaining_ms <= 0 {
            return Ok((Duration::ZERO, false, false));
        }
        Ok((Duration::from_millis(remaining_ms as u64), true, true))
    }

    pub fn incr_by(&self, key: &[u8], delta: i64) -> Result<i64, String> {
        validate_key_value(key, &[])?;
        self.write_limiter
            .wait((key.len() + 20 + ENCODED_HEADER_BYTES) as i64)?;
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let db = guard
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;

        let _lock = self.lock_keys(&[key]);
        let now_ms = now_unix_ms();
        let (current, mut expires_at) = match get_live_record(db, key, now_ms)? {
            Some(rec) => {
                let s = std::str::from_utf8(&rec.value)
                    .map_err(|_| "ERR value is not an integer or out of range".to_string())?;
                let n = s
                    .parse::<i64>()
                    .map_err(|_| "ERR value is not an integer or out of range".to_string())?;
                (n, rec.expires_at_ms)
            }
            None => (0, 0),
        };

        let next = current
            .checked_add(delta)
            .ok_or_else(|| "ERR increment or decrement would overflow".to_string())?;

        self.ensure_disk_write_allowed()?;
        if expires_at == 0 {
            expires_at = now_ms.saturating_add(MAX_TTL.as_millis() as i64);
        }
        let next_str = next.to_string();
        put_raw(db, key, &encode_value(next_str.as_bytes(), expires_at))?;
        Ok(next)
    }

    pub fn dbsize(&self) -> i64 {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let Some(db) = guard.as_ref() else {
            return 0;
        };
        rocks_property_int(db, "rocksdb.estimate-num-keys") as i64
    }

    pub fn stats(&self) -> BTreeMap<String, String> {
        let guard = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        let Some(db) = guard.as_ref() else {
            return BTreeMap::new();
        };

        let keys = rocks_property_int(db, "rocksdb.estimate-num-keys");
        let live_data_size = rocks_property_int(db, "rocksdb.estimate-live-data-size");
        let pending_compaction =
            rocks_property_int(db, "rocksdb.estimate-pending-compaction-bytes");
        let (usage, free, failed, oldest_sst_age) = {
            let ds = self.disk_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                ds.cached_usage_bytes,
                ds.cached_free_bytes,
                ds.sample_failed,
                ds.oldest_sst_age_seconds,
            )
        };

        let mut map = BTreeMap::new();
        map.insert(
            "write_rate_bytes_sec".to_string(),
            self.write_limiter.bytes_per_second().to_string(),
        );
        map.insert("disk_usage_bytes".to_string(), usage.to_string());
        map.insert("disk_free_bytes".to_string(), free.to_string());
        map.insert(
            "disk_reserve_bytes".to_string(),
            self.tuning.disk_reserve_bytes.to_string(),
        );
        map.insert("disk_sample_failed".to_string(), failed.to_string());
        map.insert(
            "rocksdb_oldest_sst_age_sec".to_string(),
            oldest_sst_age.to_string(),
        );
        map.insert(
            "rocksdb_background_errors".to_string(),
            rocks_property_int(db, "rocksdb.background-errors").to_string(),
        );
        map.insert(
            "rocksdb_immutable_memtables".to_string(),
            rocks_property_int(db, "rocksdb.num-immutable-mem-table").to_string(),
        );
        map.insert(
            "rocksdb_num_running_compactions".to_string(),
            rocks_property_int(db, "rocksdb.num-running-compactions").to_string(),
        );
        map.insert(
            "rocksdb_num_running_flushes".to_string(),
            rocks_property_int(db, "rocksdb.num-running-flushes").to_string(),
        );
        map.insert(
            "rocksdb_memtable_bytes".to_string(),
            rocks_property_int(db, "rocksdb.cur-size-all-mem-tables").to_string(),
        );
        map.insert(
            "rocksdb_l0_files".to_string(),
            rocks_property_string(db, "rocksdb.num-files-at-level0"),
        );
        map.insert("keys".to_string(), keys.to_string());
        map.insert("expires".to_string(), "0".to_string());
        map.insert("expire_buckets".to_string(), "0".to_string());
        map.insert("active_expire_enabled".to_string(), "false".to_string());
        map.insert("active_expire_bucket_seconds".to_string(), "0".to_string());
        map.insert(
            "active_expire_interval_seconds".to_string(),
            "0".to_string(),
        );
        map.insert("active_expire_cycle_budget_ms".to_string(), "0".to_string());
        map.insert(
            "active_expire_max_deletes_cycle".to_string(),
            "0".to_string(),
        );
        map.insert("max_key".to_string(), MAX_KEY_BYTES.to_string());
        map.insert("max_value".to_string(), MAX_VALUE_BYTES.to_string());
        map.insert("max_ttl_sec".to_string(), MAX_TTL.as_secs().to_string());
        map.insert("aof_path".to_string(), String::new());
        map.insert("rocksdb_path".to_string(), self.dir.display().to_string());
        map.insert(
            "rocksdb_estimate_live_data_size".to_string(),
            live_data_size.to_string(),
        );
        map.insert(
            "rocksdb_pending_compaction_bytes".to_string(),
            pending_compaction.to_string(),
        );
        map.insert(
            "rocksdb_auto_tuned".to_string(),
            self.tuning.auto_tuned.to_string(),
        );
        map.insert(
            "rocksdb_compression".to_string(),
            self.tuning.compression.clone(),
        );
        map.insert(
            "rocksdb_disk_budget_bytes".to_string(),
            self.tuning.disk_budget_bytes.to_string(),
        );
        map.insert(
            "rocksdb_memory_budget_bytes".to_string(),
            self.tuning.memory_budget_bytes.to_string(),
        );
        map.insert(
            "rocksdb_block_cache_bytes".to_string(),
            self.tuning.block_cache_size_bytes.to_string(),
        );
        map.insert(
            "rocksdb_write_buffer_bytes".to_string(),
            self.tuning.write_buffer_size_bytes.to_string(),
        );
        map.insert(
            "rocksdb_target_file_size_bytes".to_string(),
            self.tuning.target_file_size_base_bytes.to_string(),
        );
        map.insert(
            "rocksdb_blob_files_enabled".to_string(),
            self.tuning.enable_blob_files.to_string(),
        );
        map.insert(
            "rocksdb_min_blob_size_bytes".to_string(),
            self.tuning.min_blob_size_bytes.to_string(),
        );
        map.insert(
            "rocksdb_blob_file_size_bytes".to_string(),
            self.tuning.blob_file_size_bytes.to_string(),
        );
        map.insert(
            "rocksdb_blob_gc_enabled".to_string(),
            self.tuning.enable_blob_garbage_collection.to_string(),
        );
        map.insert(
            "rocksdb_max_background_jobs".to_string(),
            self.tuning.max_background_jobs.to_string(),
        );
        map.insert(
            "rocksdb_max_subcompactions".to_string(),
            self.tuning.max_subcompactions.to_string(),
        );
        map.insert(
            "rocksdb_soft_pending_bytes".to_string(),
            self.tuning.soft_pending_compaction_bytes_limit.to_string(),
        );
        map.insert(
            "rocksdb_hard_pending_bytes".to_string(),
            self.tuning.hard_pending_compaction_bytes_limit.to_string(),
        );
        map.insert(
            "rocksdb_rate_limiter_bytes_sec".to_string(),
            self.tuning.rate_limiter_bytes_per_sec.to_string(),
        );
        map.insert(
            "rocksdb_periodic_compaction_sec".to_string(),
            self.tuning.periodic_compaction_seconds.to_string(),
        );
        map.insert(
            "disk_warn_watermark_bytes".to_string(),
            self.tuning.disk_warn_watermark_bytes.to_string(),
        );
        map.insert(
            "disk_slowdown_watermark_bytes".to_string(),
            self.tuning.disk_slowdown_watermark_bytes.to_string(),
        );
        map.insert(
            "disk_reject_watermark_bytes".to_string(),
            self.tuning.disk_reject_watermark_bytes.to_string(),
        );
        map
    }

    fn lock_keys<'a>(&'a self, keys: &[&[u8]]) -> StripeGuards<'a> {
        let mut used = [false; NUM_STRIPES];
        for key in keys {
            let mut hash: u32 = 2_166_136_261;
            for &b in *key {
                hash = (hash ^ b as u32).wrapping_mul(16_777_619);
            }
            used[(hash as usize) % NUM_STRIPES] = true;
        }
        let mut guards = Vec::new();
        for (i, &is_used) in used.iter().enumerate() {
            if is_used {
                guards.push(self.stripes[i].lock().unwrap_or_else(|e| e.into_inner()));
            }
        }
        StripeGuards { _guards: guards }
    }

    fn ensure_disk_write_allowed(&self) -> Result<(), String> {
        let (usage, level) = self.current_disk_watermark();
        self.log_disk_watermark(level, usage);
        match level {
            "reject" => {
                Err("ERR disk usage exceeds reject watermark or free-space reserve".to_string())
            }
            "slowdown" => {
                thread::sleep(Duration::from_millis(5));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn current_disk_watermark(&self) -> (u64, &'static str) {
        let (usage, free, failed, checked) = {
            let ds = self.disk_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                ds.cached_usage_bytes,
                ds.cached_free_bytes,
                ds.sample_failed,
                ds.checked_at,
            )
        };
        let stale = checked
            .map(|t| t.elapsed() > Duration::from_secs(10))
            .unwrap_or(true);
        if failed || stale || free <= self.tuning.disk_reserve_bytes {
            return (usage, "reject");
        }
        if self.tuning.disk_reject_watermark_bytes > 0
            && usage >= self.tuning.disk_reject_watermark_bytes
        {
            (usage, "reject")
        } else if self.tuning.disk_slowdown_watermark_bytes > 0
            && usage >= self.tuning.disk_slowdown_watermark_bytes
        {
            (usage, "slowdown")
        } else if self.tuning.disk_warn_watermark_bytes > 0
            && usage >= self.tuning.disk_warn_watermark_bytes
        {
            (usage, "warn")
        } else {
            (usage, "")
        }
    }

    fn log_disk_watermark(&self, level: &str, usage: u64) {
        if level.is_empty() {
            return;
        }
        {
            let mut ds = self.disk_state.lock().unwrap_or_else(|e| e.into_inner());
            if ds.last_watermark_log_level == level
                && ds
                    .last_watermark_logged_at
                    .map(|t| t.elapsed() < Duration::from_secs(60))
                    .unwrap_or(false)
            {
                return;
            }
            ds.last_watermark_log_level = level.to_string();
            ds.last_watermark_logged_at = Some(Instant::now());
        }
        if level == "reject" {
            error!(
                level,
                usage_bytes = usage,
                warn_bytes = self.tuning.disk_warn_watermark_bytes,
                slowdown_bytes = self.tuning.disk_slowdown_watermark_bytes,
                reject_bytes = self.tuning.disk_reject_watermark_bytes,
                "rocksdb disk reject watermark reached"
            );
        } else {
            warn!(
                level,
                usage_bytes = usage,
                warn_bytes = self.tuning.disk_warn_watermark_bytes,
                slowdown_bytes = self.tuning.disk_slowdown_watermark_bytes,
                reject_bytes = self.tuning.disk_reject_watermark_bytes,
                "rocksdb disk watermark reached"
            );
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn make_write_options() -> WriteOptions {
    let mut write_opts = WriteOptions::default();
    write_opts.set_no_slowdown(true);
    write_opts
}

fn validate_key_value(key: &[u8], value: &[u8]) -> Result<(), String> {
    if key.is_empty() {
        return Err("ERR key must not be empty".to_string());
    }
    if key.len() > MAX_KEY_BYTES {
        return Err("ERR key exceeds 512KiB".to_string());
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err("ERR value exceeds 5MiB".to_string());
    }
    Ok(())
}

fn validate_ttl(ttl: Duration) -> Result<(), String> {
    if ttl > MAX_TTL {
        return Err("ERR ttl exceeds 15 days".to_string());
    }
    Ok(())
}

pub fn encode_value(value: &[u8], expires_at_ms: i64) -> Vec<u8> {
    let mut encoded = vec![0u8; ENCODED_HEADER_BYTES + value.len()];
    encoded[0..4].copy_from_slice(&VALUE_MAGIC);
    encoded[4] = RECORD_VERSION;
    encoded[8..16].copy_from_slice(&(expires_at_ms as u64).to_le_bytes());
    encoded[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
    encoded[ENCODED_HEADER_BYTES..].copy_from_slice(value);
    encoded
}

struct StoredRecord {
    value: Vec<u8>,
    expires_at_ms: i64,
}

/// Decodes a persisted value record.
/// Returns `Ok((Some(value), expires_at_ms, false))` for a live record, or
/// `Ok((None, expires_at_ms, true))` when the record has already expired at `now_ms`.
pub fn decode_value(encoded: &[u8], now_ms: i64) -> Result<(Option<Vec<u8>>, i64, bool), String> {
    if encoded.len() < ENCODED_HEADER_BYTES {
        return Err("corrupt value header".to_string());
    }
    if encoded[0..4] != VALUE_MAGIC {
        return Err("corrupt value magic".to_string());
    }
    if encoded[4] != RECORD_VERSION {
        return Err(format!("unsupported value version {}", encoded[4]));
    }
    let expires_at = u64::from_le_bytes(encoded[8..16].try_into().unwrap()) as i64;
    let value_len = u32::from_le_bytes(encoded[16..20].try_into().unwrap()) as usize;
    if ENCODED_HEADER_BYTES + value_len != encoded.len() {
        return Err("corrupt value length".to_string());
    }
    if expires_at > 0 && expires_at <= now_ms {
        return Ok((None, expires_at, true));
    }
    Ok((
        Some(encoded[ENCODED_HEADER_BYTES..].to_vec()),
        expires_at,
        false,
    ))
}

fn get_live_record(db: &DB, key: &[u8], now_ms: i64) -> Result<Option<StoredRecord>, String> {
    validate_key_value(key, &[])?;
    let read_opts = ReadOptions::default();
    let Some(encoded) = db.get_opt(key, &read_opts).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let (value, expires_at_ms, is_expired) = decode_value(&encoded, now_ms)?;
    if is_expired {
        return Ok(None);
    }
    Ok(Some(StoredRecord {
        value: value.unwrap_or_default(),
        expires_at_ms,
    }))
}

fn put_raw(db: &DB, key: &[u8], encoded: &[u8]) -> Result<(), String> {
    let write_opts = make_write_options();
    db.put_opt(key, encoded, &write_opts)
        .map_err(|e| e.to_string())
}

fn delete_raw(db: &DB, key: &[u8]) -> Result<(), String> {
    if key.is_empty() {
        return Ok(());
    }
    let write_opts = make_write_options();
    db.delete_opt(key, &write_opts).map_err(|e| e.to_string())
}

fn rocks_property_int(db: &DB, name: &str) -> u64 {
    db.property_int_value(name).ok().flatten().unwrap_or(0)
}

fn rocks_property_string(db: &DB, name: &str) -> String {
    db.property_value(name)
        .ok()
        .flatten()
        .unwrap_or_else(|| "unavailable".to_string())
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn refresh_disk_usage(dir: &Path, state: &Arc<Mutex<DiskState>>) {
    let mut total = 0u64;
    let mut failed = false;
    let mut oldest_mtime: Option<SystemTime> = None;

    walk_dir_usage(dir, &mut total, &mut failed, &mut oldest_mtime);
    let free = detect_disk_free_bytes(dir);
    let oldest_age = oldest_mtime
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut ds = state.lock().unwrap_or_else(|e| e.into_inner());
    ds.cached_usage_bytes = total;
    ds.cached_free_bytes = free;
    ds.sample_failed = failed || free == 0;
    ds.checked_at = Some(Instant::now());
    ds.oldest_sst_age_seconds = oldest_age;
}

fn walk_dir_usage(
    dir: &Path,
    total: &mut u64,
    failed: &mut bool,
    oldest_mtime: &mut Option<SystemTime>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                *failed = true;
            }
            return;
        }
    };
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    *failed = true;
                }
                continue;
            }
        };
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    *failed = true;
                }
                continue;
            }
        };
        if meta.is_dir() {
            walk_dir_usage(&path, total, failed, oldest_mtime);
            continue;
        }
        let size = meta.len();
        if size == 0 {
            continue;
        }
        *total = total.saturating_add(size);
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if ext == "sst" || ext == "blob" {
                if let Ok(mtime) = meta.modified() {
                    *oldest_mtime = Some(match *oldest_mtime {
                        Some(prev) if prev < mtime => prev,
                        _ => mtime,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_disk_watermarks_warn_slowdown_reject_and_log_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let warn_b = store.tuning.disk_warn_watermark_bytes;
        let slow_b = store.tuning.disk_slowdown_watermark_bytes;
        let rej_b = store.tuning.disk_reject_watermark_bytes;
        let reserve = store.tuning.disk_reserve_bytes;

        // Helper to inject disk_state deterministically
        let set_state = |usage: u64, free: u64, failed: bool| {
            let mut ds = store.disk_state.lock().unwrap();
            ds.cached_usage_bytes = usage;
            ds.cached_free_bytes = free;
            ds.sample_failed = failed;
            ds.checked_at = Some(Instant::now());
        };

        // Warn level (also exercise dedup branch on second call)
        set_state(warn_b, reserve.saturating_add(1024), false);
        assert_eq!(store.current_disk_watermark().1, "warn");
        assert!(store.ensure_disk_write_allowed().is_ok());
        assert!(store.ensure_disk_write_allowed().is_ok());

        // Slowdown level (adds 5ms sleep, still allowed)
        set_state(slow_b, reserve.saturating_add(1024), false);
        assert_eq!(store.current_disk_watermark().1, "slowdown");
        assert!(store.ensure_disk_write_allowed().is_ok());

        // Reject by usage watermark
        set_state(rej_b, reserve.saturating_add(1024), false);
        assert_eq!(store.current_disk_watermark().1, "reject");
        assert!(store.ensure_disk_write_allowed().is_err());

        // Reject by free-space reserve / sample_failed
        set_state(0, reserve, false);
        assert_eq!(store.current_disk_watermark().1, "reject");
        set_state(0, reserve.saturating_add(1024), true);
        assert_eq!(store.current_disk_watermark().1, "reject");

        store.close().unwrap();
    }

    #[test]
    fn test_disk_stop_signal_walk_dir_and_custom_tuning() {
        // DiskStopSignal already stopped returns immediately.
        let sig = DiskStopSignal::new();
        sig.signal();
        assert!(sig.wait_timeout(Duration::from_secs(5)));

        // walk_dir_usage with nested subdir, zero-byte file, .sst, .blob, and missing dir.
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("nested");
        fs::create_dir_all(&sub).unwrap();
        fs::write(tmp.path().join("empty.sst"), b"").unwrap();
        fs::write(tmp.path().join("a.sst"), b"12345").unwrap();
        fs::write(sub.join("b.blob"), b"1234567890").unwrap();
        let state = Arc::new(Mutex::new(DiskState::default()));
        refresh_disk_usage(tmp.path(), &state);
        assert_eq!(state.lock().unwrap().cached_usage_bytes, 15);

        let mut total = 0;
        let mut failed = false;
        let mut oldest = None;
        walk_dir_usage(
            &tmp.path().join("does_not_exist"),
            &mut total,
            &mut failed,
            &mut oldest,
        );
        assert!(!failed);

        // Open with explicit custom tuning and exercise no-TTL compaction filter Keep path + delete_raw empty key.
        let dir2 = tempfile::tempdir().unwrap();
        let tuning = build_rocksdb_tuning(detect_resource_profile(dir2.path()));
        let store = Store::open_with_options(
            dir2.path(),
            StoreOptions {
                write_rate_mib: 50,
                tuning: Some(tuning),
                ..Default::default()
            },
        )
        .unwrap();
        store
            .set(
                b"perm",
                b"value",
                SetOptions {
                    ttl: Some(Duration::ZERO),
                    ..Default::default()
                },
            )
            .unwrap();
        store.flush().unwrap();
        store.compact_range(None, None).unwrap();
        assert_eq!(store.get(b"perm").as_deref(), Some(b"value".as_slice()));

        // Wait >1.05s so background xrc-disk-sampler thread runs at least one tick.
        thread::sleep(Duration::from_millis(1100));
        store.close().unwrap();
    }
}
