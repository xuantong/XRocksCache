use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rand::rngs::StdRng;
use rand::{Rng, RngCore, SeedableRng};
use serde::Serialize;

const TOOL_VERSION: &str = "0.2.0-rust";
const HISTOGRAM_BUCKETS: usize = 64 * 64;

#[derive(Clone)]
struct CommonOptions {
    addr: String,
    password: String,
    db: usize,
    prefix: String,
    key_width: usize,
    start_key: i64,
    keys: i64,
    dataset_size: String,
    value_size: String,
    value_pattern: String,
    value_pool: usize,
    seed: u64,
    clients: usize,
    timeout: Duration,
    ttl: Duration,
    output: String,
}

impl Default for CommonOptions {
    fn default() -> Self {
        Self {
            addr: "127.0.0.1:6666".to_string(),
            password: env::var("XRC_PASSWORD").unwrap_or_default(),
            db: 0,
            prefix: "xrc:".to_string(),
            key_width: 12,
            start_key: 0,
            keys: 0,
            dataset_size: String::new(),
            value_size: "1KiB".to_string(),
            value_pattern: "random".to_string(),
            value_pool: 1024,
            seed: 1,
            clients: 16,
            timeout: Duration::from_secs(10),
            ttl: Duration::ZERO,
            output: String::new(),
        }
    }
}

#[derive(Serialize)]
struct ResultConfig {
    addr: String,
    db: usize,
    prefix: String,
    key_width: usize,
    start_key: i64,
    keys: i64,
    logical_bytes: i64,
    value_bytes: usize,
    value_pattern: String,
    value_pool: usize,
    seed: u64,
    clients: usize,
    timeout_ms: u128,
    ttl_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    distribution: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    zipf_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    zipf_v: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_qps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warmup_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pipeline: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report_interval_ms: Option<u128>,
}

#[derive(Serialize)]
struct LoadResult {
    tool: &'static str,
    version: &'static str,
    mode: &'static str,
    started_at: DateTime<Utc>,
    completed_at: DateTime<Utc>,
    elapsed_ms: u128,
    config: ResultConfig,
    loaded_keys: i64,
    qps: f64,
    errors: i64,
}

#[derive(Serialize, Default)]
struct LatencySummary {
    count: u64,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    p999_ms: f64,
    max_ms: f64,
}

#[derive(Serialize)]
struct IntervalSummary {
    index: usize,
    start_ms: u128,
    duration_ms: u128,
    get: LatencySummary,
    set: LatencySummary,
    attempts: u64,
    errors: u64,
    get_misses: u64,
    get_hit_ratio: f64,
    attempted_qps: f64,
    qps: f64,
    actual_read_ratio: f64,
}

#[derive(Serialize)]
struct RunResult {
    elapsed_seconds: f64,
    tool: &'static str,
    version: &'static str,
    mode: &'static str,
    started_at: DateTime<Utc>,
    completed_at: DateTime<Utc>,
    config: ResultConfig,
    attempts: u64,
    successful_operations: u64,
    errors: u64,
    get_misses: u64,
    get_hit_ratio: f64,
    attempted_qps: f64,
    qps: f64,
    get: LatencySummary,
    set: LatencySummary,
    intervals: Vec<IntervalSummary>,
}

#[derive(Clone)]
struct LatencyHistogram {
    buckets: Vec<u64>,
    count: u64,
    sum_ns: u64,
    max_ns: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: vec![0u64; HISTOGRAM_BUCKETS],
            count: 0,
            sum_ns: 0,
            max_ns: 0,
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, d: Duration) {
        let ns = (d.as_nanos() as u64).max(64);
        let exponent = (63 - ns.leading_zeros()) as usize;
        let base = 1u64 << exponent;
        let sub_bucket = (((ns - base) * 64) / base).min(63) as usize;
        let index = (exponent * 64 + sub_bucket).min(HISTOGRAM_BUCKETS - 1);
        self.buckets[index] += 1;
        self.count += 1;
        self.sum_ns = self.sum_ns.saturating_add(ns);
        if ns > self.max_ns {
            self.max_ns = ns;
        }
    }

    fn merge(&mut self, other: &LatencyHistogram) {
        for (dst, src) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *dst += *src;
        }
        self.count += other.count;
        self.sum_ns = self.sum_ns.saturating_add(other.sum_ns);
        if other.max_ns > self.max_ns {
            self.max_ns = other.max_ns;
        }
    }

    fn percentile(&self, p: f64) -> Duration {
        if self.count == 0 {
            return Duration::ZERO;
        }
        let target = (self.count as f64 * p).ceil() as u64;
        let mut cumulative = 0u64;
        for (index, &count) in self.buckets.iter().enumerate() {
            cumulative += count;
            if cumulative >= target {
                let exponent = index / 64;
                let sub_bucket = index % 64;
                let base = 1u64 << exponent;
                let width = (base / 64).max(1);
                return Duration::from_nanos(base + (sub_bucket as u64 + 1) * width);
            }
        }
        Duration::from_nanos(self.max_ns)
    }

    fn summary(&self) -> LatencySummary {
        if self.count == 0 {
            return LatencySummary::default();
        }
        LatencySummary {
            count: self.count,
            mean_ms: (self.sum_ns as f64) / (self.count as f64) / 1_000_000.0,
            p50_ms: duration_ms(self.percentile(0.50)),
            p95_ms: duration_ms(self.percentile(0.95)),
            p99_ms: duration_ms(self.percentile(0.99)),
            p999_ms: duration_ms(self.percentile(0.999)),
            max_ms: (self.max_ns as f64) / 1_000_000.0,
        }
    }
}

/// Zipfian distribution matching Go's `math/rand.NewZipf` (Hörmann-Derflinger rejection-inversion).
struct Zipf {
    imax: f64,
    v: f64,
    q: f64,
    s: f64,
    oneminus_q: f64,
    oneminus_q_inv: f64,
    hxm: f64,
    hx0_minus_hxm: f64,
}

impl Zipf {
    fn new(s: f64, v: f64, imax: u64) -> Self {
        let oneminus_q = 1.0 - s;
        let oneminus_q_inv = 1.0 / oneminus_q;
        let mut z = Self {
            imax: imax as f64,
            v,
            q: s,
            s: 1.0
                - Self::h_inv_static(
                    Self::h_static(1.5, s, v, oneminus_q) - (-s * (v + 1.0).ln()).exp(),
                    s,
                    v,
                    oneminus_q,
                    oneminus_q_inv,
                ),
            oneminus_q,
            oneminus_q_inv,
            hxm: 0.0,
            hx0_minus_hxm: 0.0,
        };
        z.hxm = z.h(z.imax + 0.5);
        z.hx0_minus_hxm = z.h(0.5) - (-z.q * z.v.ln()).exp() - z.hxm;
        z
    }

