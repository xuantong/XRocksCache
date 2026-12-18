use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};
use tracing::{info, warn};

use crate::config::Config;
use crate::store::{LatencySnapshot, Store, StoreMetrics, StoreStatus, LATENCY_BUCKETS_US};

pub const MAX_BATCH_KEYS: usize = 64;
pub const DEFAULT_HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_HTTP_MAX_CONCURRENT_REQUESTS: usize = 256;

#[derive(Clone)]
pub struct HttpApiState {
    store: Arc<Store>,
    auth_keys: Arc<Vec<String>>,
    concurrency_limit: Arc<Semaphore>,
    request_timeout: Duration,
    started: Instant,
}

#[derive(Serialize)]
struct HttpStatusResponse {
    uptime_seconds: u64,
    #[serde(flatten)]
    store: StoreStatus,
}

pub struct HttpApiConfig {
    pub bind: String,
    pub port: u16,
    pub store: Arc<Store>,
    pub auth_keys: Vec<String>,
}

pub struct HttpApiServer {
    bind: String,
    port: u16,
    state: HttpApiState,
}

impl HttpApiServer {
    pub fn from_config(cfg: &Config, store: Arc<Store>) -> Self {
        let auth_keys = parse_http_api_keys();
        let max_concurrent = cfg
            .maxclients
            .clamp(1, DEFAULT_HTTP_MAX_CONCURRENT_REQUESTS);
        Self::new(HttpApiConfig {
            bind: cfg.http_bind.clone(),
            port: cfg.http_port,
            store,
            auth_keys,
        })
        .with_max_concurrent_requests(max_concurrent)
    }

    pub fn new(cfg: HttpApiConfig) -> Self {
        let mut auth_keys: Vec<String> = Vec::new();
        for key in cfg.auth_keys {
            if !key.is_empty() && !auth_keys.contains(&key) {
                auth_keys.push(key);
            }
        }
        Self {
            bind: cfg.bind,
            port: cfg.port,
            state: HttpApiState {
                store: cfg.store,
                auth_keys: Arc::new(auth_keys),
                concurrency_limit: Arc::new(Semaphore::new(DEFAULT_HTTP_MAX_CONCURRENT_REQUESTS)),
                request_timeout: DEFAULT_HTTP_REQUEST_TIMEOUT,
                started: Instant::now(),
            },
        }
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.state.request_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    pub fn with_max_concurrent_requests(mut self, max_concurrent: usize) -> Self {
        self.state.concurrency_limit = Arc::new(Semaphore::new(max_concurrent.max(1)));
        self
    }

    pub fn router(&self) -> Router {
        build_router(self.state.clone())
    }

    pub async fn listen_and_serve(self, mut shutdown_rx: watch::Receiver<bool>) -> io::Result<()> {
        let addr = format!("{}:{}", self.bind, self.port);
        let listener = TcpListener::bind(&addr).await?;
        info!(addr = %addr, "http_api_server_listening");
        let router = self.router();
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.wait_for(|v| *v).await;
            })
            .await
    }
}

pub fn build_router(state: HttpApiState) -> Router {
    Router::new()
        .route("/get", get(handle_get))
        .route("/mget", get(handle_mget))
        .route("/exists", get(handle_exists))
        .route("/ttl", get(handle_ttl))
        .route("/status", get(handle_status))
        .route("/metrics", get(handle_metrics))
        .route("/health", get(handle_health))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            guard_middleware,
        ))
        .with_state(state)
}

async fn guard_middleware(State(state): State<HttpApiState>, req: Request, next: Next) -> Response {
    let Ok(_permit) = state.concurrency_limit.clone().try_acquire_owned() else {
        warn!(
            path = %req.uri().path(),
            "http request rejected: concurrency limit reached"
        );
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "too many concurrent requests" })),
        )
            .into_response();
    };
    match tokio::time::timeout(state.request_timeout, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => {
            warn!("http request timed out");
            (
                StatusCode::REQUEST_TIMEOUT,
                Json(json!({ "error": "request timeout" })),
            )
                .into_response()
        }
    }
}

fn parse_http_api_keys() -> Vec<String> {
    let raw = std::env::var("HTTP_API_KEYS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("XROCKSCACHE_HTTP_API_KEYS")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let Some(keys) = raw else {
        return Vec::new();
    };
    keys.split(',')
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= (ba ^ bb) as usize;
    }
    std::hint::black_box(diff) == 0
}

