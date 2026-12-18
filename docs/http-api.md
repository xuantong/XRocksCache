# XRocksCache HTTP 只读查询接口

## 概述

XRocksCache 提供独立的 HTTP 只读查询接口，允许客户端通过标准 HTTP 协议查询缓存数据，不支持任何写操作。该接口与 Redis RESP 协议服务端并行运行，使用独立的授权密钥体系。

## 快速开始

### 1. 启用 HTTP 接口

编辑 `xrockscache.conf`：

```ini
http-enabled yes
http-bind 127.0.0.1
http-port 8080
```

### 2. 配置授权密钥（可选）

通过环境变量设置多个授权密钥（逗号分隔）：

```bash
export HTTP_API_KEYS="secret-key-1,secret-key-2,secret-key-3"
```

如果未设置 `HTTP_API_KEYS`，HTTP 接口不启用鉴权。

### 3. 启动服务

```bash
./target/release/xrockscache -c xrockscache.conf
```

## API 端点

所有查询端点都支持三种鉴权方式（优先级从高到低）：
1. `Authorization: Bearer <key>` HTTP 头（scheme 不区分大小写，兼容 `Bearer` / `bearer`）
2. `X-API-Key: <key>` HTTP 头
3. URL 参数 `?api_key=<key>`

### GET /get

查询单个 key 的值。

**请求参数**：
- `key`（必填）：要查询的键名
- `db`（可选，默认 `0`）：数据库索引，有效范围 `0 .. databases - 1`，越界或非法值返回 `400 Bad Request`

**响应示例**：

```bash
# 成功（key 存在）
curl -H "Authorization: Bearer secret-key-1" \
  "http://localhost:8080/get?key=mykey&db=0"

{
  "key": "mykey",
  "value": "myvalue"
}

# key 不存在
HTTP 404
{
  "key": "mykey",
  "value": null
}

# 缺少鉴权密钥
HTTP 401
{
  "error": "missing authentication key"
}

# 密钥无效
HTTP 403
{
  "error": "invalid authentication key"
}
```

### GET /mget

批量查询多个 key 的值（最多 64 个）。

**请求参数**：
- `keys`（必填）：逗号分隔的键名列表，如 `key1,key2,key3`
- `db`（可选，默认 `0`）：数据库索引（`0 .. databases - 1`）

**响应示例**：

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

检查多个 key 是否存在（最多 64 个）。

**请求参数**：
- `keys`（必填）：逗号分隔的键名列表（最多 64 个）
- `db`（可选，默认 `0`）：数据库索引（`0 .. databases - 1`）

**响应示例**：

```bash
curl -H "Authorization: Bearer secret-key-1" \
  "http://localhost:8080/exists?keys=key1,key2,key3"

{
  "count": 2
}
```

### GET /ttl

查询 key 的剩余 TTL（秒）。

**请求参数**：
- `key`（必填）：要查询的键名
- `db`（可选，默认 `0`）：数据库索引（`0 .. databases - 1`）

**响应示例**：

```bash
curl -H "Authorization: Bearer secret-key-1" \
  "http://localhost:8080/ttl?key=mykey"

{
  "key": "mykey",
  "ttl_seconds": 3600
}

# 无 TTL 或 key 不存在时返回 -1/-2
{
  "key": "mykey",
  "ttl_seconds": -1
}
```

### GET /status

查询当前缓存运行状态、命中率、磁盘水位线与 RocksDB 指标（与 `/get` 共用鉴权规则）。

**响应示例**：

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

标准 Prometheus 指标抓取端点（`text/plain; version=0.0.4; charset=utf-8`），暴露命中率、GET/SET 延迟直方图（`xrockscache_get_duration_seconds`、`xrockscache_set_duration_seconds`）、Block Cache 使用率、Blob 文件总大小、L0 文件数、Pending Compaction 与磁盘水位线，可直接配合 [deploy/grafana-dashboard.json](../deploy/grafana-dashboard.json) 导入 Grafana 监控面板。

```bash
curl -H "Authorization: Bearer secret-key-1" "http://localhost:8080/metrics"
```

### GET /health

健康检查端点（无需鉴权）。

**响应示例**：

```bash
curl "http://localhost:8080/health"

{
  "status": "ok"
}
```

## 鉴权方式对比

