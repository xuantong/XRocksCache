# XRocksCache HTTP Read-Only Query Interface

## Overview

XRocksCache provides an independent HTTP read-only query interface, allowing clients to query cached data via standard HTTP protocol without supporting any write operations. This interface runs in parallel with the Redis RESP protocol server and uses an independent authorization key system.

## Quick Start

### 1. Enable HTTP Interface

Edit `xrockscache.conf`:

```ini
http-enabled yes
http-bind 127.0.0.1
http-port 8080
```

### 2. Configure Authorization Keys (Optional)

Set multiple authorization keys via environment variable (comma-separated):

```bash
export HTTP_API_KEYS="secret-key-1,secret-key-2,secret-key-3"
```

If `HTTP_API_KEYS` is not set, authentication is disabled for the HTTP interface.

### 3. Start Service

```bash
./target/release/xrockscache -c xrockscache.conf
```

## API Endpoints

All query endpoints support three authentication methods (in priority order):
1. `Authorization: Bearer <key>` HTTP header (case-insensitive scheme, e.g. `Bearer` / `bearer`)
2. `X-API-Key: <key>` HTTP header
3. URL parameter `?api_key=<key>`

### GET /get

Query the value of a single key.

**Request Parameters**:
- `key` (required): Key name to query
- `db` (optional, default `0`): Database index in `0 .. databases - 1`; invalid or out-of-range values return `400 Bad Request`

**Response Examples**:

```bash
# Success (key exists)
curl -H "Authorization: Bearer secret-key-1" \
  "http://localhost:8080/get?key=mykey&db=0"

{
  "key": "mykey",
  "value": "myvalue"
}

# Key not found
HTTP 404
{
  "key": "mykey",
  "value": null
}

# Missing authentication key
HTTP 401
{
  "error": "missing authentication key"
}

# Invalid key
HTTP 403
{
  "error": "invalid authentication key"
}
```

### GET /mget

Batch query multiple keys (maximum 64).

**Request Parameters**:
- `keys` (required): Comma-separated key names, e.g., `key1,key2,key3`
- `db` (optional, default `0`): Database index (`0 .. databases - 1`)

**Response Example**:

```bash
curl -H "X-API-Key: secret-key-1" \
  "http://localhost:8080/mget?keys=key1,key2,key3"

{
  "results": [
    {"key": "key1", "value": "value1"},
    {"key": "key2", "value": null},
    {"key": "key3", "value": "value3"}
  ]
}
```

### GET /exists

Check if multiple keys exist (maximum 64).

**Request Parameters**:
- `keys` (required): Comma-separated key names (maximum 64)
- `db` (optional, default `0`): Database index (`0 .. databases - 1`)

**Response Example**:

```bash
curl -H "Authorization: Bearer secret-key-1" \
  "http://localhost:8080/exists?keys=key1,key2,key3"

{
  "count": 2
}
```

### GET /ttl

Query the remaining TTL of a key (in seconds).

**Request Parameters**:
- `key` (required): Key name to query
- `db` (optional, default `0`): Database index (`0 .. databases - 1`)

**Response Example**:

```bash
curl -H "Authorization: Bearer secret-key-1" \
  "http://localhost:8080/ttl?key=mykey"

{
  "key": "mykey",
  "ttl_seconds": 3600
}

# Returns -1/-2 when no TTL or key doesn't exist
{
  "key": "mykey",
  "ttl_seconds": -1
}
```

### GET /status

Query current cache runtime status, read hit ratio, disk watermark level, and RocksDB metrics (uses the same authentication rules as `/get`).

**Response Example**:

```bash
curl -H "Authorization: Bearer secret-key-1" \
  "http://localhost:8080/status"

{
  "uptime_seconds": 3600,
  "state": "ok",
  "databases": 16,
  "active_databases": 2,
  "db_keys": {
    "db0": 100000,
    "db1": 20000
  },
  "keys_estimate": 120000,
  "live_data_bytes": 134217728,
  "get_hits": 95000,
  "get_misses": 5000,
  "get_hit_ratio": 0.95,
  "disk_watermark_level": "normal",
  "disk_usage_bytes": 150994944,
  "disk_free_bytes": 85899345920,
  "disk_budget_bytes": 85899345920,
  "disk_usage_ratio": 0.00175,
  "disk_warn_watermark_bytes": 73014444032,
  "disk_slowdown_watermark_bytes": 77309411328,
  "disk_reject_watermark_bytes": 81604378624,
  "disk_reserve_bytes": 2147483648,
  "disk_sample_failed": false,
  "write_rate_bytes_sec": 36700160,
  "rocksdb_compression": "lz4",
  "rocksdb_memtable_bytes": 67108864,
  "rocksdb_immutable_memtables": 0,
  "rocksdb_l0_files": "1",
  "rocksdb_pending_compaction_bytes": 0,
  "rocksdb_num_running_compactions": 0,
  "rocksdb_num_running_flushes": 0,
  "rocksdb_background_errors": 0,
  "rocksdb_oldest_sst_age_sec": 42,
  "rocksdb_block_cache_bytes": 1749107834,
  "rocksdb_write_buffer_bytes": 268435456,
  "rocksdb_blob_files_enabled": true,
  "rocksdb_blob_gc_enabled": true,
  "max_key_bytes": 524288,
  "max_value_bytes": 5242880,
  "max_ttl_seconds": 1296000
}
```

### GET /metrics