fn matches_any_key(keys: &[String], candidate: &str) -> bool {
    let mut matched = 0u8;
    let candidate_bytes = candidate.as_bytes();
    for key in keys {
        if constant_time_eq(key.as_bytes(), candidate_bytes) {
            matched |= 1;
        }
    }
    std::hint::black_box(matched) != 0
}

fn check_auth(
    state: &HttpApiState,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    path: &str,
) -> Result<(), Response> {
    if state.auth_keys.is_empty() {
        return Ok(());
    }

    let mut provided: Option<String> = None;

    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some((scheme, rest)) = auth.trim().split_once(' ') {
            if scheme.eq_ignore_ascii_case("bearer") {
                let token = rest.trim();
                if !token.is_empty() {
                    provided = Some(token.to_string());
                }
            }
        }
    }
    if provided.is_none() {
        if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
            if !key.is_empty() {
                provided = Some(key.to_string());
            }
        }
    }
    if provided.is_none() {
        if let Some(key) = params.get("api_key") {
            if !key.is_empty() {
                provided = Some(key.clone());
            }
        }
    }

    match provided {
        None => {
            warn!(path, "http request missing auth key");
            Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "missing authentication key" })),
            )
                .into_response())
        }
        Some(key) if !matches_any_key(&state.auth_keys, &key) => {
            warn!(path, "http request invalid auth key");
            Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "invalid authentication key" })),
            )
                .into_response())
        }
        Some(_) => Ok(()),
    }
}

fn parse_db_param(store: &Store, params: &HashMap<String, String>) -> Result<usize, Response> {
    let Some(raw) = params.get("db") else {
        return Ok(0);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let idx: i64 = trimmed.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid db parameter: must be a non-negative integer" })),
        )
            .into_response()
    })?;
    if idx < 0 || (idx as usize) >= store.databases() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!(
                    "db index out of range (valid: 0..{})",
                    store.databases().saturating_sub(1)
                )
            })),
        )
            .into_response());
    }
    Ok(idx as usize)
}