| 方式 | 优势 | 适用场景 |
|------|------|---------|
| `Authorization: Bearer` | 标准 HTTP 认证方式 | 生产环境、符合 RESTful 规范的客户端 |
| `X-API-Key` | 简单直观 | 内部服务调用、自定义客户端 |
| URL 参数 `?api_key=` | 无需设置 header | 快速测试、浏览器直接访问 |

**安全建议**：
- 生产环境优先使用 `Authorization: Bearer` 或 `X-API-Key`
- URL 参数方式会在日志中暴露密钥，仅用于开发测试
- 建议在反向代理（如 Nginx）层统一处理 HTTPS

## 错误码

| HTTP 状态码 | 说明 |
|------------|------|
| 200 | 请求成功 |
| 400 | 请求参数错误（缺少必填参数、参数格式错误） |
| 401 | 未提供鉴权密钥 |
| 403 | 鉴权密钥无效 |
| 404 | key 不存在（仅 `/get` 端点） |
| 405 | HTTP 方法不支持（仅支持 GET） |
| 408 | 请求处理超时 |
| 429 | 并发请求数达到上限 |
| 500 | 服务器内部错误 |

## 配置说明

### 配置文件选项

```ini
# 是否启用 HTTP 接口
http-enabled yes|no

# HTTP 监听地址
http-bind 127.0.0.1

# HTTP 监听端口
http-port 8080
```

### 环境变量

```bash
# HTTP API 授权密钥（逗号分隔多个）
HTTP_API_KEYS="key1,key2,key3"

# 或使用带前缀的变量名
XROCKSCACHE_HTTP_API_KEYS="key1,key2,key3"
```

## 性能特性

- **零拷贝**：HTTP 接口直接共享 RESP 服务端的 Store 实例，无数据拷贝
- **独立端口**：HTTP 和 RESP 流量物理隔离，互不影响
- **只读限制**：协议层强制只读，无法通过 HTTP 接口执行写操作
- **超时与并发保护**：
  - 单请求超时：默认 30 秒（超时返回 `408 Request Timeout`）
  - 并发限流：按 `maxclients` 限制并发数（上限 256，超限返回 `429 Too Many Requests`）

## 与 RESP 协议对比

| 特性 | HTTP 接口 | RESP 协议 |
|------|-----------|----------|
| 协议 | HTTP/1.1 JSON | Redis RESP2 |
| 支持操作 | GET/MGET/EXISTS/TTL/STATUS/HEALTH | GET/SET/DEL/EXPIRE/INFO/... |
| 鉴权方式 | HTTP 标准认证 | Redis AUTH 命令 |
| 客户端 | curl/任意 HTTP 客户端 | redis-cli/Redis 客户端库 |
| 性能 | 略低（JSON 序列化开销） | 高（二进制协议） |
| 适用场景 | 跨语言查询、监控集成 | 高性能缓存操作 |

## 使用示例

### Python

```python
import requests

headers = {"Authorization": "Bearer secret-key-1"}

# 单键查询
resp = requests.get("http://localhost:8080/get", 
                    params={"key": "mykey"}, 
                    headers=headers)
print(resp.json())

# 批量查询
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

// 单键查询
const resp = await client.get('/get', {params: {key: 'mykey'}});
console.log(resp.data);

// 批量查询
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

## 故障排查

### 启动时报错 "address already in use"

HTTP 端口与其他服务冲突，修改 `http-port` 配置。

### 请求返回 401

检查是否设置了 `HTTP_API_KEYS` 环境变量，或者请求中是否正确传递了密钥。

### 请求返回 403

提供的密钥不在授权列表中，检查 `HTTP_API_KEYS` 配置是否正确。

### 性能不如 RESP 协议

HTTP 接口设计用于跨语言集成和监控场景，对性能敏感的业务请使用 RESP 协议。

## 限制与约束

1. **只读限制**：HTTP 接口不支持 SET/DEL/EXPIRE 等写操作
2. **批量限制**：MGET 与 EXISTS 均最多支持 64 个 key
3. **value 大小**：继承 Store 层限制（最大 5MiB）
4. **并发限制**：基于 `maxclients` 限流（默认上限 256）
5. **协议版本**：仅支持 HTTP/1.1，不支持 HTTP/2
