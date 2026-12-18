#![cfg(feature = "rocksdb-store")]

use std::thread;
use std::time::{Duration, Instant};

use tempfile::tempdir;
use xrockscache::store::tuning::{GIB, MIB};
use xrockscache::store::{
    build_rocksdb_tuning, decode_value, encode_value, glob_match, ResourceProfile, SetMode,
    SetOptions, Store, StoreOptions, WriteLimiter, MAX_KEY_BYTES, MAX_TTL, MAX_VALUE_BYTES,
};

#[test]
fn test_encode_decode_value_format() {
    let encoded = encode_value(b"hello", 123_456_789);
    assert_eq!(&encoded[0..4], b"XRC1");
    assert_eq!(encoded[4], 1);
    let (val, exp, expired) = decode_value(&encoded, 100_000).unwrap();
    assert_eq!(val.as_deref(), Some(b"hello".as_slice()));
    assert_eq!(exp, 123_456_789);
    assert!(!expired);

    let (val2, _, expired2) = decode_value(&encoded, 123_456_789).unwrap();
    assert!(val2.is_none());
    assert!(expired2);
}

#[test]
fn test_rocksdb_tuning_4c8g() {
    let tuning = build_rocksdb_tuning(ResourceProfile {
        cpu_cores: 4,
        memory_bytes: 8 * GIB,
        disk_free_bytes: 100 * GIB,
        disk_used_bytes: 0,
        disk_budget_bytes: 0,
    });
    assert!(tuning.auto_tuned);
    assert_eq!(tuning.compression, "lz4");
    assert_eq!(tuning.disk_budget_bytes, 80 * GIB);
    assert_eq!(tuning.max_background_jobs, 5);
    assert_eq!(tuning.max_subcompactions, 1);
    assert!(tuning.enable_blob_files);
    assert!(tuning.enable_blob_garbage_collection);
    assert!(tuning.block_cache_size_bytes <= 2 * GIB);
    assert!(tuning.write_buffer_size_bytes >= 64 * MIB);
    assert!(tuning.rate_limiter_bytes_per_sec >= 16 * MIB);
    assert!(tuning.max_write_buffer_number >= 4);

    // 2C4G + 100GiB profile: base rate_limiter stays proportional without a hardcoded 64MiB floor,
    // and Store::open_with_options scales background rate to >= 2x foreground write_rate_mib.
    let tuning_2c4g = build_rocksdb_tuning(ResourceProfile {
        cpu_cores: 2,
        memory_bytes: 4 * GIB,
        disk_free_bytes: 100 * GIB,
        disk_used_bytes: 0,
        disk_budget_bytes: 0,
    });
    assert_eq!(tuning_2c4g.max_background_jobs, 3);
    assert_eq!(tuning_2c4g.rate_limiter_bytes_per_sec, 16 * MIB);
    assert!(tuning_2c4g.max_write_buffer_number >= 4);

    // Low foreground write_rate_mib (10 MiB/s) -> background scales gently to 20 MiB/s (not 64 MiB/s).
    let dir_low = tempdir().unwrap();
    let store_low = Store::open_with_options(
        dir_low.path(),
        StoreOptions {
            write_rate_mib: 10,
            tuning: Some(tuning_2c4g.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let bg_low: u64 = store_low
        .stats()
        .get("rocksdb_rate_limiter_bytes_sec")
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(bg_low, 20 * MIB);
    store_low.close().unwrap();

    // Higher foreground write_rate_mib (50 MiB/s) -> background scales to 100 MiB/s.
    let dir_hi = tempdir().unwrap();
    let store_hi = Store::open_with_options(
        dir_hi.path(),
        StoreOptions {
            write_rate_mib: 50,
            tuning: Some(tuning_2c4g),
            ..Default::default()
        },
    )
    .unwrap();
    let bg_hi: u64 = store_hi
        .stats()
        .get("rocksdb_rate_limiter_bytes_sec")
        .unwrap()
        .parse()
        .unwrap();
    assert!(bg_hi >= 100 * MIB);
    store_hi.close().unwrap();
}

#[test]
fn test_write_limiter() {
    let limiter = WriteLimiter::new(1024);
    assert!(limiter.wait(-1).is_err());
    assert!(limiter.wait(2048).is_err());
    assert!(limiter.wait(100).is_ok());
}

#[test]
fn test_store_crud_ttl_and_compaction() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();

    // Basic SET / GET
    let (old, stored) = store.set(b"k1", b"v1", SetOptions::default()).unwrap();
    assert!(old.is_none());
    assert!(stored);
    assert_eq!(store.get(b"k1").as_deref(), Some(b"v1".as_slice()));

    // NX / XX / GET
    let (old, stored) = store
        .set(
            b"k1",
            b"v2",
            SetOptions {
                mode: SetMode::NX,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!stored);
    assert_eq!(old.as_deref(), Some(b"v1".as_slice()));

    let (old, stored) = store
        .set(
            b"k1",
            b"v2",
            SetOptions {
                mode: SetMode::XX,
                get: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(stored);
    assert_eq!(old.as_deref(), Some(b"v1".as_slice()));
    assert_eq!(store.get(b"k1").as_deref(), Some(b"v2".as_slice()));

    // MSET / MGET / EXISTS / DEL
    store.mset(&[(b"a", b"1"), (b"b", b"2")]).unwrap();
    let mget = store.mget(&[b"a", b"missing", b"b"]).unwrap();
    assert_eq!(mget[0].as_deref(), Some(b"1".as_slice()));
    assert!(mget[1].is_none());
    assert_eq!(mget[2].as_deref(), Some(b"2".as_slice()));
    assert_eq!(store.exists(&[b"a", b"b", b"missing"]), 2);
    assert_eq!(store.del(&[b"a", b"a", b"missing"]).unwrap(), 1);
    assert!(store.get(b"a").is_none());

    // INCRBY & overflow
    assert_eq!(store.incr_by(b"counter", 5).unwrap(), 5);
    assert_eq!(store.incr_by(b"counter", -2).unwrap(), 3);
    assert!(store.incr_by(b"k1", 1).is_err());

    // Guardrails
    assert!(store.set(b"", b"v", SetOptions::default()).is_err());
    let big_key = vec![b'k'; MAX_KEY_BYTES + 1];
    assert!(store.set(&big_key, b"v", SetOptions::default()).is_err());
    let big_val = vec![b'v'; MAX_VALUE_BYTES + 1];
    assert!(store.set(b"k", &big_val, SetOptions::default()).is_err());
    assert!(store
        .set(
            b"k",
            b"v",
            SetOptions {
                ttl: Some(MAX_TTL + Duration::from_secs(1)),
                ..Default::default()
            }
        )
        .is_err());

    // Short TTL expiration + Flush + CompactRange
    store
        .set(
            b"ephemeral",
            b"bye",
            SetOptions {
                ttl: Some(Duration::from_millis(80)),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(store.get(b"ephemeral").is_some());
    thread::sleep(Duration::from_millis(120));
    assert!(store.get(b"ephemeral").is_none());
    store.flush().unwrap();
    store.compact_range(None, None).unwrap();

    // Stats & structured status snapshot populated
    let st = store.status().unwrap();
    assert_eq!(st.state, "ok");
    assert_eq!(st.rocksdb_compression, "lz4");
    assert_eq!(st.disk_watermark_level, "normal");
    assert!(st.get_hits >= 5);
    assert!(st.get_misses >= 3);
    assert!(st.get_hit_ratio > 0.0 && st.get_hit_ratio < 1.0);
    assert_eq!(st.max_key_bytes, MAX_KEY_BYTES);
    assert_eq!(st.max_value_bytes, MAX_VALUE_BYTES);
    assert_eq!(st.max_ttl_seconds, MAX_TTL.as_secs());

    let stats = store.stats();
    assert_eq!(
        stats.get("rocksdb_compression").map(String::as_str),
        Some("lz4")
    );
    assert_eq!(
        stats.get("active_expire_enabled").map(String::as_str),
        Some("false")
    );
    assert_eq!(
        stats.get("disk_watermark_level").map(String::as_str),
        Some("normal")
    );
    assert_eq!(
        stats.get("get_hits").map(String::as_str),
        Some(st.get_hits.to_string().as_str())
    );
    assert_eq!(
        stats.get("get_misses").map(String::as_str),
        Some(st.get_misses.to_string().as_str())
    );

    store.close().unwrap();
    assert!(store.get_with_error(b"k1").is_err());
    assert!(store.status().is_err());
}

#[test]
fn test_expire_under_low_write_rate_limit() {
    let dir = tempdir().unwrap();
    let store = Store::open_with_options(
        dir.path(),
        StoreOptions {
            write_rate_mib: 5,
            ..Default::default()
        },
    )
    .unwrap();

    store
        .set(b"k1", b"small-value", SetOptions::default())
        .unwrap();

    // Previously EXPIRE pre-charged 5MiB + key + 20 bytes which always failed at write_rate_mib = 5.
    for _ in 0..20 {
        assert!(store.expire(b"k1", Duration::from_secs(120)).unwrap());
    }
    let (ttl, exists, has_ttl) = store.ttl(b"k1");
    assert!(exists);
    assert!(has_ttl);
    assert!(ttl > Duration::from_secs(60));

    // Missing key returns Ok(false).
    assert!(!store.expire(b"missing", Duration::from_secs(60)).unwrap());

    // Zero TTL deletes the key immediately.
    assert!(store.expire(b"k1", Duration::ZERO).unwrap());
    assert!(store.get(b"k1").is_none());

    store.close().unwrap();
}

#[test]
fn test_invalid_params_do_not_consume_write_budget() {
    let dir = tempdir().unwrap();
    let store = Store::open_with_options(
        dir.path(),
        StoreOptions {
            write_rate_mib: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let payload = vec![b'x'; 512 * 1024];
    let started = Instant::now();
    for _ in 0..20 {
        // Invalid TTL / KEEPTTL+TTL / empty key must all fail before touching WriteLimiter.
        assert!(store
            .set(
                b"k",
                &payload,
                SetOptions {
                    ttl: Some(MAX_TTL + Duration::from_secs(1)),
                    ..Default::default()
                }
            )
            .is_err());
        assert!(store
            .set(
                b"k",
                &payload,
                SetOptions {
                    ttl: Some(Duration::from_secs(10)),
                    keep_ttl: true,
                    ..Default::default()
                }
            )
            .is_err());
        assert!(store.set(b"", &payload, SetOptions::default()).is_err());
        assert!(store
            .expire(b"k", MAX_TTL + Duration::from_secs(1))
            .is_err());
        assert!(store.expire(b"", Duration::from_secs(10)).is_err());
        assert!(store.incr_by(b"", 1).is_err());
    }
    // None of those invalid requests should have slept or exhausted the 1MiB/s budget.
    assert!(started.elapsed() < Duration::from_millis(200));
    assert!(store.set(b"valid", b"ok", SetOptions::default()).is_ok());

    store.close().unwrap();
}

#[test]
fn test_store_edge_cases_decode_tuning_and_write_limiter() {
    // decode_value corruption errors
    assert!(decode_value(b"short", 0).is_err());
    let mut bad_magic = encode_value(b"a", 0);
    bad_magic[0] = b'Z';
    assert!(decode_value(&bad_magic, 0).is_err());
    let mut bad_ver = encode_value(b"a", 0);
    bad_ver[4] = 99;
    assert!(decode_value(&bad_ver, 0).is_err());
    let mut bad_len = encode_value(b"ab", 0);
    bad_len.pop();
    assert!(decode_value(&bad_len, 0).is_err());

    // Zero/unknown profile fields & Display impl
    let t = build_rocksdb_tuning(ResourceProfile::default());
    assert!(t.auto_tuned);
    assert!(t.to_string().contains("compression=lz4"));

    // WriteLimiter queue > 1s rejection
    let limiter = WriteLimiter::new(1000);
    assert_eq!(limiter.bytes_per_second(), 1000);
    // Zero-rate limiter rejects
    assert!(WriteLimiter::new(0).wait(10).is_err());
    assert!(limiter.wait(600).is_ok());

    // Invalid write_rate_mib on open
    let dir = tempdir().unwrap();
    assert!(Store::open_with_options(
        dir.path(),
        StoreOptions {
            write_rate_mib: 2048,
            ..Default::default()
        }
    )
    .is_err());

    let store = Store::open(dir.path()).unwrap();

    // SET XX on missing key returns (None, false)
    let (old, stored) = store
        .set(
            b"absent",
            b"val",
            SetOptions {
                mode: SetMode::XX,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(old.is_none());
    assert!(!stored);

    // KEEPTTL preserves existing expiration
    store
        .set(
            b"keep",
            b"v1",
            SetOptions {
                ttl: Some(Duration::from_secs(300)),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .set(
            b"keep",
            b"v2",
            SetOptions {
                keep_ttl: true,
                ..Default::default()
            },
        )
        .unwrap();
    let (rem, exists, has_ttl) = store.ttl(b"keep");
    assert!(exists && has_ttl && rem <= Duration::from_secs(300) && rem > Duration::from_secs(200));

    // DBSIZE works while open and returns 0 after close
    let _ = store.dbsize();

    // MGET > 16MiB response cap
    let big_val = vec![b'z'; 4 * 1024 * 1024];
    for i in 0..5 {
        let k = format!("big{}", i);
        store
            .set(k.as_bytes(), &big_val, SetOptions::default())
            .unwrap();
    }
    let mget_err = store.mget(&[b"big0", b"big1", b"big2", b"big3", b"big4"]);
    assert!(mget_err.is_err());

    // INCR overflow
    store
        .set(
            b"max_i64",
            i64::MAX.to_string().as_bytes(),
            SetOptions::default(),
        )
        .unwrap();
    assert!(store.incr_by(b"max_i64", 1).is_err());

    store.close().unwrap();
    assert_eq!(store.dbsize(), 0);
    assert!(store.stats().is_empty());
    assert!(store.flush().is_err());
    assert!(store.compact_range(None, None).is_err());
}

#[test]
fn test_multi_db_isolation_lazy_open_and_persistence() {
    let dir = tempdir().unwrap();

    // Reject invalid databases count (> MAX_DATABASES)
    assert!(Store::open_with_options(
        dir.path(),
        StoreOptions {
            databases: 257,
            ..Default::default()
        }
    )
    .is_err());

    {
        let store = Store::open_with_options(
            dir.path(),
            StoreOptions {
                databases: 4,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(store.databases(), 4);

        let rocks_root = dir.path().join("rocksdb");
        assert!(rocks_root.join("db0").is_dir());
        assert!(!rocks_root.join("db1").exists());
        assert!(!rocks_root.join("db2").exists());

        // Read/no-op operations on unopened valid db2 must succeed without creating files.
        assert!(store.get_in_db(2, b"k").is_none());
        assert_eq!(
            store.mget_in_db(2, &[b"k1", b"k2"]).unwrap(),
            vec![None, None]
        );
        assert_eq!(store.exists_with_error_in_db(2, &[b"k1"]).unwrap(), 0);
        assert_eq!(store.del_in_db(2, &[b"k1"]).unwrap(), 0);
        assert!(!store
            .expire_in_db(2, b"k1", Duration::from_secs(60))
            .unwrap());
        assert!(!store.expire_in_db(2, b"k1", Duration::ZERO).unwrap());
        assert_eq!(
            store.ttl_with_error_in_db(2, b"k1").unwrap(),
            (Duration::ZERO, false, false)
        );
        assert_eq!(store.dbsize_in_db(2), 0);
        assert_eq!(store.dbsize_in_db(99), 0);
        assert!(!rocks_root.join("db2").exists());

        // Write isolated values under the same key in db0 and db1.
        store
            .set_in_db(0, b"shared", b"v0", SetOptions::default())
            .unwrap();
        store
            .set_in_db(1, b"shared", b"v1", SetOptions::default())
            .unwrap();
        assert!(rocks_root.join("db1").is_dir());
        assert!(!rocks_root.join("db2").exists());

        assert_eq!(
            store.get_in_db(0, b"shared").as_deref(),
            Some(b"v0".as_slice())
        );
        assert_eq!(
            store.get_in_db(1, b"shared").as_deref(),
            Some(b"v1".as_slice())
        );
        assert!(store.get_in_db(2, b"shared").is_none());

        // MSET / INCRBY / EXPIRE / DEL in db1 do not leak to db0.
        store
            .mset_in_db(1, &[(b"m1", b"a"), (b"m2", b"b")])
            .unwrap();
        assert_eq!(store.incr_by_in_db(1, b"cnt", 10).unwrap(), 10);
        assert_eq!(store.incr_by_in_db(0, b"cnt", 1).unwrap(), 1);
        assert!(store
            .expire_in_db(1, b"m1", Duration::from_secs(120))
            .unwrap());
        assert_eq!(store.del_in_db(1, &[b"m2"]).unwrap(), 1);
        assert_eq!(
            store.exists_with_error_in_db(1, &[b"m1", b"m2"]).unwrap(),
            1
        );
        assert_eq!(store.exists_with_error_in_db(0, &[b"m1"]).unwrap(), 0);

        // Out-of-range db index rejected across all operations.
        assert!(store
            .set_in_db(4, b"k", b"v", SetOptions::default())
            .is_err());
        assert!(store.get_with_error_in_db(4, b"k").is_err());
        assert!(store.mget_in_db(4, &[b"k"]).is_err());
        assert!(store.mset_in_db(4, &[(b"k", b"v")]).is_err());
        assert!(store.del_in_db(4, &[b"k"]).is_err());
        assert!(store.exists_with_error_in_db(4, &[b"k"]).is_err());
        assert!(store
            .expire_in_db(4, b"k", Duration::from_secs(10))
            .is_err());
        assert!(store.ttl_with_error_in_db(4, b"k").is_err());
        assert!(store.incr_by_in_db(4, b"k", 1).is_err());

        // Status reflects total configured DBs and active opened DBs.
        store.flush().unwrap();
        let st = store.status().unwrap();
        assert_eq!(st.databases, 4);
        assert_eq!(st.active_databases, 2);
        assert!(st.db_keys.contains_key("db0"));
        assert!(st.db_keys.contains_key("db1"));
        assert!(!st.db_keys.contains_key("db2"));

        store.close().unwrap();
    }

    // Reopen and verify persisted db0 & db1 are automatically restored while db2 remains absent.
    let reopened = Store::open_with_options(
        dir.path(),
        StoreOptions {
            databases: 4,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        reopened.get_in_db(0, b"shared").as_deref(),
        Some(b"v0".as_slice())
    );
    assert_eq!(
        reopened.get_in_db(1, b"shared").as_deref(),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        reopened.get_in_db(1, b"cnt").as_deref(),
        Some(b"10".as_slice())
    );
    let st = reopened.status().unwrap();
    assert_eq!(st.databases, 4);
    assert_eq!(st.active_databases, 2);
    assert!(st.db_keys.contains_key("db0"));
    assert!(st.db_keys.contains_key("db1"));
    reopened.close().unwrap();
}

#[test]
fn test_glob_match_and_store_scan_strlen() {
    assert!(glob_match(b"*", b"anything"));
    assert!(glob_match(b"user:*", b"user:123"));
    assert!(!glob_match(b"user:*", b"order:123"));
    assert!(glob_match(b"k?", b"k1"));
    assert!(!glob_match(b"k?", b"k12"));
    assert!(glob_match(b"h[ae]llo", b"hello"));
    assert!(!glob_match(b"h[ae]llo", b"hillo"));
    assert!(glob_match(b"h[^e]llo", b"hallo"));
    assert!(!glob_match(b"h[^e]llo", b"hello"));
    assert!(glob_match(b"v[0-9]", b"v7"));
    assert!(!glob_match(b"v[0-9]", b"va"));
    assert!(glob_match(b"a\\*b", b"a*b"));
    assert!(!glob_match(b"a\\*b", b"axxb"));
    assert!(glob_match(b"bad[", b"bad["));

    let dir = tempdir().unwrap();
    let store = Store::open_with_options(
        dir.path(),
        StoreOptions {
            databases: 4,
            ..Default::default()
        },
    )
    .unwrap();

    for i in 0..12 {
        let k = format!("user:{:02}", i);
        store
            .set_in_db(0, k.as_bytes(), b"val", SetOptions::default())
            .unwrap();
    }
    store
        .set_in_db(0, b"order:01", b"12345", SetOptions::default())
        .unwrap();
    store
        .set_in_db(
            0,
            b"user:expired",
            b"gone",
            SetOptions {
                ttl: Some(Duration::from_millis(60)),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .set_in_db(1, b"user:db1", b"isolated", SetOptions::default())
        .unwrap();

    thread::sleep(Duration::from_millis(90));

    // STRLEN checks live record length, expired/missing/unopened DB return 0
    assert_eq!(store.strlen_in_db(0, b"order:01").unwrap(), 5);
    assert_eq!(store.strlen_in_db(0, b"user:expired").unwrap(), 0);
    assert_eq!(store.strlen_in_db(0, b"missing").unwrap(), 0);
    assert_eq!(store.strlen_in_db(2, b"anything").unwrap(), 0);
    assert_eq!(store.strlen_in_db(1, b"user:db1").unwrap(), 8);
    assert!(store.strlen_in_db(99, b"k").is_err());

    // Paginated SCAN across all live keys in db0 (COUNT=5)
    let mut cursor = 0u64;
    let mut collected: Vec<String> = Vec::new();
    loop {
        let (next, batch) = store.scan_in_db(0, cursor, None, 5).unwrap();
        for k in batch {
            collected.push(String::from_utf8(k).unwrap());
        }
        cursor = next;
        if cursor == 0 {
            break;
        }
    }
    assert_eq!(collected.len(), 13); // 12 user:* + 1 order:01, excluding expired & db1
    assert!(!collected.contains(&"user:expired".to_string()));
    assert!(!collected.contains(&"user:db1".to_string()));

    // Prefix-optimized MATCH SCAN in db0
    let (next, users) = store.scan_in_db(0, 0, Some(b"user:*"), 100).unwrap();
    assert_eq!(next, 0);
    assert_eq!(users.len(), 12);

    // Wildcard MATCH without literal prefix
    let (next, ends_01) = store.scan_in_db(0, 0, Some(b"*:01"), 100).unwrap();
    assert_eq!(next, 0);
    assert_eq!(ends_01.len(), 2); // order:01 and user:01

    // Unopened DB returns (0, []) without error; invalid cursor returns (0, [])
    assert_eq!(store.scan_in_db(2, 0, None, 10).unwrap(), (0, Vec::new()));
    assert_eq!(
        store.scan_in_db(0, 99999, None, 10).unwrap(),
        (0, Vec::new())
    );
    assert!(store.scan_in_db(4, 0, None, 10).is_err());

    store.close().unwrap();
    assert!(store.scan_in_db(0, 0, None, 10).is_err());
    assert!(store.strlen_in_db(0, b"order:01").is_err());
}