async fn handle_get(
    State(state): State<HttpApiState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &params, "/get") {
        return resp;
    }
    let db = match parse_db_param(&state.store, &params) {
        Ok(db) => db,
        Err(resp) => return resp,
    };
    let key = params.get("key").map(|s| s.trim()).unwrap_or("");
    if key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing key parameter" })),
        )
            .into_response();
    }

    let store = Arc::clone(&state.store);
    let key_owned = key.to_string();
    let res =
        tokio::task::spawn_blocking(move || store.get_with_error_in_db(db, key_owned.as_bytes()))
            .await;

    match res {
        Ok(Ok(Some(val))) => (
            StatusCode::OK,
            Json(json!({
                "key": key,
                "value": String::from_utf8_lossy(&val),
            })),
        )
            .into_response(),
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "key": key,
                "value": Value::Null,
            })),
        )
            .into_response(),
        Ok(Err(err)) => {
            warn!(key, error = %err, "http get failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_mget(
    State(state): State<HttpApiState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &params, "/mget") {
        return resp;
    }
    let db = match parse_db_param(&state.store, &params) {
        Ok(db) => db,
        Err(resp) => return resp,
    };
    let Some(keys_param) = params.get("keys").filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing keys parameter" })),
        )
            .into_response();
    };
    let valid_keys: Vec<String> = keys_param
        .split(',')
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    if valid_keys.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "empty keys list" })),
        )
            .into_response();
    }
    if valid_keys.len() > MAX_BATCH_KEYS {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "too many keys, maximum 64 allowed" })),
        )
            .into_response();
    }

    let store = Arc::clone(&state.store);
    let keys_for_query = valid_keys.clone();
    let res = tokio::task::spawn_blocking(move || {
        let refs: Vec<&[u8]> = keys_for_query.iter().map(|k| k.as_bytes()).collect();
        store.mget_in_db(db, &refs)
    })
    .await;

    match res {
        Ok(Ok(values)) => {
            let results: Vec<Value> = valid_keys
                .into_iter()
                .zip(values.into_iter())
                .map(|(k, v)| match v {
                    Some(bytes) => json!({ "key": k, "value": String::from_utf8_lossy(&bytes) }),
                    None => json!({ "key": k, "value": Value::Null }),
                })
                .collect();
            (StatusCode::OK, Json(json!({ "results": results }))).into_response()
        }
        Ok(Err(err)) => {
            warn!(keys = %keys_param, error = %err, "http mget failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_exists(
    State(state): State<HttpApiState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &params, "/exists") {
        return resp;
    }
    let db = match parse_db_param(&state.store, &params) {
        Ok(db) => db,
        Err(resp) => return resp,
    };
    let Some(keys_param) = params.get("keys").filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing keys parameter" })),
        )
            .into_response();
    };
    let valid_keys: Vec<String> = keys_param
        .split(',')
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    if valid_keys.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "empty keys list" })),
        )
            .into_response();
    }
    if valid_keys.len() > MAX_BATCH_KEYS {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "too many keys, maximum 64 allowed" })),
        )
            .into_response();
    }

    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        let refs: Vec<&[u8]> = valid_keys.iter().map(|k| k.as_bytes()).collect();
        store.exists_with_error_in_db(db, &refs)
    })
    .await;

    match res {
        Ok(Ok(count)) => (StatusCode::OK, Json(json!({ "count": count }))).into_response(),
        Ok(Err(err)) => {
            warn!(keys = %keys_param, error = %err, "http exists failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_ttl(
    State(state): State<HttpApiState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &params, "/ttl") {
        return resp;
    }
    let db = match parse_db_param(&state.store, &params) {
        Ok(db) => db,
        Err(resp) => return resp,
    };
    let key = params.get("key").map(|s| s.trim()).unwrap_or("");
    if key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing key parameter" })),
        )
            .into_response();
    }

    let store = Arc::clone(&state.store);
    let key_owned = key.to_string();
    let res =
        tokio::task::spawn_blocking(move || store.ttl_with_error_in_db(db, key_owned.as_bytes()))
            .await;

    match res {
        Ok(Ok((ttl, exists, has_ttl))) => {
            let ttl_seconds: i64 = if !exists {
                -2
            } else if !has_ttl {
                -1
            } else {
                ttl.as_secs() as i64
            };
            (
                StatusCode::OK,
                Json(json!({
                    "key": key,
                    "ttl_seconds": ttl_seconds,
                })),
            )
                .into_response()
        }
        Ok(Err(err)) => {
            warn!(key, error = %err, "http ttl failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_status(
    State(state): State<HttpApiState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &params, "/status") {
        return resp;
    }

    let store = Arc::clone(&state.store);
    let uptime_seconds = state.started.elapsed().as_secs();
    let res = tokio::task::spawn_blocking(move || store.status()).await;

    match res {
        Ok(Ok(store_status)) => (
            StatusCode::OK,
            Json(HttpStatusResponse {
                uptime_seconds,
                store: store_status,
            }),
        )
            .into_response(),
        Ok(Err(err)) => {
            warn!(error = %err, "http status failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_metrics(
    State(state): State<HttpApiState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers, &params, "/metrics") {
        return resp;
    }

    let store = Arc::clone(&state.store);
    let uptime_seconds = state.started.elapsed().as_secs();
    let res = tokio::task::spawn_blocking(move || store.metrics()).await;

    match res {
        Ok(Ok(metrics)) => {
            let body = render_prometheus_metrics(&metrics, uptime_seconds);
            (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE,
                    "text/plain; version=0.0.4; charset=utf-8",
                )],
                body,
            )
                .into_response()
        }
        Ok(Err(err)) => {
            warn!(error = %err, "http metrics failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

fn write_prom_histogram(out: &mut String, name: &str, help: &str, snap: &LatencySnapshot) {
    let _ = writeln!(out, "# HELP {} {}", name, help);
    let _ = writeln!(out, "# TYPE {} histogram", name);
    for (idx, &bound_us) in LATENCY_BUCKETS_US.iter().enumerate() {
        let le = (bound_us as f64) / 1_000_000.0;
        let _ = writeln!(
            out,
            "{}_bucket{{le=\"{}\"}} {}",
            name, le, snap.cumulative_buckets[idx]
        );
    }
    let _ = writeln!(out, "{}_bucket{{le=\"+Inf\"}} {}", name, snap.count);
    let _ = writeln!(out, "{}_sum {:.6}", name, snap.sum_seconds);
    let _ = writeln!(out, "{}_count {}", name, snap.count);
}

fn render_prometheus_metrics(m: &StoreMetrics, uptime_seconds: u64) -> String {
    let st = &m.status;
    let l0_files: u64 = st.rocksdb_l0_files.parse().unwrap_or(0);
    let wm_code: u8 = match st.disk_watermark_level {
        "warn" => 1,
        "slowdown" => 2,
        "reject" => 3,
        _ => 0,
    };

    let mut out = String::with_capacity(4096);
    let _ = writeln!(
        out,
        "# HELP xrockscache_up Whether XRocksCache store is open (1=up).\n\
# TYPE xrockscache_up gauge\n\
xrockscache_up 1\n\
# HELP xrockscache_uptime_seconds Process HTTP server uptime in seconds.\n\
# TYPE xrockscache_uptime_seconds gauge\n\
xrockscache_uptime_seconds {}\n\
# HELP xrockscache_get_hits_total Total number of GET/MGET hits.\n\
# TYPE xrockscache_get_hits_total counter\n\
xrockscache_get_hits_total {}\n\
# HELP xrockscache_get_misses_total Total number of GET/MGET misses.\n\
# TYPE xrockscache_get_misses_total counter\n\
xrockscache_get_misses_total {}\n\
# HELP xrockscache_get_hit_ratio Cache GET hit ratio in [0, 1].\n\
# TYPE xrockscache_get_hit_ratio gauge\n\
xrockscache_get_hit_ratio {:.6}\n\
# HELP xrockscache_sets_total Total number of successful SET/MSET writes.\n\
# TYPE xrockscache_sets_total counter\n\
xrockscache_sets_total {}\n\
# HELP xrockscache_dels_total Total number of deleted keys.\n\
# TYPE xrockscache_dels_total counter\n\
xrockscache_dels_total {}\n\
# HELP xrockscache_keys_estimate Estimated total live keys across all databases.\n\
# TYPE xrockscache_keys_estimate gauge\n\
xrockscache_keys_estimate {}\n\
# HELP xrockscache_active_databases Number of lazily opened RocksDB databases.\n\
# TYPE xrockscache_active_databases gauge\n\
xrockscache_active_databases {}\n\
# HELP xrockscache_live_data_bytes Estimated live data bytes across all databases.\n\
# TYPE xrockscache_live_data_bytes gauge\n\
xrockscache_live_data_bytes {}\n\
# HELP xrockscache_disk_usage_bytes Current RocksDB directory disk usage in bytes.\n\
# TYPE xrockscache_disk_usage_bytes gauge\n\
xrockscache_disk_usage_bytes {}\n\
# HELP xrockscache_disk_free_bytes Available free space on data filesystem in bytes.\n\
# TYPE xrockscache_disk_free_bytes gauge\n\
xrockscache_disk_free_bytes {}\n\
# HELP xrockscache_disk_budget_bytes Configured RocksDB disk budget in bytes.\n\
# TYPE xrockscache_disk_budget_bytes gauge\n\
xrockscache_disk_budget_bytes {}\n\
# HELP xrockscache_disk_usage_ratio Ratio of disk_usage_bytes to disk_budget_bytes.\n\
# TYPE xrockscache_disk_usage_ratio gauge\n\
xrockscache_disk_usage_ratio {:.6}\n\
# HELP xrockscache_disk_watermark_level Disk watermark state (0=normal, 1=warn, 2=slowdown, 3=reject).\n\
# TYPE xrockscache_disk_watermark_level gauge\n\
xrockscache_disk_watermark_level {}\n\
# HELP xrockscache_write_rate_limit_bytes_per_sec Configured foreground write rate limit in bytes/sec.\n\
# TYPE xrockscache_write_rate_limit_bytes_per_sec gauge\n\
xrockscache_write_rate_limit_bytes_per_sec {}\n\
# HELP xrockscache_rocksdb_block_cache_bytes Configured shared RocksDB Block Cache capacity in bytes.\n\
# TYPE xrockscache_rocksdb_block_cache_bytes gauge\n\
xrockscache_rocksdb_block_cache_bytes {}\n\
# HELP xrockscache_rocksdb_block_cache_usage_bytes Current shared RocksDB Block Cache usage in bytes.\n\
# TYPE xrockscache_rocksdb_block_cache_usage_bytes gauge\n\
xrockscache_rocksdb_block_cache_usage_bytes {}\n\
# HELP xrockscache_rocksdb_memtable_bytes Current RocksDB active memtable size in bytes.\n\
# TYPE xrockscache_rocksdb_memtable_bytes gauge\n\
xrockscache_rocksdb_memtable_bytes {}\n\
# HELP xrockscache_rocksdb_immutable_memtables Number of unflushed immutable memtables.\n\
# TYPE xrockscache_rocksdb_immutable_memtables gauge\n\
xrockscache_rocksdb_immutable_memtables {}\n\
# HELP xrockscache_rocksdb_l0_files Current number of RocksDB L0 SST files.\n\
# TYPE xrockscache_rocksdb_l0_files gauge\n\
xrockscache_rocksdb_l0_files {}\n\
# HELP xrockscache_rocksdb_pending_compaction_bytes Estimated pending RocksDB compaction bytes.\n\
# TYPE xrockscache_rocksdb_pending_compaction_bytes gauge\n\
xrockscache_rocksdb_pending_compaction_bytes {}\n\
# HELP xrockscache_rocksdb_running_compactions Number of currently running RocksDB compactions.\n\
# TYPE xrockscache_rocksdb_running_compactions gauge\n\
xrockscache_rocksdb_running_compactions {}\n\
# HELP xrockscache_rocksdb_running_flushes Number of currently running RocksDB memtable flushes.\n\
# TYPE xrockscache_rocksdb_running_flushes gauge\n\
xrockscache_rocksdb_running_flushes {}\n\
# HELP xrockscache_rocksdb_background_errors_total Total RocksDB background errors.\n\
# TYPE xrockscache_rocksdb_background_errors_total counter\n\
xrockscache_rocksdb_background_errors_total {}\n\
# HELP xrockscache_rocksdb_blob_files_bytes Total size of RocksDB BlobDB files in bytes.\n\
# TYPE xrockscache_rocksdb_blob_files_bytes gauge\n\
xrockscache_rocksdb_blob_files_bytes {}",
        uptime_seconds,
        st.get_hits,
        st.get_misses,
        st.get_hit_ratio,
        m.set_ops,
        m.del_ops,
        st.keys_estimate,
        st.active_databases,
        st.live_data_bytes,
        st.disk_usage_bytes,
        st.disk_free_bytes,
        st.disk_budget_bytes,
        st.disk_usage_ratio,
        wm_code,
        st.write_rate_bytes_sec,
        st.rocksdb_block_cache_bytes,
        st.rocksdb_block_cache_usage_bytes,
        st.rocksdb_memtable_bytes,
        st.rocksdb_immutable_memtables,
        l0_files,
        st.rocksdb_pending_compaction_bytes,
        st.rocksdb_num_running_compactions,
        st.rocksdb_num_running_flushes,
        st.rocksdb_background_errors,
        st.rocksdb_total_blob_file_size_bytes,
    );

    write_prom_histogram(
        &mut out,
        "xrockscache_get_duration_seconds",
        "Point GET latency distribution in seconds.",
        &m.get_latency,
    );
    write_prom_histogram(
        &mut out,
        "xrockscache_set_duration_seconds",
        "SET write latency distribution in seconds (including write-rate-mib pacing).",
        &m.set_latency,
    );

    out
}

async fn handle_health() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn send_raw_http_get(addr: std::net::SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            path
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[test]
    fn test_constant_time_eq_and_key_matching() {
        assert!(constant_time_eq(b"secret-1", b"secret-1"));
        assert!(!constant_time_eq(b"secret-1", b"secret-2"));
        assert!(!constant_time_eq(b"secret-1", b"secret-10"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));

        let keys = vec!["alpha".to_string(), "beta".to_string()];
        assert!(matches_any_key(&keys, "alpha"));
        assert!(matches_any_key(&keys, "beta"));
        assert!(!matches_any_key(&keys, "gamma"));
    }

    #[test]
    fn test_parse_http_api_keys_env_and_auth_header_edges() {
        // Test env var parsing for both HTTP_API_KEYS and XROCKSCACHE_HTTP_API_KEYS
        std::env::set_var("HTTP_API_KEYS", " k1 , , k2 ");
        std::env::remove_var("XROCKSCACHE_HTTP_API_KEYS");
        assert_eq!(
            parse_http_api_keys(),
            vec!["k1".to_string(), "k2".to_string()]
        );

        std::env::set_var("HTTP_API_KEYS", "   ");
        std::env::set_var("XROCKSCACHE_HTTP_API_KEYS", "alt-1,alt-2");
        assert_eq!(
            parse_http_api_keys(),
            vec!["alt-1".to_string(), "alt-2".to_string()]
        );

        std::env::remove_var("HTTP_API_KEYS");
        std::env::remove_var("XROCKSCACHE_HTTP_API_KEYS");
        assert!(parse_http_api_keys().is_empty());

        // Direct check_auth edge cases: empty Bearer token, Basic scheme, X-API-Key, api_key
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let state = HttpApiState {
            store,
            auth_keys: Arc::new(vec!["valid-key".to_string()]),
            concurrency_limit: Arc::new(Semaphore::new(4)),
            request_timeout: Duration::from_secs(5),
            started: Instant::now(),
        };
        let empty_params = HashMap::new();

        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer   ".parse().unwrap());
        assert_eq!(
            check_auth(&state, &h, &empty_params, "/get")
                .unwrap_err()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let mut h2 = HeaderMap::new();
        h2.insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());
        assert_eq!(
            check_auth(&state, &h2, &empty_params, "/get")
                .unwrap_err()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let mut h3 = HeaderMap::new();
        h3.insert("x-api-key", "valid-key".parse().unwrap());
        assert!(check_auth(&state, &h3, &empty_params, "/get").is_ok());

        let mut p = HashMap::new();
        p.insert("api_key".to_string(), "wrong".to_string());
        assert_eq!(
            check_auth(&state, &HeaderMap::new(), &p, "/ttl")
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn test_http_guard_middleware_timeout_and_concurrency_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());

        // 1. Timeout enforcement: handler sleeps 120ms while timeout is 30ms -> 408 Request Timeout.
        let timeout_state = HttpApiState {
            store: Arc::clone(&store),
            auth_keys: Arc::new(Vec::new()),
            concurrency_limit: Arc::new(Semaphore::new(8)),
            request_timeout: Duration::from_millis(30),
            started: Instant::now(),
        };
        let timeout_router = Router::new()
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    StatusCode::OK
                }),
            )
            .layer(middleware::from_fn_with_state(
                timeout_state.clone(),
                guard_middleware,
            ))
            .with_state(timeout_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);
        let srv_handle = tokio::spawn(async move {
            axum::serve(listener, timeout_router)
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await
        });

        let res = send_raw_http_get(addr, "/slow").await;
        assert!(res.starts_with("HTTP/1.1 408"), "unexpected reply: {}", res);
        let _ = tx.send(true);
        srv_handle.await.unwrap().unwrap();

        // 2. Concurrency limit: max 1 concurrent request, second simultaneous request -> 429.
        let limit_state = HttpApiState {
            store: Arc::clone(&store),
            auth_keys: Arc::new(Vec::new()),
            concurrency_limit: Arc::new(Semaphore::new(1)),
            request_timeout: Duration::from_secs(5),
            started: Instant::now(),
        };
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::channel::<()>(1);
        let release_notify = Arc::new(tokio::sync::Notify::new());
        let release_clone = Arc::clone(&release_notify);

        let limit_router = Router::new()
            .route(
                "/hold",
                get(move || {
                    let entered_tx = entered_tx.clone();
                    let release = Arc::clone(&release_clone);
                    async move {
                        let _ = entered_tx.send(()).await;
                        release.notified().await;
                        StatusCode::OK
                    }
                }),
            )
            .layer(middleware::from_fn_with_state(
                limit_state.clone(),
                guard_middleware,
            ))
            .with_state(limit_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = watch::channel(false);
        let srv_handle = tokio::spawn(async move {
            axum::serve(listener, limit_router)
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await
        });

        let first = tokio::spawn(send_raw_http_get(addr, "/hold"));
        entered_rx.recv().await.unwrap();

        let second_res = send_raw_http_get(addr, "/hold").await;
        assert!(
            second_res.starts_with("HTTP/1.1 429"),
            "expected 429, got: {}",
            second_res
        );

        release_notify.notify_one();
        let first_res = first.await.unwrap();
        assert!(
            first_res.starts_with("HTTP/1.1 200"),
            "expected 200, got: {}",
            first_res
        );

        let _ = tx.send(true);
        srv_handle.await.unwrap().unwrap();
        store.close().unwrap();
    }
}