    fn h_static(x: f64, _q: f64, v: f64, oneminus_q: f64) -> f64 {
        (oneminus_q * (v + x).ln()).exp() / oneminus_q
    }

    fn h_inv_static(x: f64, _q: f64, v: f64, oneminus_q: f64, oneminus_q_inv: f64) -> f64 {
        (oneminus_q_inv * (oneminus_q * x).ln()).exp() - v
    }

    fn h(&self, x: f64) -> f64 {
        Self::h_static(x, self.q, self.v, self.oneminus_q)
    }

    fn h_inv(&self, x: f64) -> f64 {
        Self::h_inv_static(x, self.q, self.v, self.oneminus_q, self.oneminus_q_inv)
    }

    fn sample(&self, rng: &mut StdRng) -> u64 {
        loop {
            let r: f64 = rng.gen();
            let ur = self.hxm + r * self.hx0_minus_hxm;
            let x = self.h_inv(ur);
            let k = (x + 0.5).floor();
            if k - x <= self.s {
                return k as u64;
            }
            if ur >= self.h(k + 0.5) - (-(k + self.v).ln() * self.q).exp() {
                return k as u64;
            }
        }
    }
}

struct RespClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    timeout: Duration,
}

impl RespClient {
    fn dial(addr: &str, password: &str, db: usize, timeout: Duration) -> io::Result<Self> {
        let sock_addr = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid address"))?;
        let stream = TcpStream::connect_timeout(&sock_addr, timeout)?;
        let _ = stream.set_nodelay(true);
        let read_stream = stream.try_clone()?;
        let mut client = Self {
            reader: BufReader::with_capacity(64 * 1024, read_stream),
            writer: BufWriter::with_capacity(64 * 1024, stream),
            timeout,
        };
        if !password.is_empty() {
            client
                .command(&[b"AUTH", password.as_bytes()])
                .map_err(|e| io::Error::new(e.kind(), format!("AUTH failed: {}", e)))?;
        }
        if db > 0 {
            let db_str = db.to_string();
            client
                .command(&[b"SELECT", db_str.as_bytes()])
                .map_err(|e| io::Error::new(e.kind(), format!("SELECT {} failed: {}", db, e)))?;
        }
        Ok(client)
    }

    fn set_deadline(&self) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(Some(self.timeout))?;
        self.writer
            .get_ref()
            .set_write_timeout(Some(self.timeout))?;
        Ok(())
    }

    fn command(&mut self, args: &[&[u8]]) -> io::Result<bool> {
        self.set_deadline()?;
        write_resp_command(&mut self.writer, args)?;
        self.writer.flush()?;
        read_resp_reply(&mut self.reader)
    }

    fn pipeline_set(
        &mut self,
        keys: &[Vec<u8>],
        values: &[&[u8]],
        ttl: Duration,
    ) -> io::Result<()> {
        self.set_deadline()?;
        let ttl_str = if !ttl.is_zero() {
            Some(ttl.as_millis().to_string())
        } else {
            None
        };
        for i in 0..keys.len() {
            if let Some(ref px) = ttl_str {
                write_resp_command(
                    &mut self.writer,
                    &[b"SET", &keys[i], values[i], b"PX", px.as_bytes()],
                )?;
            } else {
                write_resp_command(&mut self.writer, &[b"SET", &keys[i], values[i]])?;
            }
        }
        self.writer.flush()?;
        for _ in 0..keys.len() {
            read_resp_reply(&mut self.reader)?;
        }
        Ok(())
    }
}

fn write_resp_command<W: Write>(w: &mut W, args: &[&[u8]]) -> io::Result<()> {
    write!(w, "*{}\r\n", args.len())?;
    for arg in args {
        write!(w, "${}\r\n", arg.len())?;
        w.write_all(arg)?;
        w.write_all(b"\r\n")?;
    }
    Ok(())
}

fn read_resp_reply<R: BufRead>(r: &mut R) -> io::Result<bool> {
    let mut prefix = [0u8; 1];
    r.read_exact(&mut prefix)?;
    let line = read_resp_line(r)?;
    match prefix[0] {
        b'+' | b':' => Ok(false),
        b'-' => Err(io::Error::new(
            io::ErrorKind::Other,
            String::from_utf8_lossy(&line).into_owned(),
        )),
        b'$' => {
            let len: i64 = std::str::from_utf8(&line)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid bulk len"))?
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid bulk len"))?;
            if len < 0 {
                return Ok(true); // nil (cache miss)
            }
            let mut to_discard = (len as u64) + 2;
            let mut sink = [0u8; 8192];
            while to_discard > 0 {
                let chunk = to_discard.min(sink.len() as u64) as usize;
                r.read_exact(&mut sink[..chunk])?;
                to_discard -= chunk as u64;
            }
            Ok(false)
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported RESP reply prefix {:?}", other as char),
        )),
    }
}

fn read_resp_line<R: BufRead>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let n = r.read_until(b'\n', &mut line)?;
    if n < 2 || line[line.len() - 2] != b'\r' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed RESP line",
        ));
    }
    line.truncate(line.len() - 2);
    Ok(line)
}

fn make_value_pool(value_bytes: usize, pool_size: usize, pattern: &str, seed: u64) -> Vec<Vec<u8>> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut pool = Vec::with_capacity(pool_size);
    for i in 0..pool_size {
        let mut buf = vec![0u8; value_bytes];
        if pattern == "random" {
            rng.fill_bytes(&mut buf);
        } else {
            let ch = b'a' + (i % 26) as u8;
            buf.fill(ch);
        }
        pool.push(buf);
    }
    pool
}

fn make_key(prefix: &str, width: usize, index: i64) -> Vec<u8> {
    format!("{}{:0width$}", prefix, index, width = width).into_bytes()
}

fn validate_common(options: &CommonOptions) -> Result<(i64, usize), String> {
    if options.clients == 0
        || options.key_width == 0
        || options.value_pool == 0
        || options.timeout.is_zero()
    {
        return Err("clients, key-width, value-pool, and timeout must be positive".to_string());
    }
    if options.start_key < 0 {
        return Err("start-key cannot be negative".to_string());
    }
    let value_bytes_i64 = parse_bytes(&options.value_size)
        .map_err(|_| format!("invalid value-size {:?}", options.value_size))?;
    if value_bytes_i64 <= 0 {
        return Err(format!("invalid value-size {:?}", options.value_size));
    }
    let mut keys = options.keys;
    if keys == 0 {
        if options.dataset_size.is_empty() {
            return Err("either keys or dataset-size is required".to_string());
        }
        let dataset_bytes = parse_bytes(&options.dataset_size)
            .map_err(|_| format!("invalid dataset-size {:?}", options.dataset_size))?;
        if dataset_bytes <= 0 {
            return Err(format!("invalid dataset-size {:?}", options.dataset_size));
        }
        keys = (dataset_bytes + value_bytes_i64 - 1) / value_bytes_i64;
    }
    if keys <= 0 {
        return Err("keys must be positive".to_string());
    }
    if options.start_key.checked_add(keys).is_none() {
        return Err("start-key plus keys overflows i64".to_string());
    }
    if options.value_pattern != "random" && options.value_pattern != "repeated" {
        return Err("value-pattern must be random or repeated".to_string());
    }
    Ok((keys, value_bytes_i64 as usize))
}

