use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Days, Local, NaiveDate, NaiveTime, TimeZone};
use rocksdb::compaction_filter::Decision;
use rocksdb::{
    BlockBasedOptions, BottommostLevelCompaction, Cache, CompactOptions, DBCompactionStyle,
    DBCompressionType, Direction, FlushOptions, IteratorMode, Options, ReadOptions, WriteBatch,
    WriteBufferManager, WriteOptions, DB,
};
use serde::Serialize;
use tracing::{error, info, warn};

use crate::config::parse_compaction_schedule;

use crate::store::sysinfo::detect_disk_free_bytes;
use crate::store::tuning::{build_rocksdb_tuning, detect_resource_profile, RocksDBTuning, MIB};
use crate::store::types::{
    SetMode, SetOptions, StoreOptions, DEFAULT_DATABASES, MAX_DATABASES, MAX_KEY_BYTES, MAX_TTL,
    MAX_VALUE_BYTES,
};
use crate::store::write_limit::WriteLimiter;

pub const ENCODED_HEADER_BYTES: usize = 20;
pub const RECORD_VERSION: u8 = 1;
pub const VALUE_MAGIC: [u8; 4] = *b"XRC1";
const NUM_STRIPES: usize = 256;
const MAX_SCAN_CURSORS: usize = 1024;
const SCAN_CURSOR_TTL: Duration = Duration::from_secs(300);
const MAX_SCAN_COUNT: usize = 1000;

/// Prometheus histogram upper bounds in microseconds (0.5ms .. 1s).
pub const LATENCY_BUCKETS_US: [u64; 11] = [
    500, 1_000, 2_000, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000, 500_000, 1_000_000,
];

struct LatencyHistogram {
    buckets: [AtomicU64; 11],
    count: AtomicU64,
    sum_us: AtomicU64,
}