Standard Prometheus scrape endpoint (`text/plain; version=0.0.4; charset=utf-8`) exposing hit ratio, GET/SET latency histograms (`xrockscache_get_duration_seconds`, `xrockscache_set_duration_seconds`), Block Cache utilization, Blob total bytes, L0 file count, pending compaction bytes, and disk watermark level. Ready to import into Grafana via [deploy/grafana-dashboard.json](../deploy/grafana-dashboard.json).

```bash
curl -H "Authorization: Bearer secret-key-1" "http://localhost:8080/metrics"
```

### GET /health

Health check endpoint (no authentication required).

**Response Example**:

```bash
curl "http://localhost:8080/health"

{
  "status": "ok"
}
```

## Authentication Methods Comparison

| Method | Advantages | Use Cases |
|--------|-----------|-----------|
| `Authorization: Bearer` | Standard HTTP authentication | Production, RESTful-compliant clients |
| `X-API-Key` | Simple and intuitive | Internal services, custom clients |
| URL parameter `?api_key=` | No header setup needed | Quick testing, browser access |

**Security Recommendations**:
- Prefer `Authorization: Bearer` or `X-API-Key` in production
- URL parameter exposes keys in logs; use only for development/testing
- Handle HTTPS at reverse proxy layer (e.g., Nginx)

## Error Codes

| HTTP Status | Description |
|------------|-------------|
| 200 | Success |
| 400 | Bad request (missing/invalid parameters) |
| 401 | Missing authentication key |
| 403 | Invalid authentication key |
| 404 | Key not found (GET endpoint only) |
| 405 | Method not allowed (only GET supported) |
| 408 | Request timed out |
| 429 | Too many concurrent requests |
| 500 | Internal server error |

## Configuration

### Config File Options

```ini
# Enable HTTP interface
http-enabled yes|no

# HTTP bind address
http-bind 127.0.0.1

# HTTP port
http-port 8080
```

### Environment Variables

```bash
# HTTP API authorization keys (comma-separated)
HTTP_API_KEYS="key1,key2,key3"

# Or use prefixed variable name
XROCKSCACHE_HTTP_API_KEYS="key1,key2,key3"
```

## Performance Characteristics

- **Zero-copy**: HTTP interface directly shares the Store instance with RESP server
- **Independent port**: HTTP and RESP traffic are physically isolated
- **Read-only enforcement**: Protocol layer enforces read-only; no write operations possible via HTTP
- **Timeout & concurrency protection**:
  - Request timeout: 30 seconds by default (returns `408 Request Timeout`)
  - Concurrency limit: bounded by `maxclients` (capped at 256, returns `429 Too Many Requests`)

## Comparison with RESP Protocol

| Feature | HTTP Interface | RESP Protocol |
|---------|---------------|---------------|
| Protocol | HTTP/1.1 JSON | Redis RESP2 |
| Operations | GET/MGET/EXISTS/TTL/STATUS/HEALTH | GET/SET/DEL/EXPIRE/INFO/... |
| Auth | HTTP standard auth | Redis AUTH command |
| Clients | curl/any HTTP client | redis-cli/Redis client libraries |
| Performance | Slightly lower (JSON overhead) | High (binary protocol) |
| Use Cases | Cross-language queries, monitoring | High-performance caching |

## Usage Examples

### Python

```python
import requests

headers = {"Authorization": "Bearer secret-key-1"}

# Single key query
resp = requests.get("http://localhost:8080/get", 
                    params={"key": "mykey"}, 
                    headers=headers)
print(resp.json())

# Batch query
resp = requests.get("http://localhost:8080/mget",
                    params={"keys": "key1,key2,key3"},
                    headers=headers)
print(resp.json())
```

### JavaScript (Node.js)

```javascript
const axios = require('axios');

const client = axios.create({
  baseURL: 'http://localhost:8080',
  headers: {'X-API-Key': 'secret-key-1'}
});

// Single key query
const resp = await client.get('/get', {params: {key: 'mykey'}});
console.log(resp.data);

// Batch query
const resp2 = await client.get('/mget', {params: {keys: 'key1,key2,key3'}});
console.log(resp2.data);
```

### Java (Spring RestTemplate)

```java
RestTemplate restTemplate = new RestTemplate();
HttpHeaders headers = new HttpHeaders();
headers.set("Authorization", "Bearer secret-key-1");

String url = "http://localhost:8080/get?key=mykey";
HttpEntity<String> entity = new HttpEntity<>(headers);

ResponseEntity<Map> response = restTemplate.exchange(
    url, HttpMethod.GET, entity, Map.class);
System.out.println(response.getBody());
```

## Troubleshooting

### Startup error "address already in use"

HTTP port conflicts with another service. Change `http-port` configuration.

### Request returns 401

Check if `HTTP_API_KEYS` environment variable is set, or if the key is correctly passed in the request.

### Request returns 403

Provided key is not in the authorization list. Verify `HTTP_API_KEYS` configuration.

### Performance lower than RESP protocol

HTTP interface is designed for cross-language integration and monitoring scenarios. Use RESP protocol for performance-sensitive operations.

## Limitations

1. **Read-only**: HTTP interface does not support SET/DEL/EXPIRE or other write operations
2. **Batch limit**: Both MGET and EXISTS support a maximum of 64 keys
3. **Value size**: Inherits Store layer limit (max 5MiB)
4. **Concurrency**: Bounded by `maxclients` (capped at 256 by default)
5. **Protocol version**: Only HTTP/1.1 supported, no HTTP/2