fn parse_common_flag(flag: &str, val: &str, options: &mut CommonOptions) -> Result<bool, String> {
    match flag {
        "addr" => options.addr = val.to_string(),
        "password" => options.password = val.to_string(),
        "db" => options.db = val.parse().map_err(|_| "invalid db")?,
        "prefix" => options.prefix = val.to_string(),
        "key-width" => options.key_width = val.parse().map_err(|_| "invalid key-width")?,
        "start-key" => options.start_key = val.parse().map_err(|_| "invalid start-key")?,
        "keys" => options.keys = val.parse().map_err(|_| "invalid keys")?,
        "dataset-size" => options.dataset_size = val.to_string(),
        "value-size" => options.value_size = val.to_string(),
        "value-pattern" => options.value_pattern = val.to_string(),
        "value-pool" => options.value_pool = val.parse().map_err(|_| "invalid value-pool")?,
        "seed" => options.seed = val.parse().map_err(|_| "invalid seed")?,
        "clients" => options.clients = val.parse().map_err(|_| "invalid clients")?,
        "timeout" => options.timeout = parse_duration(val)?,
        "ttl" => options.ttl = parse_duration(val)?,
        "output" => options.output = val.to_string(),
        _ => return Ok(false),
    }
    Ok(true)
}

fn next_flag_value(args: &[String], idx: &mut usize) -> Result<(String, String), String> {
    let raw = &args[*idx];
    let trimmed = raw.trim_start_matches('-');
    if let Some((k, v)) = trimmed.split_once('=') {
        *idx += 1;
        return Ok((k.to_string(), v.to_string()));
    }
    *idx += 1;
    if *idx >= args.len() {
        return Err(format!("missing value for flag -{}", trimmed));
    }
    let v = args[*idx].clone();
    *idx += 1;
    Ok((trimmed.to_string(), v))
}