impl LatencyHistogram {
    fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
        }
    }

    #[inline]
    fn observe(&self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        for (idx, &bound) in LATENCY_BUCKETS_US.iter().enumerate() {
            if us <= bound {
                self.buckets[idx].fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
    }

    fn snapshot(&self) -> LatencySnapshot {
        let mut cumulative = [0u64; 11];
        let mut running = 0u64;
        for (idx, b) in self.buckets.iter().enumerate() {
            running = running.saturating_add(b.load(Ordering::Relaxed));
            cumulative[idx] = running;
        }
        let count = self.count.load(Ordering::Relaxed);
        let sum_seconds = (self.sum_us.load(Ordering::Relaxed) as f64) / 1_000_000.0;
        LatencySnapshot {
            cumulative_buckets: cumulative,
            count,
            sum_seconds,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LatencySnapshot {
    pub cumulative_buckets: [u64; 11],
    pub count: u64,
    pub sum_seconds: f64,
}

#[derive(Debug, Clone)]
pub struct StoreMetrics {
    pub status: StoreStatus,
    pub set_ops: u64,
    pub del_ops: u64,
    pub get_latency: LatencySnapshot,
    pub set_latency: LatencySnapshot,
}

struct ScanCursorEntry {
    db: usize,
    next_key: Vec<u8>,
    created_at: Instant,
}

struct ScanCursors {
    next_id: u64,
    entries: HashMap<u64, ScanCursorEntry>,
}

impl ScanCursors {
    fn new() -> Self {
        Self {
            next_id: 1,
            entries: HashMap::new(),
        }
    }

    fn take(&mut self, id: u64, db: usize) -> Option<Vec<u8>> {
        let entry = self.entries.remove(&id)?;
        if entry.db != db || entry.created_at.elapsed() > SCAN_CURSOR_TTL {
            return None;
        }
        Some(entry.next_key)
    }

    fn insert(&mut self, db: usize, next_key: Vec<u8>) -> u64 {
        let now = Instant::now();
        self.entries
            .retain(|_, v| now.duration_since(v.created_at) <= SCAN_CURSOR_TTL);
        if self.entries.len() >= MAX_SCAN_CURSORS {
            if let Some(oldest_id) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&oldest_id);
            }
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.entries.insert(
            id,
            ScanCursorEntry {
                db,
                next_key,
                created_at: now,
            },
        );
        id
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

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

struct DbTable {
    closed: bool,
    dbs: Vec<Option<DB>>,
}

pub struct Store {
    write_limiter: WriteLimiter,
    lifecycle: Arc<RwLock<DbTable>>,
    closing: Arc<AtomicBool>,
    block_cache: Cache,
    write_buffer_manager: WriteBufferManager,
    databases: usize,
    compaction_schedule: String,
    stripes: Box<[Mutex<()>; NUM_STRIPES]>,
    dir: PathBuf,
    tuning: RocksDBTuning,
    disk_state: Arc<Mutex<DiskState>>,
    disk_stop: Arc<DiskStopSignal>,
    disk_thread: Mutex<Option<JoinHandle<()>>>,
    compaction_thread: Mutex<Option<JoinHandle<()>>>,
    scan_cursors: Mutex<ScanCursors>,
    get_hits: AtomicU64,
    get_misses: AtomicU64,
    set_ops: AtomicU64,
    del_ops: AtomicU64,
    get_latency: LatencyHistogram,
    set_latency: LatencyHistogram,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreStatus {
    pub state: &'static str,
    pub databases: usize,
    pub active_databases: usize,
    pub db_keys: BTreeMap<String, u64>,
    pub keys_estimate: u64,
    pub live_data_bytes: u64,
    pub get_hits: u64,
    pub get_misses: u64,
    pub get_hit_ratio: f64,
    pub disk_watermark_level: &'static str,
    pub disk_usage_bytes: u64,
    pub disk_free_bytes: u64,
    pub disk_budget_bytes: u64,
    pub disk_usage_ratio: f64,
    pub disk_warn_watermark_bytes: u64,
    pub disk_slowdown_watermark_bytes: u64,
    pub disk_reject_watermark_bytes: u64,
    pub disk_reserve_bytes: u64,
    pub disk_sample_failed: bool,
    pub write_rate_bytes_sec: i64,
    pub rocksdb_compression: String,
    pub rocksdb_memtable_bytes: u64,
    pub rocksdb_immutable_memtables: u64,
    pub rocksdb_l0_files: String,
    pub rocksdb_pending_compaction_bytes: u64,
    pub rocksdb_num_running_compactions: u64,
    pub rocksdb_num_running_flushes: u64,
    pub rocksdb_background_errors: u64,
    pub rocksdb_oldest_sst_age_sec: i64,
    pub rocksdb_block_cache_bytes: u64,
    pub rocksdb_block_cache_usage_bytes: u64,
    pub rocksdb_write_buffer_bytes: u64,
    pub rocksdb_blob_files_enabled: bool,
    pub rocksdb_blob_gc_enabled: bool,
    pub rocksdb_total_blob_file_size_bytes: u64,
    pub rocksdb_compaction_schedule: String,
    pub max_key_bytes: usize,
    pub max_value_bytes: usize,
    pub max_ttl_seconds: u64,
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
        if opts.databases == 0 {
            opts.databases = DEFAULT_DATABASES;
        }
        if opts.databases > MAX_DATABASES {
            return Err(format!(
                "invalid databases: must be between 1 and {}",
                MAX_DATABASES
            ));
        }

        let base_dir = if dir.as_ref().as_os_str().is_empty() {
            PathBuf::from("data")
        } else {
            dir.as_ref().to_path_buf()
        };
        fs::create_dir_all(&base_dir).map_err(|e| e.to_string())?;

        let parsed_schedule = parse_compaction_schedule(&opts.compaction_schedule)?;
        let compaction_schedule_label = match parsed_schedule {
            Some((h, m)) => format!("{:02}:{:02}", h, m),
            None => "off".to_string(),
        };

        let mut tuning = match opts.tuning {
            Some(t) if !t.compression.is_empty() => t,
            _ => build_rocksdb_tuning(detect_resource_profile(&base_dir)),
        };
        // When a daily off-peak compaction schedule (e.g. 02:30) is active, disable RocksDB's
        // wall-clock-unaware periodic_compaction_seconds so full SST rewrites do not fire during
        // daytime traffic peaks. When schedule is "off", keep a 12h fallback for TTL reclamation.
        if parsed_schedule.is_some() {
            tuning.periodic_compaction_seconds = 0;
        } else if tuning.periodic_compaction_seconds <= 0 {
            tuning.periodic_compaction_seconds = 12 * 60 * 60;
        }
        // Background flush/compaction budget must exceed foreground write-rate-mib (at least 2x)
        // so sustained loads do not starve memtable flushes and trigger RocksDB Write Stalls.
        let min_bg_rate = (opts.write_rate_mib as u64)
            .saturating_mul(2)
            .saturating_mul(MIB)
            .min(256 * MIB);
        if tuning.rate_limiter_bytes_per_sec > 0 && tuning.rate_limiter_bytes_per_sec < min_bg_rate
        {
            tuning.rate_limiter_bytes_per_sec = min_bg_rate;
        }

        let db_root = base_dir.join("rocksdb");
        fs::create_dir_all(&db_root).map_err(|e| e.to_string())?;

        let block_cache = Cache::new_lru_cache(tuning.block_cache_size_bytes as usize);
        let total_wb_budget =
            (tuning.memory_budget_bytes.saturating_mul(20) / 100).max(64 * MIB) as usize;
        let write_buffer_manager =
            WriteBufferManager::new_write_buffer_manager(total_wb_budget, false);
        let databases = opts.databases;
        let mut dbs: Vec<Option<DB>> = (0..databases).map(|_| None).collect();

        // Always open db0 on startup; reopen any existing db<N> directories so persisted keys
        // remain immediately visible across restarts. Unopened DBs > 0 are opened lazily on write.
        for db_idx in 0..databases {
            let db_path = db_dir_path(&db_root, db_idx);
            if db_idx == 0 || db_path.is_dir() {
                fs::create_dir_all(&db_path).map_err(|e| e.to_string())?;
                let db_opts =
                    build_db_options(&tuning, &block_cache, &write_buffer_manager, databases);
                let db = DB::open(&db_opts, &db_path).map_err(|e| e.to_string())?;
                dbs[db_idx] = Some(db);
            }
        }

        let lifecycle = Arc::new(RwLock::new(DbTable { closed: false, dbs }));
        let closing = Arc::new(AtomicBool::new(false));

        let disk_state = Arc::new(Mutex::new(DiskState::default()));
        refresh_disk_usage(&db_root, &disk_state);

        let disk_stop = Arc::new(DiskStopSignal::new());
        let bg_dir = db_root.clone();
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

        let compaction_handle = if let Some((hour, minute)) = parsed_schedule {
            let sched_lifecycle = Arc::clone(&lifecycle);
            let sched_closing = Arc::clone(&closing);
            let sched_stop = Arc::clone(&disk_stop);
            let sched_label = compaction_schedule_label.clone();
            Some(
                thread::Builder::new()
                    .name("xrc-daily-compactor".to_string())
                    .spawn(move || {
                        run_daily_compaction_loop(
                            sched_lifecycle,
                            sched_closing,
                            sched_stop,
                            hour,
                            minute,
                            &sched_label,
                        );
                    })
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };

        let stripes: Vec<Mutex<()>> = (0..NUM_STRIPES).map(|_| Mutex::new(())).collect();
        let stripes: Box<[Mutex<()>; NUM_STRIPES]> = stripes
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());

        info!(
            dir = %db_root.display(),
            databases,
            compaction_schedule = %compaction_schedule_label,
            tuning = %tuning,
            "rocksdb store opened"
        );

        Ok(Self {
            write_limiter: WriteLimiter::new((opts.write_rate_mib as i64) * 1024 * 1024),
            lifecycle,
            closing,
            block_cache,
            write_buffer_manager,
            databases,
            compaction_schedule: compaction_schedule_label,
            stripes,
            dir: db_root,
            tuning,
            disk_state,
            disk_stop,
            disk_thread: Mutex::new(Some(handle)),
            compaction_thread: Mutex::new(compaction_handle),
            scan_cursors: Mutex::new(ScanCursors::new()),
            get_hits: AtomicU64::new(0),
            get_misses: AtomicU64::new(0),
            set_ops: AtomicU64::new(0),
            del_ops: AtomicU64::new(0),
            get_latency: LatencyHistogram::new(),
            set_latency: LatencyHistogram::new(),
        })
    }

    pub fn databases(&self) -> usize {
        self.databases
    }

    pub fn disk_budget_bytes(&self) -> u64 {
        self.tuning.disk_budget_bytes
    }

    pub fn validate_db(&self, db: usize) -> Result<(), String> {
        if db >= self.databases {
            return Err("ERR DB index is out of range".to_string());
        }
        Ok(())
    }

    fn ensure_db_open(&self, db_idx: usize) -> Result<(), String> {
        self.validate_db(db_idx)?;
        {
            let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
            if table.closed {
                return Err("ERR store closed".to_string());
            }
            if table.dbs[db_idx].is_some() {
                return Ok(());
            }
        }
        let mut table = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        if table.dbs[db_idx].is_some() {
            return Ok(());
        }
        let db_path = db_dir_path(&self.dir, db_idx);
        fs::create_dir_all(&db_path).map_err(|e| e.to_string())?;
        let db_opts = build_db_options(
            &self.tuning,
            &self.block_cache,
            &self.write_buffer_manager,
            self.databases,
        );
        let opened = DB::open(&db_opts, &db_path).map_err(|e| e.to_string())?;
        info!(db = db_idx, dir = %db_path.display(), "rocksdb database opened lazily");
        table.dbs[db_idx] = Some(opened);
        Ok(())
    }

    pub fn close(&self) -> Result<(), String> {
        self.closing.store(true, Ordering::SeqCst);
        self.disk_stop.signal();

        // Abort any in-flight scheduled background compaction before joining worker threads
        // so shutdown completes promptly without deadlocking on the lifecycle write lock.
        {
            let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
            for db in table.dbs.iter().flatten() {
                db.cancel_all_background_work(false);
            }
        }

        if let Some(handle) = self
            .compaction_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        if let Some(handle) = self
            .disk_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }

        let mut table = self.lifecycle.write().unwrap_or_else(|e| e.into_inner());
        table.closed = true;
        // Drop all DB handles cleanly.
        for slot in table.dbs.iter_mut() {
            let _ = slot.take();
        }
        self.scan_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }

    pub fn flush(&self) -> Result<(), String> {
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let mut fopts = FlushOptions::default();
        fopts.set_wait(true);
        for db in table.dbs.iter().flatten() {
            db.flush_opt(&fopts).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn compact_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<(), String> {
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        for db in table.dbs.iter().flatten() {
            db.compact_range(start, end);
            if rocks_property_int(db, "rocksdb.background-errors") != 0 {
                return Err("ERR rocksdb background error".to_string());
            }
        }
        Ok(())
    }

    pub fn set(
        &self,
        key: &[u8],
        value: &[u8],
        opts: SetOptions,
    ) -> Result<(Option<Vec<u8>>, bool), String> {
        self.set_in_db(0, key, value, opts)
    }

    pub fn set_in_db(
        &self,
        db_idx: usize,
        key: &[u8],
        value: &[u8],
        mut opts: SetOptions,
    ) -> Result<(Option<Vec<u8>>, bool), String> {
        let started = Instant::now();
        self.validate_db(db_idx)?;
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
        self.ensure_db_open(db_idx)?;

        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let db = table.dbs[db_idx]
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let _lock = self.lock_keys_in_db(db_idx, &[key]);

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
            self.set_ops.fetch_add(1, Ordering::Relaxed);
            self.set_latency.observe(started.elapsed());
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
        self.set_ops.fetch_add(1, Ordering::Relaxed);
        self.set_latency.observe(started.elapsed());
        Ok((existing.map(|r| r.value), true))
    }

    pub fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.get_with_error_in_db(0, key).ok().flatten()
    }

    pub fn get_in_db(&self, db_idx: usize, key: &[u8]) -> Option<Vec<u8>> {
        self.get_with_error_in_db(db_idx, key).ok().flatten()
    }

    pub fn get_with_error(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.get_with_error_in_db(0, key)
    }

    pub fn get_with_error_in_db(
        &self,
        db_idx: usize,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        let started = Instant::now();
        self.validate_db(db_idx)?;
        validate_key_value(key, &[])?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            self.get_misses.fetch_add(1, Ordering::Relaxed);
            self.get_latency.observe(started.elapsed());
            return Ok(None);
        };
        let val = get_live_record(db, key, now_unix_ms())?.map(|r| r.value);
        if val.is_some() {
            self.get_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.get_misses.fetch_add(1, Ordering::Relaxed);
        }
        self.get_latency.observe(started.elapsed());
        Ok(val)
    }

    pub fn get_del_in_db(&self, db_idx: usize, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        let started = Instant::now();
        self.validate_db(db_idx)?;
        validate_key_value(key, &[])?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            self.get_misses.fetch_add(1, Ordering::Relaxed);
            self.get_latency.observe(started.elapsed());
            return Ok(None);
        };
        let _lock = self.lock_keys_in_db(db_idx, &[key]);
        let Some(rec) = get_live_record(db, key, now_unix_ms())? else {
            self.get_misses.fetch_add(1, Ordering::Relaxed);
            self.get_latency.observe(started.elapsed());
            return Ok(None);
        };
        delete_raw(db, key)?;
        self.get_hits.fetch_add(1, Ordering::Relaxed);
        self.del_ops.fetch_add(1, Ordering::Relaxed);
        self.get_latency.observe(started.elapsed());
        Ok(Some(rec.value))
    }

    pub fn get_ex_in_db(
        &self,
        db_idx: usize,
        key: &[u8],
        new_ttl: Option<Duration>,
    ) -> Result<Option<Vec<u8>>, String> {
        let Some(ttl) = new_ttl else {
            return self.get_with_error_in_db(db_idx, key);
        };
        let started = Instant::now();
        self.validate_db(db_idx)?;
        validate_key_value(key, &[])?;
        validate_ttl(ttl)?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            self.get_misses.fetch_add(1, Ordering::Relaxed);
            self.get_latency.observe(started.elapsed());
            return Ok(None);
        };
        let _lock = self.lock_keys_in_db(db_idx, &[key]);
        let now_ms = now_unix_ms();
        let Some(rec) = get_live_record(db, key, now_ms)? else {
            self.get_misses.fetch_add(1, Ordering::Relaxed);
            self.get_latency.observe(started.elapsed());
            return Ok(None);
        };
        let charged = key.len() + rec.value.len() + ENCODED_HEADER_BYTES;
        self.write_limiter.wait(charged as i64)?;
        self.ensure_disk_write_allowed()?;
        let expires_at = now_ms.saturating_add(ttl.as_millis() as i64);
        put_raw(db, key, &encode_value(&rec.value, expires_at))?;
        self.get_hits.fetch_add(1, Ordering::Relaxed);
        self.set_ops.fetch_add(1, Ordering::Relaxed);
        self.get_latency.observe(started.elapsed());
        Ok(Some(rec.value))
    }

    pub fn mget(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>, String> {
        self.mget_in_db(0, keys)
    }

    pub fn mget_in_db(
        &self,
        db_idx: usize,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        self.validate_db(db_idx)?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            for key in keys {
                validate_key_value(key, &[])?;
            }
            if !keys.is_empty() {
                self.get_misses
                    .fetch_add(keys.len() as u64, Ordering::Relaxed);
            }
            return Ok(vec![None; keys.len()]);
        };
        let _lock = self.lock_keys_in_db(db_idx, keys);

        let now_ms = now_unix_ms();
        let mut results = Vec::with_capacity(keys.len());
        let mut total = 0usize;
        let mut hits = 0u64;
        let mut misses = 0u64;
        for key in keys {
            if let Some(rec) = get_live_record(db, key, now_ms)? {
                total = total.saturating_add(rec.value.len());
                if total > 16 * 1024 * 1024 {
                    return Err("ERR MGET response exceeds 16MiB".to_string());
                }
                hits += 1;
                results.push(Some(rec.value));
            } else {
                misses += 1;
                results.push(None);
            }
        }
        if hits > 0 {
            self.get_hits.fetch_add(hits, Ordering::Relaxed);
        }
        if misses > 0 {
            self.get_misses.fetch_add(misses, Ordering::Relaxed);
        }
        Ok(results)
    }

    pub fn mset(&self, pairs: &[(&[u8], &[u8])]) -> Result<(), String> {
        self.mset_in_db(0, pairs)
    }

    pub fn mset_in_db(&self, db_idx: usize, pairs: &[(&[u8], &[u8])]) -> Result<(), String> {
        self.validate_db(db_idx)?;
        let mut total_bytes: i64 = 0;
        for (key, value) in pairs {
            validate_key_value(key, value)?;
            total_bytes += (key.len() + value.len() + ENCODED_HEADER_BYTES) as i64;
        }
        self.write_limiter.wait(total_bytes)?;
        self.ensure_db_open(db_idx)?;

        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let db = table.dbs[db_idx]
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;
        let keys: Vec<&[u8]> = pairs.iter().map(|(k, _)| *k).collect();
        let _lock = self.lock_keys_in_db(db_idx, &keys);

        self.ensure_disk_write_allowed()?;

        let mut batch = WriteBatch::default();
        let expires_at = now_unix_ms().saturating_add(MAX_TTL.as_millis() as i64);
        for (key, value) in pairs {
            batch.put(key, encode_value(value, expires_at));
        }

        let write_opts = make_write_options();
        db.write_opt(batch, &write_opts)
            .map_err(|e| e.to_string())?;
        if !pairs.is_empty() {
            self.set_ops
                .fetch_add(pairs.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn del(&self, keys: &[&[u8]]) -> Result<i64, String> {
        self.del_in_db(0, keys)
    }

    pub fn del_in_db(&self, db_idx: usize, keys: &[&[u8]]) -> Result<i64, String> {
        self.validate_db(db_idx)?;
        // DEL is kept as a recovery path under disk pressure and bypasses write-rate limiting.
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            for key in keys {
                validate_key_value(key, &[])?;
            }
            return Ok(0);
        };
        let _lock = self.lock_keys_in_db(db_idx, keys);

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
        if removed > 0 {
            self.del_ops.fetch_add(removed as u64, Ordering::Relaxed);
        }
        Ok(removed)
    }

    pub fn exists(&self, keys: &[&[u8]]) -> i64 {
        self.exists_with_error_in_db(0, keys).unwrap_or(0)
    }

    pub fn exists_with_error(&self, keys: &[&[u8]]) -> Result<i64, String> {
        self.exists_with_error_in_db(0, keys)
    }

    pub fn exists_with_error_in_db(&self, db_idx: usize, keys: &[&[u8]]) -> Result<i64, String> {
        self.validate_db(db_idx)?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            for key in keys {
                validate_key_value(key, &[])?;
            }
            return Ok(0);
        };
        let _lock = self.lock_keys_in_db(db_idx, keys);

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
        self.expire_in_db(0, key, ttl)
    }

    pub fn expire_in_db(&self, db_idx: usize, key: &[u8], ttl: Duration) -> Result<bool, String> {
        self.validate_db(db_idx)?;
        validate_key_value(key, &[])?;
        validate_ttl(ttl)?;

        if ttl.is_zero() {
            let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
            if table.closed {
                return Err("ERR store closed".to_string());
            }
            let Some(db) = table.dbs[db_idx].as_ref() else {
                return Ok(false);
            };
            let _lock = self.lock_keys_in_db(db_idx, &[key]);
            if get_live_record(db, key, now_unix_ms())?.is_none() {
                return Ok(false);
            }
            delete_raw(db, key)?;
            return Ok(true);
        }

        // Observe current value size before sleeping on write_limiter so we charge the actual
        // record size instead of the 5MiB worst case, and never sleep while holding a stripe lock.
        let mut charged = {
            let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
            if table.closed {
                return Err("ERR store closed".to_string());
            }
            let Some(db) = table.dbs[db_idx].as_ref() else {
                return Ok(false);
            };
            let Some(rec) = get_live_record(db, key, now_unix_ms())? else {
                return Ok(false);
            };
            key.len() + rec.value.len() + ENCODED_HEADER_BYTES
        };
        self.write_limiter.wait(charged as i64)?;

        loop {
            let needed = {
                let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
                if table.closed {
                    return Err("ERR store closed".to_string());
                }
                let Some(db) = table.dbs[db_idx].as_ref() else {
                    return Ok(false);
                };
                let _lock = self.lock_keys_in_db(db_idx, &[key]);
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
        self.ttl_with_error_in_db(0, key)
            .unwrap_or((Duration::ZERO, false, false))
    }

    pub fn ttl_with_error(&self, key: &[u8]) -> Result<(Duration, bool, bool), String> {
        self.ttl_with_error_in_db(0, key)
    }

    pub fn ttl_with_error_in_db(
        &self,
        db_idx: usize,
        key: &[u8],
    ) -> Result<(Duration, bool, bool), String> {
        self.validate_db(db_idx)?;
        validate_key_value(key, &[])?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            return Ok((Duration::ZERO, false, false));
        };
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
        self.incr_by_in_db(0, key, delta)
    }

    pub fn incr_by_in_db(&self, db_idx: usize, key: &[u8], delta: i64) -> Result<i64, String> {
        self.validate_db(db_idx)?;
        validate_key_value(key, &[])?;
        self.write_limiter
            .wait((key.len() + 20 + ENCODED_HEADER_BYTES) as i64)?;
        self.ensure_db_open(db_idx)?;

        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let db = table.dbs[db_idx]
            .as_ref()
            .ok_or_else(|| "ERR store closed".to_string())?;

        let _lock = self.lock_keys_in_db(db_idx, &[key]);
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
        self.dbsize_in_db(0)
    }

    pub fn dbsize_in_db(&self, db_idx: usize) -> i64 {
        if db_idx >= self.databases {
            return 0;
        }
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return 0;
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            return 0;
        };
        rocks_property_int(db, "rocksdb.estimate-num-keys") as i64
    }

    pub fn strlen_in_db(&self, db_idx: usize, key: &[u8]) -> Result<i64, String> {
        self.validate_db(db_idx)?;
        validate_key_value(key, &[])?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            return Ok(0);
        };
        let read_opts = ReadOptions::default();
        let Some(encoded) = db.get_opt(key, &read_opts).map_err(|e| e.to_string())? else {
            return Ok(0);
        };
        match live_encoded_len(&encoded, now_unix_ms())? {
            Some(len) => Ok(len as i64),
            None => Ok(0),
        }
    }

    pub fn scan_in_db(
        &self,
        db_idx: usize,
        cursor: u64,
        pattern: Option<&[u8]>,
        count: usize,
    ) -> Result<(u64, Vec<Vec<u8>>), String> {
        self.validate_db(db_idx)?;
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }
        let Some(db) = table.dbs[db_idx].as_ref() else {
            return Ok((0, Vec::new()));
        };

        let limit = count.clamp(1, MAX_SCAN_COUNT);
        let max_examined = limit.saturating_mul(20).clamp(200, 10_000);
        let prefix = pattern.map(literal_prefix).unwrap_or_default();

        let start_key: Option<Vec<u8>> = if cursor == 0 {
            if prefix.is_empty() {
                None
            } else {
                Some(prefix.clone())
            }
        } else {
            let mut cursors = self.scan_cursors.lock().unwrap_or_else(|e| e.into_inner());
            match cursors.take(cursor, db_idx) {
                Some(k) => Some(k),
                None => return Ok((0, Vec::new())),
            }
        };

        let mut read_opts = ReadOptions::default();
        // Avoid polluting hot Block Cache during administrative/DMS key scans.
        read_opts.fill_cache(false);
        let mode = match start_key.as_deref() {
            Some(k) => IteratorMode::From(k, Direction::Forward),
            None => IteratorMode::Start,
        };

        let now_ms = now_unix_ms();
        let mut results = Vec::with_capacity(limit.min(128));
        let mut examined = 0usize;
        let mut next_cursor = 0u64;

        for item in db.iterator_opt(mode, read_opts) {
            let (key, val) = item.map_err(|e| e.to_string())?;
            if !prefix.is_empty() && !key.starts_with(&prefix) {
                break;
            }
            if results.len() >= limit || examined >= max_examined {
                let mut cursors = self.scan_cursors.lock().unwrap_or_else(|e| e.into_inner());
                next_cursor = cursors.insert(db_idx, key.to_vec());
                break;
            }
            examined += 1;
            if live_encoded_len(&val, now_ms).ok().flatten().is_none() {
                continue;
            }
            if let Some(pat) = pattern {
                if !glob_match(pat, &key) {
                    continue;
                }
            }
            results.push(key.to_vec());
        }

        Ok((next_cursor, results))
    }

    pub fn status(&self) -> Result<StoreStatus, String> {
        let table = self.lifecycle.read().unwrap_or_else(|e| e.into_inner());
        if table.closed {
            return Err("ERR store closed".to_string());
        }

        let mut active_databases = 0usize;
        let mut db_keys = BTreeMap::new();
        let mut keys_estimate = 0u64;
        let mut live_data_bytes = 0u64;
        let mut pending_compaction = 0u64;
        let mut memtable_bytes = 0u64;
        let mut immutable_memtables = 0u64;
        let mut l0_files_total = 0u64;
        let mut running_compactions = 0u64;
        let mut running_flushes = 0u64;
        let mut background_errors = 0u64;
        let mut block_cache_usage = 0u64;
        let mut total_blob_file_size = 0u64;

        for (idx, slot) in table.dbs.iter().enumerate() {
            let Some(db) = slot.as_ref() else {
                continue;
            };
            active_databases += 1;
            let k = rocks_property_int(db, "rocksdb.estimate-num-keys");
            db_keys.insert(format!("db{}", idx), k);
            keys_estimate = keys_estimate.saturating_add(k);
            live_data_bytes = live_data_bytes
                .saturating_add(rocks_property_int(db, "rocksdb.estimate-live-data-size"));
            pending_compaction = pending_compaction.saturating_add(rocks_property_int(
                db,
                "rocksdb.estimate-pending-compaction-bytes",
            ));
            memtable_bytes = memtable_bytes
                .saturating_add(rocks_property_int(db, "rocksdb.cur-size-all-mem-tables"));
            immutable_memtables = immutable_memtables
                .saturating_add(rocks_property_int(db, "rocksdb.num-immutable-mem-table"));
            l0_files_total = l0_files_total
                .saturating_add(rocks_property_int(db, "rocksdb.num-files-at-level0"));
            running_compactions = running_compactions
                .saturating_add(rocks_property_int(db, "rocksdb.num-running-compactions"));
            running_flushes = running_flushes
                .saturating_add(rocks_property_int(db, "rocksdb.num-running-flushes"));
            background_errors = background_errors
                .saturating_add(rocks_property_int(db, "rocksdb.background-errors"));
            // All DBs share a single LRU block_cache, so take max instead of summing across DBs
            // to avoid double-counting when multiple DBs are active.
            block_cache_usage =
                block_cache_usage.max(rocks_property_int(db, "rocksdb.block-cache-usage"));
            total_blob_file_size = total_blob_file_size
                .saturating_add(rocks_property_int(db, "rocksdb.total-blob-file-size"));
        }

        let (usage, free, failed, oldest_sst_age) = {
            let ds = self.disk_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                ds.cached_usage_bytes,
                ds.cached_free_bytes,
                ds.sample_failed,
                ds.oldest_sst_age_seconds,
            )
        };
        let (_, wm_raw) = self.current_disk_watermark();
        let disk_watermark_level = if wm_raw.is_empty() { "normal" } else { wm_raw };

        let get_hits = self.get_hits.load(Ordering::Relaxed);
        let get_misses = self.get_misses.load(Ordering::Relaxed);
        let total_gets = get_hits.saturating_add(get_misses);
        let get_hit_ratio = if total_gets == 0 {
            0.0
        } else {
            (get_hits as f64) / (total_gets as f64)
        };
        let disk_usage_ratio = if self.tuning.disk_budget_bytes == 0 {
            0.0
        } else {
            (usage as f64) / (self.tuning.disk_budget_bytes as f64)
        };

        Ok(StoreStatus {
            state: "ok",
            databases: self.databases,
            active_databases,
            db_keys,
            keys_estimate,
            live_data_bytes,
            get_hits,
            get_misses,
            get_hit_ratio,
            disk_watermark_level,
            disk_usage_bytes: usage,
            disk_free_bytes: free,
            disk_budget_bytes: self.tuning.disk_budget_bytes,
            disk_usage_ratio,
            disk_warn_watermark_bytes: self.tuning.disk_warn_watermark_bytes,
            disk_slowdown_watermark_bytes: self.tuning.disk_slowdown_watermark_bytes,
            disk_reject_watermark_bytes: self.tuning.disk_reject_watermark_bytes,
            disk_reserve_bytes: self.tuning.disk_reserve_bytes,
            disk_sample_failed: failed,
            write_rate_bytes_sec: self.write_limiter.bytes_per_second(),
            rocksdb_compression: self.tuning.compression.clone(),
            rocksdb_memtable_bytes: memtable_bytes,
            rocksdb_immutable_memtables: immutable_memtables,
            rocksdb_l0_files: l0_files_total.to_string(),
            rocksdb_pending_compaction_bytes: pending_compaction,
            rocksdb_num_running_compactions: running_compactions,
            rocksdb_num_running_flushes: running_flushes,
            rocksdb_background_errors: background_errors,
            rocksdb_oldest_sst_age_sec: oldest_sst_age,
            rocksdb_block_cache_bytes: self.tuning.block_cache_size_bytes,
            rocksdb_block_cache_usage_bytes: block_cache_usage,
            rocksdb_write_buffer_bytes: self.tuning.write_buffer_size_bytes,
            rocksdb_blob_files_enabled: self.tuning.enable_blob_files,
            rocksdb_blob_gc_enabled: self.tuning.enable_blob_garbage_collection,
            rocksdb_total_blob_file_size_bytes: total_blob_file_size,
            rocksdb_compaction_schedule: self.compaction_schedule.clone(),
            max_key_bytes: MAX_KEY_BYTES,
            max_value_bytes: MAX_VALUE_BYTES,
            max_ttl_seconds: MAX_TTL.as_secs(),
        })
    }

    pub fn metrics(&self) -> Result<StoreMetrics, String> {
        let status = self.status()?;
        Ok(StoreMetrics {
            status,
            set_ops: self.set_ops.load(Ordering::Relaxed),
            del_ops: self.del_ops.load(Ordering::Relaxed),
            get_latency: self.get_latency.snapshot(),
            set_latency: self.set_latency.snapshot(),
        })
    }

    pub fn stats(&self) -> BTreeMap<String, String> {
        let Ok(st) = self.status() else {
            return BTreeMap::new();
        };

        let mut map = BTreeMap::new();
        map.insert("databases".to_string(), st.databases.to_string());
        map.insert(
            "active_databases".to_string(),
            st.active_databases.to_string(),
        );
        map.insert("get_hits".to_string(), st.get_hits.to_string());
        map.insert("get_misses".to_string(), st.get_misses.to_string());
        map.insert(
            "get_hit_ratio".to_string(),
            format!("{:.4}", st.get_hit_ratio),
        );
        map.insert(
            "disk_watermark_level".to_string(),
            st.disk_watermark_level.to_string(),
        );
        map.insert(
            "write_rate_bytes_sec".to_string(),
            st.write_rate_bytes_sec.to_string(),
        );
        map.insert(
            "disk_usage_bytes".to_string(),
            st.disk_usage_bytes.to_string(),
        );
        map.insert(
            "disk_free_bytes".to_string(),
            st.disk_free_bytes.to_string(),
        );
        map.insert(
            "disk_reserve_bytes".to_string(),
            st.disk_reserve_bytes.to_string(),
        );
        map.insert(
            "disk_sample_failed".to_string(),
            st.disk_sample_failed.to_string(),
        );
        map.insert(
            "rocksdb_oldest_sst_age_sec".to_string(),
            st.rocksdb_oldest_sst_age_sec.to_string(),
        );
        map.insert(
            "rocksdb_background_errors".to_string(),
            st.rocksdb_background_errors.to_string(),
        );
        map.insert(
            "rocksdb_immutable_memtables".to_string(),
            st.rocksdb_immutable_memtables.to_string(),
        );
        map.insert(
            "rocksdb_num_running_compactions".to_string(),
            st.rocksdb_num_running_compactions.to_string(),
        );
        map.insert(
            "rocksdb_num_running_flushes".to_string(),
            st.rocksdb_num_running_flushes.to_string(),
        );
        map.insert(
            "rocksdb_memtable_bytes".to_string(),
            st.rocksdb_memtable_bytes.to_string(),
        );
        map.insert("rocksdb_l0_files".to_string(), st.rocksdb_l0_files);
        map.insert("keys".to_string(), st.keys_estimate.to_string());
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
            st.live_data_bytes.to_string(),
        );
        map.insert(
            "rocksdb_pending_compaction_bytes".to_string(),
            st.rocksdb_pending_compaction_bytes.to_string(),
        );
        map.insert(
            "rocksdb_auto_tuned".to_string(),
            self.tuning.auto_tuned.to_string(),
        );
        map.insert("rocksdb_compression".to_string(), st.rocksdb_compression);
        map.insert(
            "rocksdb_disk_budget_bytes".to_string(),
            st.disk_budget_bytes.to_string(),
        );
        map.insert(
            "rocksdb_memory_budget_bytes".to_string(),
            self.tuning.memory_budget_bytes.to_string(),
        );
        map.insert(
            "rocksdb_block_cache_bytes".to_string(),
            st.rocksdb_block_cache_bytes.to_string(),
        );
        map.insert(
            "rocksdb_block_cache_usage_bytes".to_string(),
            st.rocksdb_block_cache_usage_bytes.to_string(),
        );
        map.insert(
            "rocksdb_write_buffer_bytes".to_string(),
            st.rocksdb_write_buffer_bytes.to_string(),
        );
        map.insert(
            "rocksdb_target_file_size_bytes".to_string(),
            self.tuning.target_file_size_base_bytes.to_string(),
        );
        map.insert(
            "rocksdb_blob_files_enabled".to_string(),
            st.rocksdb_blob_files_enabled.to_string(),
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
            st.rocksdb_blob_gc_enabled.to_string(),
        );
        map.insert(
            "rocksdb_total_blob_file_size_bytes".to_string(),
            st.rocksdb_total_blob_file_size_bytes.to_string(),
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
            "rocksdb_compaction_schedule".to_string(),
            st.rocksdb_compaction_schedule,
        );
        map.insert(
            "disk_warn_watermark_bytes".to_string(),
            st.disk_warn_watermark_bytes.to_string(),
        );
        map.insert(
            "disk_slowdown_watermark_bytes".to_string(),
            st.disk_slowdown_watermark_bytes.to_string(),
        );
        map.insert(
            "disk_reject_watermark_bytes".to_string(),
            st.disk_reject_watermark_bytes.to_string(),
        );
        map
    }

    fn lock_keys_in_db<'a>(&'a self, db_idx: usize, keys: &[&[u8]]) -> StripeGuards<'a> {
        let mut used = [false; NUM_STRIPES];
        let seed = 2_166_136_261u32 ^ (db_idx as u32).wrapping_mul(16_777_619);
        for key in keys {
            let mut hash: u32 = seed;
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

fn db_dir_path(db_root: &Path, db_idx: usize) -> PathBuf {
    db_root.join(format!("db{}", db_idx))
}

fn next_scheduled_local_run(
    now: DateTime<Local>,
    hour: u32,
    minute: u32,
    last_run_date: Option<NaiveDate>,
) -> DateTime<Local> {
    let target_time = NaiveTime::from_hms_opt(hour, minute, 0).expect("validated HH:MM");
    let today = now.date_naive();
    let resolve_day = |date: NaiveDate| -> Option<DateTime<Local>> {
        let naive = date.and_time(target_time);
        Local.from_local_datetime(&naive).earliest()
    };

    if last_run_date != Some(today) {
        if let Some(today_dt) = resolve_day(today) {
            if today_dt > now {
                return today_dt;
            }
            // If we woke up right inside the scheduled minute and haven't run today yet, run now.
            if now.signed_duration_since(today_dt) < chrono::Duration::minutes(1) {
                return now;
            }
        }
    }

    if let Some(tomorrow) = today.checked_add_days(Days::new(1)) {
        if let Some(tomorrow_dt) = resolve_day(tomorrow) {
            return tomorrow_dt;
        }
    }
    now + chrono::Duration::hours(24)
}

fn run_daily_compaction_loop(
    lifecycle: Arc<RwLock<DbTable>>,
    closing: Arc<AtomicBool>,
    stop: Arc<DiskStopSignal>,
    hour: u32,
    minute: u32,
    schedule_label: &str,
) {
    let mut last_run_date: Option<NaiveDate> = None;

    loop {
        if closing.load(Ordering::SeqCst) {
            break;
        }

        let now = Local::now();
        let next_run = next_scheduled_local_run(now, hour, minute, last_run_date);
        let remaining = next_run
            .signed_duration_since(now)
            .to_std()
            .unwrap_or(Duration::ZERO);

        if !remaining.is_zero() {
            // Re-check wall clock every 60s so NTP adjustments or DST changes stay accurate,
            // while still waking up immediately on Store::close().
            if stop.wait_timeout(remaining.min(Duration::from_secs(60))) {
                break;
            }
            continue;
        }

        last_run_date = Some(now.date_naive());
        let started = Instant::now();
        info!(
            schedule = schedule_label,
            "starting scheduled daily rocksdb compaction"
        );

        let mut compacted_dbs = 0usize;
        let db_count = {
            let table = lifecycle.read().unwrap_or_else(|e| e.into_inner());
            if table.closed {
                break;
            }
            table.dbs.len()
        };

        for db_idx in 0..db_count {
            if closing.load(Ordering::SeqCst) {
                break;
            }
            let table = lifecycle.read().unwrap_or_else(|e| e.into_inner());
            if table.closed {
                break;
            }
            let Some(db) = table.dbs[db_idx].as_ref() else {
                continue;
            };
            let db_started = Instant::now();
            let mut copts = CompactOptions::default();
            copts.set_bottommost_level_compaction(BottommostLevelCompaction::ForceOptimized);
            db.compact_range_opt(None::<&[u8]>, None::<&[u8]>, &copts);
            compacted_dbs += 1;
            let bg_errors = rocks_property_int(db, "rocksdb.background-errors");
            if bg_errors != 0 {
                warn!(
                    db = db_idx,
                    background_errors = bg_errors,
                    elapsed_ms = db_started.elapsed().as_millis() as u64,
                    "scheduled compaction finished with rocksdb background errors"
                );
            } else {
                info!(
                    db = db_idx,
                    elapsed_ms = db_started.elapsed().as_millis() as u64,
                    "scheduled rocksdb compaction completed for db"
                );
            }
        }

        info!(
            schedule = schedule_label,
            compacted_dbs,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "scheduled daily rocksdb compaction finished"
        );
    }
}

fn build_db_options(
    tuning: &RocksDBTuning,
    cache: &Cache,
    write_buffer_manager: &WriteBufferManager,
    databases: usize,
) -> Options {
    let mut db_opts = Options::default();
    db_opts.create_if_missing(true);

    // Keep plenty of SST/Blob file descriptors cached open so large 10-80GiB cold-read
    // datasets avoid repeated open()/close() and index reloads on every point lookup.
    let per_db_max_open_files = if databases > 1 {
        (4096 / databases.clamp(1, 8) as i32).clamp(512, 2048)
    } else {
        2048
    };

    // Apply broad RocksDB presets first, then apply XRocksCache's explicit auto-tuned values.
    db_opts.optimize_for_point_lookup(tuning.block_cache_size_bytes / MIB);
    db_opts.optimize_level_style_compaction(
        (tuning.write_buffer_size_bytes * tuning.max_write_buffer_number as u64) as usize,
    );

    let mut table_opts = BlockBasedOptions::default();
    table_opts.set_block_cache(cache);
    table_opts.set_cache_index_and_filter_blocks(true);
    table_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
    table_opts.set_bloom_filter(10.0, false);
    db_opts.set_block_based_table_factory(&table_opts);

    // Share one WriteBufferManager across all DBs so a single active DB can use the full
    // per-DB memtable size while multi-DB concurrent writes remain globally bounded by RAM.
    db_opts.set_write_buffer_manager(write_buffer_manager);

    db_opts.set_max_open_files(per_db_max_open_files);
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
            db_opts.set_blob_gc_force_threshold(0.75);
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

    db_opts
}

fn make_write_options() -> WriteOptions {
    // Allow RocksDB to apply smooth brief backpressure during transient memtable flush/L0 pacing
    // instead of immediately failing client writes with `Status::Incomplete("Write stall")`.
    // Foreground write speed and disk safety remain strictly bounded by WriteLimiter and watermarks.
    WriteOptions::default()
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

/// Returns `Ok(Some(value_len))` if `encoded` is a valid, non-expired record,
/// `Ok(None)` if expired, or `Err` on record header corruption.
fn live_encoded_len(encoded: &[u8], now_ms: i64) -> Result<Option<usize>, String> {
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
        return Ok(None);
    }
    Ok(Some(value_len))
}

/// Redis-compatible glob pattern matcher supporting `*`, `?`, `[abc]`, `[a-z]`, `[^a-z]`, and `\x`.
pub fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pattern.len() && pattern[pi] == b'*' {
            while pi < pattern.len() && pattern[pi] == b'*' {
                pi += 1;
            }
            if pi == pattern.len() {
                return true;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if let Some(next_pi) = match_glob_token(pattern, pi, text[ti]) {
            pi = next_pi;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }

    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn match_glob_token(pattern: &[u8], pi: usize, ch: u8) -> Option<usize> {
    if pi >= pattern.len() {
        return None;
    }
    match pattern[pi] {
        b'?' => Some(pi + 1),
        b'\\' => {
            if pi + 1 < pattern.len() {
                (pattern[pi + 1] == ch).then_some(pi + 2)
            } else {
                (ch == b'\\').then_some(pi + 1)
            }
        }
        b'[' => {
            let mut i = pi + 1;
            let negated = if i < pattern.len() && pattern[i] == b'^' {
                i += 1;
                true
            } else {
                false
            };
            let mut matched = false;
            let start_i = i;
            while i < pattern.len() {
                if pattern[i] == b']' && i > start_i {
                    return if matched != negated {
                        Some(i + 1)
                    } else {
                        None
                    };
                }
                let c = if pattern[i] == b'\\' && i + 1 < pattern.len() {
                    i += 1;
                    pattern[i]
                } else {
                    pattern[i]
                };
                if i + 2 < pattern.len() && pattern[i + 1] == b'-' && pattern[i + 2] != b']' {
                    let end_c = if pattern[i + 2] == b'\\' && i + 3 < pattern.len() {
                        i += 3;
                        pattern[i]
                    } else {
                        i += 2;
                        pattern[i]
                    };
                    let (lo, hi) = if c <= end_c { (c, end_c) } else { (end_c, c) };
                    if ch >= lo && ch <= hi {
                        matched = true;
                    }
                } else if c == ch {
                    matched = true;
                }
                i += 1;
            }
            // Unclosed '[' falls back to literal '[' match.
            (ch == b'[').then_some(pi + 1)
        }
        lit => (lit == ch).then_some(pi + 1),
    }
}

fn literal_prefix(pattern: &[u8]) -> Vec<u8> {
    let mut prefix = Vec::new();
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            b'*' | b'?' | b'[' => break,
            b'\\' => {
                if i + 1 < pattern.len() {
                    prefix.push(pattern[i + 1]);
                    i += 2;
                } else {
                    prefix.push(b'\\');
                    i += 1;
                }
            }
            b => {
                prefix.push(b);
                i += 1;
            }
        }
    }
    prefix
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

    #[test]
    fn test_daily_compaction_schedule_calculation_and_store_modes() {
        let day = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let make_local = |d: NaiveDate, h: u32, m: u32, s: u32| {
            let naive = d.and_time(NaiveTime::from_hms_opt(h, m, s).unwrap());
            Local.from_local_datetime(&naive).earliest().unwrap()
        };

        // Before 02:30 -> schedules today 02:30:00.
        let before = make_local(day, 1, 15, 0);
        let next1 = next_scheduled_local_run(before, 2, 30, None);
        assert_eq!(next1, make_local(day, 2, 30, 0));

        // Inside the 02:30 minute and not yet run today -> runs immediately.
        let at_window = make_local(day, 2, 30, 12);
        let next2 = next_scheduled_local_run(at_window, 2, 30, None);
        assert_eq!(next2, at_window);

        // Already ran today -> schedules tomorrow 02:30:00.
        let next3 = next_scheduled_local_run(at_window, 2, 30, Some(day));
        let tomorrow = day.checked_add_days(Days::new(1)).unwrap();
        assert_eq!(next3, make_local(tomorrow, 2, 30, 0));

        // Past 02:31 -> schedules tomorrow 02:30:00.
        let after = make_local(day, 14, 0, 0);
        let next4 = next_scheduled_local_run(after, 2, 30, None);
        assert_eq!(next4, make_local(tomorrow, 2, 30, 0));

        // Scheduled mode disables RocksDB wall-clock-unaware periodic compaction (0).
        let dir_sched = tempfile::tempdir().unwrap();
        let store_sched = Store::open_with_options(
            dir_sched.path(),
            StoreOptions {
                compaction_schedule: "02:30".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let stats_sched = store_sched.stats();
        assert_eq!(
            stats_sched
                .get("rocksdb_compaction_schedule")
                .map(String::as_str),
            Some("02:30")
        );
        assert_eq!(
            stats_sched
                .get("rocksdb_periodic_compaction_sec")
                .map(String::as_str),
            Some("0")
        );
        store_sched.close().unwrap();

        // Off mode falls back to 12h (43200s) periodic compaction.
        let dir_off = tempfile::tempdir().unwrap();
        let store_off = Store::open_with_options(
            dir_off.path(),
            StoreOptions {
                compaction_schedule: "off".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let stats_off = store_off.stats();
        assert_eq!(
            stats_off
                .get("rocksdb_compaction_schedule")
                .map(String::as_str),
            Some("off")
        );
        assert_eq!(
            stats_off
                .get("rocksdb_periodic_compaction_sec")
                .map(String::as_str),
            Some("43200")
        );
        store_off.close().unwrap();
    }
}