fn run_load(args: &[String]) -> Result<(), String> {
    let mut options = CommonOptions::default();
    let mut pipeline: usize = 64;
    let mut progress_interval = Duration::from_secs(5);

    let mut idx = 0;
    while idx < args.len() {
        let (flag, val) = next_flag_value(args, &mut idx)?;
        if parse_common_flag(&flag, &val, &mut options)? {
            continue;
        }
        match flag.as_str() {
            "pipeline" => pipeline = val.parse().map_err(|_| "invalid pipeline")?,
            "progress-interval" => progress_interval = parse_duration(&val)?,
            _ => return Err(format!("unknown load flag -{}", flag)),
        }
    }

    let (keys, value_bytes) = validate_common(&options)?;
    if pipeline == 0 {
        return Err("pipeline must be positive".to_string());
    }

    let values = Arc::new(make_value_pool(
        value_bytes,
        options.value_pool,
        &options.value_pattern,
        options.seed,
    ));
    let started_at_utc = Utc::now();
    let started_inst = Instant::now();
    let next_key = Arc::new(AtomicI64::new(options.start_key));
    let end_key = options.start_key + keys;
    let loaded = Arc::new(AtomicI64::new(0));
    let load_errors = Arc::new(AtomicI64::new(0));
    let abort = Arc::new(AtomicBool::new(false));
    let first_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let stop_progress = Arc::new(AtomicBool::new(false));
    let progress_handle = if !progress_interval.is_zero() {
        let loaded_c = Arc::clone(&loaded);
        let stop_c = Arc::clone(&stop_progress);
        Some(thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                thread::sleep(progress_interval);
                if stop_c.load(Ordering::Relaxed) {
                    break;
                }
                let count = loaded_c.load(Ordering::Relaxed);
                let elapsed = started_inst.elapsed().as_secs_f64().max(0.001);
                eprintln!(
                    "loaded={}/{} progress={:.2}% qps={:.0}",
                    count,
                    keys,
                    (count as f64) * 100.0 / (keys as f64),
                    (count as f64) / elapsed
                );
            }
        }))
    } else {
        None
    };

    let mut handles = Vec::with_capacity(options.clients);
    for worker_id in 0..options.clients {
        let opts = options.clone();
        let vals = Arc::clone(&values);
        let nk = Arc::clone(&next_key);
        let ld = Arc::clone(&loaded);
        let le = Arc::clone(&load_errors);
        let ab = Arc::clone(&abort);
        let fe = Arc::clone(&first_err);
        handles.push(thread::spawn(move || {
            let mut client =
                match RespClient::dial(&opts.addr, &opts.password, opts.db, opts.timeout) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        set_first_err(&fe, format!("worker {} connect: {}", worker_id, e));
                        ab.store(true, Ordering::Relaxed);
                        return;
                    }
                };

            loop {
                if ab.load(Ordering::Relaxed) {
                    return;
                }
                let start = nk.fetch_add(pipeline as i64, Ordering::Relaxed);
                if start >= end_key {
                    return;
                }
                let end = (start + pipeline as i64).min(end_key);
                let count = (end - start) as usize;
                let mut batch_keys = Vec::with_capacity(count);
                let mut batch_vals: Vec<&[u8]> = Vec::with_capacity(count);
                for key_index in start..end {
                    batch_keys.push(make_key(&opts.prefix, opts.key_width, key_index));
                    batch_vals.push(&vals[(key_index as usize) % vals.len()]);
                }

                let mut last_err = None;
                for _attempt in 0..3 {
                    if client.is_none() {
                        match RespClient::dial(&opts.addr, &opts.password, opts.db, opts.timeout) {
                            Ok(c) => client = Some(c),
                            Err(e) => {
                                last_err = Some(e);
                                thread::sleep(Duration::from_millis(100));
                                continue;
                            }
                        }
                    }
                    if let Some(ref mut c) = client {
                        match c.pipeline_set(&batch_keys, &batch_vals, opts.ttl) {
                            Ok(()) => {
                                last_err = None;
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                                client = None;
                            }
                        }
                    }
                }
                if let Some(e) = last_err {
                    le.fetch_add(end - start, Ordering::Relaxed);
                    ab.store(true, Ordering::Relaxed);
                    set_first_err(
                        &fe,
                        format!("worker {} keys [{},{}): {}", worker_id, start, end, e),
                    );
                    return;
                }
                ld.fetch_add(end - start, Ordering::Relaxed);
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }
    stop_progress.store(true, Ordering::Relaxed);
    if let Some(h) = progress_handle {
        let _ = h.join();
    }

    if let Some(err) = first_err.lock().unwrap().take() {
        return Err(err);
    }

    let completed_at_utc = Utc::now();
    let elapsed = started_inst.elapsed();
    let loaded_keys = loaded.load(Ordering::Relaxed);
    let mut cfg = make_result_config(&options, keys, value_bytes);
    cfg.pipeline = Some(pipeline);
    let result = LoadResult {
        tool: "xrcbench",
        version: TOOL_VERSION,
        mode: "load",
        started_at: started_at_utc,
        completed_at: completed_at_utc,
        elapsed_ms: elapsed.as_millis(),
        config: cfg,
        loaded_keys,
        qps: (loaded_keys as f64) / elapsed.as_secs_f64().max(0.000001),
        errors: load_errors.load(Ordering::Relaxed),
    };
    write_json_result(&options.output, &result)
}

#[derive(Clone)]
struct RunOptions {
    common: CommonOptions,
    duration: Duration,
    warmup: Duration,
    read_ratio: f64,
    distribution: String,
    zipf_s: f64,
    zipf_v: f64,
    target_qps: f64,
    report_interval: Duration,
}

#[derive(Default)]
struct WorkerStats {
    get_attempts: u64,
    set_attempts: u64,
    get_misses: u64,
    get: LatencyHistogram,
    set: LatencyHistogram,
    errors: u64,
}

struct WorkerInterval {
    index: usize,
    stats: WorkerStats,
}

fn run_workload(args: &[String]) -> Result<(), String> {
    let mut options = RunOptions {
        common: CommonOptions::default(),
        duration: Duration::from_secs(300),
        warmup: Duration::from_secs(30),
        read_ratio: 95.0,
        distribution: "uniform".to_string(),
        zipf_s: 1.2,
        zipf_v: 1.0,
        target_qps: 0.0,
        report_interval: Duration::from_secs(10),
    };

    let mut idx = 0;
    while idx < args.len() {
        let (flag, val) = next_flag_value(args, &mut idx)?;
        if parse_common_flag(&flag, &val, &mut options.common)? {
            continue;
        }
        match flag.as_str() {
            "duration" => options.duration = parse_duration(&val)?,
            "warmup" => options.warmup = parse_duration(&val)?,
            "read-ratio" => options.read_ratio = val.parse().map_err(|_| "invalid read-ratio")?,
            "distribution" => options.distribution = val,
            "zipf-s" => options.zipf_s = val.parse().map_err(|_| "invalid zipf-s")?,
            "zipf-v" => options.zipf_v = val.parse().map_err(|_| "invalid zipf-v")?,
            "target-qps" => options.target_qps = val.parse().map_err(|_| "invalid target-qps")?,
            "report-interval" => options.report_interval = parse_duration(&val)?,
            _ => return Err(format!("unknown run flag -{}", flag)),
        }
    }

    let (keys, value_bytes) = validate_common(&options.common)?;
    if options.duration.is_zero() || options.report_interval.is_zero() {
        return Err("duration and report-interval must be positive".to_string());
    }
    if !(0.0..=100.0).contains(&options.read_ratio) {
        return Err("read-ratio must be between 0 and 100".to_string());
    }
    if options.distribution != "uniform" && options.distribution != "zipfian" {
        return Err("distribution must be uniform or zipfian".to_string());
    }
    if options.distribution == "zipfian" && (options.zipf_s <= 1.0 || options.zipf_v < 1.0) {
        return Err("zipf-s must be greater than 1 and zipf-v must be at least 1".to_string());
    }
    if options.target_qps < 0.0 {
        return Err("target-qps cannot be negative".to_string());
    }

    let values = Arc::new(make_value_pool(
        value_bytes,
        options.common.value_pool,
        &options.common.value_pattern,
        options.common.seed,
    ));

    let barrier = Arc::new(Barrier::new(options.common.clients + 1));
    let window_holder: Arc<Mutex<(Instant, Instant)>> =
        Arc::new(Mutex::new((Instant::now(), Instant::now())));
    let (res_tx, res_rx) = mpsc::channel::<WorkerStats>();
    let (int_tx, int_rx) = mpsc::channel::<WorkerInterval>();

    let mut handles = Vec::with_capacity(options.common.clients);
    for worker_id in 0..options.common.clients {
        let opts = options.clone();
        let vals = Arc::clone(&values);
        let bar = Arc::clone(&barrier);
        let win = Arc::clone(&window_holder);
        let rtx = res_tx.clone();
        let itx = int_tx.clone();
        handles.push(thread::spawn(move || {
            let mut rng = StdRng::seed_from_u64(
                opts.common
                    .seed
                    .wrapping_add((worker_id as u64).wrapping_mul(7919)),
            );
            let zipf = if opts.distribution == "zipfian" {
                Some(Zipf::new(opts.zipf_s, opts.zipf_v, (keys - 1) as u64))
            } else {
                None
            };
            let mut client = RespClient::dial(
                &opts.common.addr,
                &opts.common.password,
                opts.common.db,
                opts.common.timeout,
            )
            .ok();

            bar.wait();
            let (measurement_start, measurement_end) = *win.lock().unwrap();

            // Warmup phase
            while Instant::now() < measurement_start {
                if client.is_none() {
                    client = RespClient::dial(
                        &opts.common.addr,
                        &opts.common.password,
                        opts.common.db,
                        opts.common.timeout,
                    )
                    .ok();
                    if client.is_none() {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                }
                let (_, _, err) =
                    execute_op(&mut client, &opts, keys, &vals, &mut rng, zipf.as_ref());
                if err.is_err() {
                    client = None;
                }
            }

            let mut total = WorkerStats::default();
            let mut current_interval = 0usize;
            let mut interval = WorkerInterval {
                index: 0,
                stats: WorkerStats::default(),
            };
            let mut op_index = 0i64;
            let max_interval = ((options_duration_nanos(opts.duration) - 1)
                / options_duration_nanos(opts.report_interval))
                as usize;

            loop {
                if Instant::now() >= measurement_end {
                    break;
                }
                let latency_start = if opts.target_qps > 0.0 {
                    let global_seq = op_index * (opts.common.clients as i64) + (worker_id as i64);
                    let offset_secs = (global_seq as f64) / opts.target_qps;
                    let scheduled = measurement_start + Duration::from_secs_f64(offset_secs);
                    if scheduled >= measurement_end {
                        break;
                    }
                    let now = Instant::now();
                    if scheduled > now {
                        thread::sleep(scheduled - now);
                    }
                    scheduled
                } else {
                    Instant::now()
                };
                op_index += 1;

                if client.is_none() {
                    client = RespClient::dial(
                        &opts.common.addr,
                        &opts.common.password,
                        opts.common.db,
                        opts.common.timeout,
                    )
                    .ok();
                }

                let (is_get, miss, res) =
                    execute_op(&mut client, &opts, keys, &vals, &mut rng, zipf.as_ref());
                let latency = latency_start.elapsed();
                let since_start = Instant::now().saturating_duration_since(measurement_start);
                let interval_index =
                    ((since_start.as_nanos() / opts.report_interval.as_nanos().max(1)) as usize)
                        .min(max_interval);

                if interval_index != current_interval {
                    let _ = itx.send(interval);
                    current_interval = interval_index;
                    interval = WorkerInterval {
                        index: current_interval,
                        stats: WorkerStats::default(),
                    };
                }

                if is_get {
                    total.get_attempts += 1;
                    interval.stats.get_attempts += 1;
                } else {
                    total.set_attempts += 1;
                    interval.stats.set_attempts += 1;
                }

                if res.is_err() {
                    total.errors += 1;
                    interval.stats.errors += 1;
                    client = None;
                } else if is_get {
                    total.get.record(latency);
                    interval.stats.get.record(latency);
                    if miss {
                        total.get_misses += 1;
                        interval.stats.get_misses += 1;
                    }
                } else {
                    total.set.record(latency);
                    interval.stats.set.record(latency);
                }
            }

            let _ = itx.send(interval);
            let _ = rtx.send(total);
        }));
    }

    drop(res_tx);
    drop(int_tx);

    let now = Instant::now();
    let measurement_start = now + options.warmup;
    let measurement_end = measurement_start + options.duration;
    let started_at_utc =
        Utc::now() + chrono::Duration::from_std(options.warmup).unwrap_or_default();
    *window_holder.lock().unwrap() = (measurement_start, measurement_end);
    barrier.wait();

    let mut intervals: BTreeMap<usize, WorkerStats> = BTreeMap::new();
    for report in int_rx {
        let entry = intervals.entry(report.index).or_default();
        entry.get.merge(&report.stats.get);
        entry.set.merge(&report.stats.set);
        entry.get_attempts += report.stats.get_attempts;
        entry.set_attempts += report.stats.set_attempts;
        entry.get_misses += report.stats.get_misses;
        entry.errors += report.stats.errors;
    }

    for h in handles {
        let _ = h.join();
    }

    let mut total = WorkerStats::default();
    for r in res_rx {
        total.get.merge(&r.get);
        total.set.merge(&r.set);
        total.get_attempts += r.get_attempts;
        total.set_attempts += r.set_attempts;
        total.get_misses += r.get_misses;
        total.errors += r.errors;
    }

    let completed_at_utc = Utc::now();
    let elapsed = Instant::now()
        .saturating_duration_since(measurement_start)
        .as_secs_f64()
        .max(0.000001);
    let attempts = total.get_attempts + total.set_attempts;
    let successful = total.get.count + total.set.count;

    let mut cfg = make_result_config(&options.common, keys, value_bytes);
    cfg.read_ratio = Some(options.read_ratio);
    cfg.distribution = Some(options.distribution.clone());
    cfg.zipf_s = Some(options.zipf_s);
    cfg.zipf_v = Some(options.zipf_v);
    cfg.target_qps = Some(options.target_qps);
    cfg.duration_seconds = Some(options.duration.as_secs_f64());
    cfg.warmup_seconds = Some(options.warmup.as_secs_f64());
    cfg.report_interval_ms = Some(options.report_interval.as_millis());

    let interval_summaries: Vec<IntervalSummary> = intervals
        .into_iter()
        .map(|(index, agg)| {
            let offset = options.report_interval.saturating_mul(index as u32);
            let remaining = options.duration.saturating_sub(offset);
            let int_dur = options.report_interval.min(remaining);
            let int_secs = int_dur.as_secs_f64().max(0.000001);
            let int_attempts = agg.get_attempts + agg.set_attempts;
            let int_success = agg.get.count + agg.set.count;
            let actual_rr = if int_attempts > 0 {
                (agg.get_attempts as f64) * 100.0 / (int_attempts as f64)
            } else {
                0.0
            };
            IntervalSummary {
                index,
                start_ms: offset.as_millis(),
                duration_ms: int_dur.as_millis(),
                get: agg.get.summary(),
                set: agg.set.summary(),
                attempts: int_attempts,
                errors: agg.errors,
                get_misses: agg.get_misses,
                get_hit_ratio: hit_ratio(agg.get.count, agg.get_misses),
                attempted_qps: (int_attempts as f64) / int_secs,
                qps: (int_success as f64) / int_secs,
                actual_read_ratio: actual_rr,
            }
        })
        .collect();

    let result = RunResult {
        elapsed_seconds: elapsed,
        tool: "xrcbench",
        version: TOOL_VERSION,
        mode: "run",
        started_at: started_at_utc,
        completed_at: completed_at_utc,
        config: cfg,
        attempts,
        successful_operations: successful,
        errors: total.errors,
        get_misses: total.get_misses,
        get_hit_ratio: hit_ratio(total.get.count, total.get_misses),
        attempted_qps: (attempts as f64) / elapsed,
        qps: (successful as f64) / elapsed,
        get: total.get.summary(),
        set: total.set.summary(),
        intervals: interval_summaries,
    };

    write_json_result(&options.common.output, &result)
}

fn execute_op(
    client: &mut Option<RespClient>,
    options: &RunOptions,
    keys: i64,
    values: &[Vec<u8>],
    rng: &mut StdRng,
    zipf: Option<&Zipf>,
) -> (bool, bool, io::Result<()>) {
    let is_get = rng.gen::<f64>() * 100.0 < options.read_ratio;
    let key_index = match zipf {
        Some(z) => z.sample(rng) as i64,
        None => rng.gen_range(0..keys),
    };
    let key = make_key(
        &options.common.prefix,
        options.common.key_width,
        options.common.start_key + key_index,
    );
    let Some(c) = client.as_mut() else {
        return (
            is_get,
            false,
            Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection unavailable",
            )),
        );
    };
    if is_get {
        match c.command(&[b"GET", &key]) {
            Ok(miss) => (true, miss, Ok(())),
            Err(e) => (true, false, Err(e)),
        }
    } else {
        let val = &values[rng.gen_range(0..values.len())];
        let res = if !options.common.ttl.is_zero() {
            let px = options.common.ttl.as_millis().to_string();
            c.command(&[b"SET", &key, val, b"PX", px.as_bytes()])
        } else {
            c.command(&[b"SET", &key, val])
        };
        match res {
            Ok(_) => (false, false, Ok(())),
            Err(e) => (false, false, Err(e)),
        }
    }
}

fn options_duration_nanos(d: Duration) -> u128 {
    d.as_nanos().max(1)
}

fn make_result_config(options: &CommonOptions, keys: i64, value_bytes: usize) -> ResultConfig {
    ResultConfig {
        addr: options.addr.clone(),
        db: options.db,
        prefix: options.prefix.clone(),
        key_width: options.key_width,
        start_key: options.start_key,
        keys,
        logical_bytes: keys * (value_bytes as i64),
        value_bytes,
        value_pattern: options.value_pattern.clone(),
        value_pool: options.value_pool,
        seed: options.seed,
        clients: options.clients,
        timeout_ms: options.timeout.as_millis(),
        ttl_ms: options.ttl.as_millis(),
        read_ratio: None,
        distribution: None,
        zipf_s: None,
        zipf_v: None,
        target_qps: None,
        duration_seconds: None,
        warmup_seconds: None,
        pipeline: None,
        report_interval_ms: None,
    }
}

fn set_first_err(slot: &Arc<Mutex<Option<String>>>, msg: String) {
    let mut guard = slot.lock().unwrap();
    if guard.is_none() {
        *guard = Some(msg);
    }
}

fn write_json_result<T: Serialize>(path: &str, value: &T) -> Result<(), String> {
    let mut data = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    data.push('\n');
    if path.is_empty() {
        print!("{}", data);
        return Ok(());
    }
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    fs::write(path, data).map_err(|e| e.to_string())
}

fn parse_bytes(input: &str) -> Result<i64, String> {
    let value = input.trim();
    if value.is_empty() {
        return Err("empty size".to_string());
    }
    let upper = value.to_ascii_uppercase();
    let units: &[(&str, f64)] = &[
        ("TIB", (1u64 << 40) as f64),
        ("GIB", (1u64 << 30) as f64),
        ("MIB", (1u64 << 20) as f64),
        ("KIB", (1u64 << 10) as f64),
        ("TB", 1e12),
        ("GB", 1e9),
        ("MB", 1e6),
        ("KB", 1e3),
        ("B", 1.0),
    ];
    for (suffix, mult) in units {
        if upper.ends_with(suffix) {
            let num_str = value[..value.len() - suffix.len()].trim();
            let parsed: f64 = num_str
                .parse()
                .map_err(|_| format!("invalid size {:?}", input))?;
            if parsed < 0.0 || parsed * mult > (i64::MAX as f64) {
                return Err(format!("invalid size {:?}", input));
            }
            return Ok((parsed * mult).round() as i64);
        }
    }
    let parsed: i64 = value
        .parse()
        .map_err(|_| format!("invalid size {:?}", input))?;
    if parsed < 0 {
        return Err(format!("invalid size {:?}", input));
    }
    Ok(parsed)
}

/// Parses Go-style duration strings like `0`, `500ms`, `10s`, `5m`, `1h30m`.
fn parse_duration(input: &str) -> Result<Duration, String> {
    let s = input.trim();
    if s == "0" || s == "0s" {
        return Ok(Duration::ZERO);
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_ns: f64 = 0.0;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == num_start {
            return Err(format!("invalid duration {:?}", input));
        }
        let num: f64 = s[num_start..i]
            .parse()
            .map_err(|_| format!("invalid duration {:?}", input))?;
        let unit_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_digit() && bytes[i] != b'.' {
            i += 1;
        }
        let unit = &s[unit_start..i];
        let factor = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1_000.0,
            "ms" => 1_000_000.0,
            "s" => 1_000_000_000.0,
            "m" => 60.0 * 1_000_000_000.0,
            "h" => 3600.0 * 1_000_000_000.0,
            _ => return Err(format!("invalid duration unit {:?} in {:?}", unit, input)),
        };
        total_ns += num * factor;
    }
    if total_ns < 0.0 {
        return Err(format!("negative duration {:?}", input));
    }
    Ok(Duration::from_nanos(total_ns.round() as u64))
}

fn duration_ms(value: Duration) -> f64 {
    (value.as_nanos() as f64) / 1_000_000.0
}

fn hit_ratio(successful_gets: u64, misses: u64) -> f64 {
    if successful_gets == 0 {
        return 0.0;
    }
    ((successful_gets - misses) as f64) / (successful_gets as f64)
}

fn usage() {
    eprintln!("Usage: xrcbench <load|run> [options]");
    eprintln!("  load  Populate one logical dataset using pipelined SET");
    eprintln!("  run   Execute a measured GET/SET workload");
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        usage();
        return ExitCode::from(2);
    }
    let res = match args[1].as_str() {
        "load" => run_load(&args[2..]),
        "run" => run_workload(&args[2..]),
        "version" => {
            println!("{}", TOOL_VERSION);
            return ExitCode::SUCCESS;
        }
        _ => {
            usage();
            return ExitCode::from(2);
        }
    };
    if let Err(err) = res {
        eprintln!("xrcbench: {}", err);
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::net::TcpListener;

    fn read_mock_resp_cmd(r: &mut BufReader<TcpStream>) -> io::Result<Option<Vec<Vec<u8>>>> {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let n: usize = line
            .trim()
            .strip_prefix('*')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad array"))?
            .parse()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad len"))?;
        let mut args = Vec::with_capacity(n);
        for _ in 0..n {
            line.clear();
            r.read_line(&mut line)?;
            let sz: usize = line
                .trim()
                .strip_prefix('$')
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad bulk"))?
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad bulk len"))?;
            let mut buf = vec![0u8; sz + 2];
            std::io::Read::read_exact(r, &mut buf)?;
            buf.truncate(sz);
            args.push(buf);
        }
        Ok(Some(args))
    }

    fn spawn_mock_resp_server(
        required_pass: Option<&'static str>,
    ) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let store: Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let st = Arc::clone(&store);
                        let sc = Arc::clone(&stop_c);
                        workers.push(thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                            let mut w = stream.try_clone().unwrap();
                            let mut r = BufReader::new(stream);
                            let mut authed = required_pass.is_none();
                            while !sc.load(Ordering::Relaxed) {
                                let args = match read_mock_resp_cmd(&mut r) {
                                    Ok(Some(a)) => a,
                                    Ok(None) => break,
                                    Err(e)
                                        if e.kind() == io::ErrorKind::WouldBlock
                                            || e.kind() == io::ErrorKind::TimedOut =>
                                    {
                                        continue
                                    }
                                    Err(_) => break,
                                };
                                let cmd = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
                                match cmd.as_str() {
                                    "AUTH" => {
                                        if required_pass
                                            .map(|p| {
                                                args.get(1).map(|v| v.as_slice())
                                                    == Some(p.as_bytes())
                                            })
                                            .unwrap_or(true)
                                        {
                                            authed = true;
                                            let _ = w.write_all(b"+OK\r\n");
                                        } else {
                                            let _ = w.write_all(b"-WRONGPASS bad\r\n");
                                        }
                                    }
                                    "SELECT" if authed => {
                                        let _ = w.write_all(b"+OK\r\n");
                                    }
                                    "SET" if authed => {
                                        st.lock().unwrap().insert(args[1].clone(), args[2].clone());
                                        let _ = w.write_all(b"+OK\r\n");
                                    }
                                    "GET" if authed => {
                                        let val = st.lock().unwrap().get(&args[1]).cloned();
                                        match val {
                                            Some(v) => {
                                                let _ = write!(w, "${}\r\n", v.len());
                                                let _ = w.write_all(&v);
                                                let _ = w.write_all(b"\r\n");
                                            }
                                            None => {
                                                let _ = w.write_all(b"$-1\r\n");
                                            }
                                        }
                                    }
                                    _ => {
                                        let _ = w.write_all(b"-ERR denied\r\n");
                                    }
                                }
                                let _ = w.flush();
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        (addr, stop, handle)
    }

    #[test]
    fn test_parse_bytes_and_duration() {
        assert_eq!(parse_bytes("1024").unwrap(), 1024);
        assert_eq!(parse_bytes("1B").unwrap(), 1);
        assert_eq!(parse_bytes("2KB").unwrap(), 2000);
        assert_eq!(parse_bytes("2KiB").unwrap(), 2048);
        assert_eq!(parse_bytes("3MB").unwrap(), 3_000_000);
        assert_eq!(parse_bytes("1MiB").unwrap(), 1_048_576);
        assert_eq!(parse_bytes("1GB").unwrap(), 1_000_000_000);
        assert_eq!(parse_bytes("1GiB").unwrap(), 1 << 30);
        assert_eq!(parse_bytes("1TB").unwrap(), 1_000_000_000_000);
        assert_eq!(parse_bytes("1TiB").unwrap(), 1i64 << 40);
        assert!(parse_bytes("").is_err());
        assert!(parse_bytes("-5").is_err());
        assert!(parse_bytes("-1KiB").is_err());
        assert!(parse_bytes("abc").is_err());
        assert!(parse_bytes("abcKiB").is_err());

        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("0s").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("100ns").unwrap(), Duration::from_nanos(100));
        assert_eq!(parse_duration("50us").unwrap(), Duration::from_micros(50));
        assert_eq!(parse_duration("50µs").unwrap(), Duration::from_micros(50));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("2s").unwrap(), Duration::from_secs(2));
        assert_eq!(
            parse_duration("1h30m15s").unwrap(),
            Duration::from_secs(3600 + 1800 + 15)
        );
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("10d").is_err());
        assert!(parse_duration("10").is_err());
    }

    #[test]
    fn test_histogram_zipf_and_helpers() {
        let mut empty = LatencyHistogram::default();
        assert_eq!(empty.percentile(0.5), Duration::ZERO);
        assert_eq!(empty.summary().count, 0);

        let mut h1 = LatencyHistogram::default();
        for ms in [1, 2, 5, 10, 50, 100] {
            h1.record(Duration::from_millis(ms));
        }
        let mut h2 = LatencyHistogram::default();
        h2.record(Duration::from_millis(200));
        h1.merge(&h2);
        let s = h1.summary();
        assert_eq!(s.count, 7);
        assert!(s.p50_ms >= 5.0 && s.p99_ms >= 100.0 && s.max_ms >= 200.0);
        assert!(empty.percentile(0.99) == Duration::ZERO);
        empty.merge(&h1);
        assert_eq!(empty.count, 7);

        let z = Zipf::new(1.2, 1.0, 999);
        let mut rng = StdRng::seed_from_u64(42);
        for _ in 0..200 {
            let v = z.sample(&mut rng);
            assert!(v <= 999);
        }

        let pool_rand = make_value_pool(64, 4, "random", 1);
        assert_eq!(pool_rand.len(), 4);
        assert_eq!(pool_rand[0].len(), 64);
        let pool_rep = make_value_pool(16, 3, "repeated", 1);
        assert_eq!(pool_rep[0], vec![b'a'; 16]);
        assert_eq!(pool_rep[1], vec![b'b'; 16]);

        assert_eq!(make_key("p:", 6, 42), b"p:000042");
        assert_eq!(hit_ratio(0, 0), 0.0);
        assert!((hit_ratio(10, 2) - 0.8).abs() < 1e-9);
        assert!((duration_ms(Duration::from_millis(5)) - 5.0).abs() < 1e-9);
    }

    #[test]
    fn test_resp_wire_codecs_and_flag_validation() {
        let mut wire = Vec::new();
        write_resp_command(&mut wire, &[b"SET", b"k", b"v"]).unwrap();
        assert_eq!(wire, b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n");

        assert!(!read_resp_reply(&mut Cursor::new(b"+OK\r\n")).unwrap());
        assert!(!read_resp_reply(&mut Cursor::new(b":42\r\n")).unwrap());
        assert!(!read_resp_reply(&mut Cursor::new(b"$3\r\nabc\r\n")).unwrap());
        assert!(read_resp_reply(&mut Cursor::new(b"$-1\r\n")).unwrap());
        assert!(read_resp_reply(&mut Cursor::new(b"-ERR boom\r\n")).is_err());
        assert!(read_resp_reply(&mut Cursor::new(b"$bad\r\n")).is_err());
        assert!(read_resp_reply(&mut Cursor::new(b"?weird\r\n")).is_err());
        assert!(read_resp_reply(&mut Cursor::new(b"+bad")).is_err());

        let args = vec![
            "-addr=127.0.0.1:6666".to_string(),
            "-keys".to_string(),
            "100".to_string(),
            "-dataset-size".to_string(),
            "1MiB".to_string(),
            "-value-size=256B".to_string(),
            "-value-pattern=repeated".to_string(),
            "-value-pool=8".to_string(),
            "-seed=9".to_string(),
            "-clients=2".to_string(),
            "-timeout=2s".to_string(),
            "-ttl=10s".to_string(),
            "-prefix=t:".to_string(),
            "-key-width=8".to_string(),
            "-start-key=5".to_string(),
            "-password=pw".to_string(),
            "-db=3".to_string(),
            "-output=out.json".to_string(),
        ];
        let mut opts = CommonOptions::default();
        let mut idx = 0;
        while idx < args.len() {
            let (flag, val) = next_flag_value(&args, &mut idx).unwrap();
            assert!(parse_common_flag(&flag, &val, &mut opts).unwrap());
        }
        assert_eq!(opts.db, 3);
        assert_eq!(validate_common(&opts).unwrap(), (100, 256));

        let mut bad_idx = 0;
        assert!(next_flag_value(&["-keys".to_string()], &mut bad_idx).is_err());
        assert!(!parse_common_flag("unknown", "1", &mut opts).unwrap());

        // Validation error branches
        let mut bad = opts.clone();
        bad.clients = 0;
        assert!(validate_common(&bad).is_err());
        let mut bad = opts.clone();
        bad.start_key = -1;
        assert!(validate_common(&bad).is_err());
        let mut bad = opts.clone();
        bad.value_size = "0".to_string();
        assert!(validate_common(&bad).is_err());
        let mut bad = opts.clone();
        bad.keys = 0;
        bad.dataset_size = String::new();
        assert!(validate_common(&bad).is_err());
        let mut bad = opts.clone();
        bad.keys = 0;
        bad.dataset_size = "1KiB".to_string();
        bad.value_size = "256B".to_string();
        assert_eq!(validate_common(&bad).unwrap(), (4, 256));
        let mut bad = opts.clone();
        bad.value_pattern = "invalid".to_string();
        assert!(validate_common(&bad).is_err());
    }

    #[test]
    fn test_run_load_and_workload_end_to_end() {
        let (addr, stop, srv_handle) = spawn_mock_resp_server(Some("secret"));
        let out_dir = env::temp_dir().join(format!("xrcbench_test_{}", std::process::id()));
        let load_out = out_dir.join("load.json");
        let run_out = out_dir.join("run.json");
        let run_zipf_out = out_dir.join("run_zipf.json");

        // 1. Load with AUTH, DB selection, TTL, pipeline, and file output
        let load_args: Vec<String> = [
            "-addr",
            &addr,
            "-password",
            "secret",
            "-db",
            "2",
            "-keys",
            "40",
            "-value-size",
            "128B",
            "-value-pool",
            "4",
            "-clients",
            "2",
            "-pipeline",
            "8",
            "-ttl",
            "30s",
            "-progress-interval",
            "0s",
            "-output",
            load_out.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_load(&load_args).unwrap();
        let load_json = fs::read_to_string(&load_out).unwrap();
        assert!(load_json.contains("\"loaded_keys\": 40"));

        // 2. Run uniform workload with target-qps and warmup
        let run_args: Vec<String> = [
            "-addr",
            &addr,
            "-password",
            "secret",
            "-keys",
            "50",
            "-value-size",
            "128B",
            "-value-pool",
            "4",
            "-clients",
            "2",
            "-read-ratio",
            "70",
            "-distribution",
            "uniform",
            "-target-qps",
            "200",
            "-warmup",
            "50ms",
            "-duration",
            "200ms",
            "-report-interval",
            "100ms",
            "-ttl",
            "30s",
            "-output",
            run_out.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_workload(&run_args).unwrap();
        let run_json = fs::read_to_string(&run_out).unwrap();
        assert!(run_json.contains("\"mode\": \"run\""));
        assert!(run_json.contains("\"errors\": 0"));

        // 3. Run zipfian full-speed workload (target-qps=0, ttl=0)
        let run_zipf_args: Vec<String> = [
            "-addr",
            &addr,
            "-password",
            "secret",
            "-keys",
            "40",
            "-value-size",
            "128B",
            "-value-pool",
            "4",
            "-clients",
            "2",
            "-read-ratio",
            "80",
            "-distribution",
            "zipfian",
            "-zipf-s",
            "1.2",
            "-zipf-v",
            "1.0",
            "-target-qps",
            "0",
            "-warmup",
            "0s",
            "-duration",
            "150ms",
            "-report-interval",
            "100ms",
            "-output",
            run_zipf_out.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_workload(&run_zipf_args).unwrap();
        let zipf_json = fs::read_to_string(&run_zipf_out).unwrap();
        assert!(zipf_json.contains("\"distribution\": \"zipfian\""));

        // 4. Error branches for run_load & run_workload
        assert!(run_load(&["-keys=10".to_string(), "-pipeline=0".to_string()]).is_err());
        assert!(run_load(&["-bogus=1".to_string()]).is_err());
        assert!(run_workload(&["-bogus=1".to_string()]).is_err());
        assert!(run_workload(&["-keys=10".to_string(), "-duration=0s".to_string()]).is_err());
        assert!(run_workload(&["-keys=10".to_string(), "-read-ratio=101".to_string()]).is_err());
        assert!(
            run_workload(&["-keys=10".to_string(), "-distribution=gauss".to_string()]).is_err()
        );
        assert!(run_workload(&[
            "-keys=10".to_string(),
            "-distribution=zipfian".to_string(),
            "-zipf-s=1.0".to_string()
        ])
        .is_err());
        assert!(run_workload(&["-keys=10".to_string(), "-target-qps=-1".to_string()]).is_err());

        // Wrong password fails load
        assert!(run_load(&[
            format!("-addr={}", addr),
            "-password=wrong".to_string(),
            "-keys=2".to_string(),
            "-clients=1".to_string(),
            "-progress-interval=0s".to_string(),
        ])
        .is_err());

        // Load without TTL (no PX branch), with progress ticker active and stdout JSON output
        let load_no_ttl: Vec<String> = [
            "-addr",
            &addr,
            "-password",
            "secret",
            "-keys",
            "20",
            "-value-size",
            "64B",
            "-value-pool",
            "2",
            "-clients",
            "1",
            "-pipeline",
            "4",
            "-ttl",
            "0s",
            "-progress-interval",
            "20ms",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_load(&load_no_ttl).unwrap();

        // Exercise usage() and workload error handling when server is unreachable
        usage();
        let unreachable_args: Vec<String> = [
            "-addr",
            "127.0.0.1:1",
            "-keys",
            "10",
            "-value-size",
            "64B",
            "-value-pool",
            "2",
            "-clients",
            "1",
            "-timeout",
            "50ms",
            "-warmup",
            "30ms",
            "-duration",
            "120ms",
            "-report-interval",
            "60ms",
            "-output",
            out_dir.join("err_run.json").to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_workload(&unreachable_args).unwrap();
        let err_json = fs::read_to_string(out_dir.join("err_run.json")).unwrap();
        assert!(!err_json.contains("\"errors\": 0"));

        let _ = fs::remove_dir_all(&out_dir);
        stop.store(true, Ordering::Relaxed);
        let _ = srv_handle.join();
    }
}
