#![cfg(feature = "rocksdb-store")]

use std::sync::Arc;
use std::time::Duration;

use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use xrockscache::config::Config;
use xrockscache::httpapi::{HttpApiConfig, HttpApiServer};
use xrockscache::server::Server;
use xrockscache::store::{SetOptions, Store, StoreOptions};

async fn send_resp(stream: &mut TcpStream, cmd: &str) -> String {
    stream.write_all(cmd.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[tokio::test]
async fn test_resp_server_end_to_end() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());

    let mut cfg = Config::default();
    cfg.dir = dir.path().display().to_string();
    cfg.requirepass = "secret".to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);

    let srv = Server::new(cfg, Arc::clone(&store), "0.3.0-rust-test");
    let srv_ref = Arc::clone(&srv);
    let handle = tokio::spawn(async move { srv.serve(listener, rx).await });

    let mut conn = TcpStream::connect(addr).await.unwrap();

    // Unauthenticated PING must fail with NOAUTH
    let reply = send_resp(&mut conn, "*1\r\n$4\r\nPING\r\n").await;
    assert!(reply.starts_with("-NOAUTH"));

    // Wrong password
    let reply = send_resp(&mut conn, "*2\r\n$4\r\nAUTH\r\n$5\r\nwrong\r\n").await;
    assert!(reply.starts_with("-WRONGPASS"));

    // Correct password
    let reply = send_resp(&mut conn, "*2\r\n$4\r\nAUTH\r\n$6\r\nsecret\r\n").await;
    assert_eq!(reply, "+OK\r\n");

    // PING / ECHO / HELLO / SELECT / CLIENT / COMMAND (fast-path) + SET / GET / INCR / INFO
    let reply = send_resp(&mut conn, "*1\r\n$4\r\nPING\r\n").await;
    assert_eq!(reply, "+PONG\r\n");

    let reply = send_resp(&mut conn, "*2\r\n$4\r\nECHO\r\n$5\r\nhello\r\n").await;
    assert_eq!(reply, "$5\r\nhello\r\n");

    let reply = send_resp(&mut conn, "*2\r\n$5\r\nHELLO\r\n$1\r\n2\r\n").await;
    assert!(reply.contains("xrockscache"));

    let reply = send_resp(&mut conn, "*2\r\n$6\r\nSELECT\r\n$1\r\n0\r\n").await;
    assert_eq!(reply, "+OK\r\n");

    let reply = send_resp(&mut conn, "*1\r\n$7\r\nCOMMAND\r\n").await;
    assert_eq!(reply, "*0\r\n");

    let reply = send_resp(
        &mut conn,
        "*3\r\n$6\r\nCLIENT\r\n$7\r\nSETNAME\r\n$4\r\ntest\r\n",
    )
    .await;
    assert_eq!(reply, "+OK\r\n");

    let reply = send_resp(&mut conn, "*1\r\n$7\r\nUNKNOWN\r\n").await;
    assert!(reply.starts_with("-ERR unknown command"));

    let reply = send_resp(
        &mut conn,
        "*5\r\n$3\r\nSET\r\n$3\r\nfoo\r\n$3\r\nbar\r\n$2\r\nEX\r\n$2\r\n60\r\n",
    )
    .await;
    assert_eq!(reply, "+OK\r\n");

    let reply = send_resp(&mut conn, "*2\r\n$3\r\nGET\r\n$3\r\nfoo\r\n").await;
    assert_eq!(reply, "$3\r\nbar\r\n");

    let reply = send_resp(&mut conn, "*2\r\n$4\r\nINCR\r\n$3\r\ncnt\r\n").await;
    assert_eq!(reply, ":1\r\n");

    let reply = send_resp(&mut conn, "*1\r\n$4\r\nINFO\r\n").await;
    assert!(reply.contains("xrockscache_version:0.3.0-rust-test"));
    assert!(reply.contains("get_hits:1"));
    assert!(reply.contains("get_misses:0"));
    assert!(reply.contains("get_hit_ratio:1.0000"));
    assert!(reply.contains("disk_watermark_level:normal"));

    let reply = send_resp(&mut conn, "*1\r\n$4\r\nQUIT\r\n").await;
    assert_eq!(reply, "+OK\r\n");
    drop(conn);

    // Open and close multiple short-lived connections to verify JoinSet reaping and active counter.
    for _ in 0..5 {
        let mut c = TcpStream::connect(addr).await.unwrap();
        let r = send_resp(&mut c, "*2\r\n$4\r\nAUTH\r\n$6\r\nsecret\r\n").await;
        assert_eq!(r, "+OK\r\n");
        let r = send_resp(&mut c, "*1\r\n$4\r\nQUIT\r\n").await;
        assert_eq!(r, "+OK\r\n");
    }

    // Wait briefly for server tasks to reap and decrement active count back to 0.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while srv_ref.active_connections() != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(srv_ref.active_connections(), 0);

    let _ = tx.send(true);
    handle.await.unwrap().unwrap();
    store.close().unwrap();
}

async fn http_get(addr: std::net::SocketAddr, path: &str, extra_header: Option<&str>) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n",
        path
    );
    if let Some(h) = extra_header {
        req.push_str(h);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

#[tokio::test]
async fn test_http_api_readonly_and_auth() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    store
        .set(b"hello", b"world", SetOptions::default())
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = watch::channel(false);

    let api = HttpApiServer::new(HttpApiConfig {
        bind: "127.0.0.1".to_string(),
        port: addr.port(),
        store: Arc::clone(&store),
        auth_keys: vec!["k-valid".to_string()],
    });
    let router = api.router();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = rx.wait_for(|v| *v).await;
            })
            .await
    });

    // /health requires no auth
    let res = http_get(addr, "/health", None).await;
    assert!(res.starts_with("HTTP/1.1 200"));
    assert!(res.contains("\"status\":\"ok\""));

    // /get without auth -> 401
    let res = http_get(addr, "/get?key=hello", None).await;
    assert!(res.starts_with("HTTP/1.1 401"));

    // /get with invalid auth -> 403
    let res = http_get(addr, "/get?key=hello", Some("X-API-Key: wrong")).await;
    assert!(res.starts_with("HTTP/1.1 403"));

    // /get with Bearer auth (case-insensitive scheme) -> 200
    for header in [
        "Authorization: Bearer k-valid",
        "Authorization: bearer k-valid",
        "Authorization: BEARER k-valid",
    ] {
        let res = http_get(addr, "/get?key=hello", Some(header)).await;
        assert!(res.starts_with("HTTP/1.1 200"), "failed for {}", header);
        assert!(res.contains("\"value\":\"world\""));
    }

    // /exists with query param -> 200
    let res = http_get(addr, "/exists?keys=hello,nope&api_key=k-valid", None).await;
    assert!(res.starts_with("HTTP/1.1 200"));
    assert!(res.contains("\"count\":1"));

    // /exists with 64 keys -> 200, with 65 keys -> 400
    let keys_64 = (0..64)
        .map(|i| format!("k{}", i))
        .collect::<Vec<_>>()
        .join(",");
    let res = http_get(
        addr,
        &format!("/exists?keys={}&api_key=k-valid", keys_64),
        None,
    )
    .await;
    assert!(res.starts_with("HTTP/1.1 200"));

    // /exists with 65 keys -> 400
    let keys_65 = (0..65)
        .map(|i| format!("k{}", i))
        .collect::<Vec<_>>()
        .join(",");
    let res = http_get(
        addr,
        &format!("/exists?keys={}&api_key=k-valid", keys_65),
        None,
    )
    .await;
    assert!(res.starts_with("HTTP/1.1 400"));
    assert!(res.contains("maximum 64 allowed"));

    // Unauthenticated requests to /mget, /exists, /ttl, /status -> 401
    assert!(http_get(addr, "/mget?keys=hello", None)
        .await
        .starts_with("HTTP/1.1 401"));
    assert!(http_get(addr, "/exists?keys=hello", None)
        .await
        .starts_with("HTTP/1.1 401"));
    assert!(http_get(addr, "/ttl?key=hello", None)
        .await
        .starts_with("HTTP/1.1 401"));
    assert!(http_get(addr, "/status", None)
        .await
        .starts_with("HTTP/1.1 401"));

    // Authenticated /status -> 200 JSON with cache status, hit/miss, and disk watermark
    let status_res = http_get(addr, "/status", Some("Authorization: Bearer k-valid")).await;
    assert!(status_res.starts_with("HTTP/1.1 200"));
    assert!(status_res.contains("\"state\":\"ok\""));
    assert!(status_res.contains("\"disk_watermark_level\":\"normal\""));
    assert!(status_res.contains("\"get_hits\":3"));
    assert!(status_res.contains("\"rocksdb_compression\":\"lz4\""));
    assert!(status_res.contains("\"uptime_seconds\":"));

    let _ = tx.send(true);
    handle.await.unwrap().unwrap();
    store.close().unwrap();
}

fn encode_resp(args: &[&str]) -> String {
    let mut s = format!("*{}\r\n", args.len());
    for a in args {
        s.push_str(&format!("${}\r\n{}\r\n", a.len(), a));
    }
    s
}

#[tokio::test]
async fn test_resp_all_commands_and_error_branches() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());

    let mut cfg = Config::default();
    cfg.dir = dir.path().display().to_string();
    cfg.requirepass = "pw".to_string();
    let srv = Server::new(cfg, Arc::clone(&store), "0.3.0-test");

    let run_cmd = |args: &[&str], auth: &mut bool| -> (String, bool) {
        let raw: Vec<Vec<u8>> = args.iter().map(|s| s.as_bytes().to_vec()).collect();
        let mut buf = Vec::new();
        let quit = {
            let mut w = xrockscache::resp::Writer::unbuffered(&mut buf);
            let q = srv.execute(&mut w, &raw, auth);
            let _ = w.flush();
            q
        };
        (String::from_utf8(buf).unwrap(), quit)
    };

    // Empty args no-op
    let mut auth = false;
    assert_eq!(run_cmd(&[], &mut auth), ("".to_string(), false));

    // HELLO error branches before auth
    assert!(run_cmd(&["HELLO", "3"], &mut auth)
        .0
        .starts_with("-NOPROTO"));
    assert!(run_cmd(&["HELLO", "2", "AUTH", "default", "pw"], &mut auth)
        .0
        .starts_with("-ERR unsupported HELLO"));
    assert!(run_cmd(&["HELLO", "2"], &mut auth).0.starts_with("-NOAUTH"));

    // AUTH error & success branches
    assert!(run_cmd(&["AUTH"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert!(run_cmd(&["AUTH", "otheruser", "pw"], &mut auth)
        .0
        .starts_with("-WRONGPASS"));
    assert_eq!(run_cmd(&["AUTH", "default", "pw"], &mut auth).0, "+OK\r\n");
    assert!(auth);

    // PING with message, ECHO error, SELECT validation, CLIENT subcommands
    assert_eq!(run_cmd(&["PING", "yo"], &mut auth).0, "$2\r\nyo\r\n");
    assert!(run_cmd(&["ECHO"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert_eq!(run_cmd(&["SELECT", "1"], &mut auth).0, "+OK\r\n");
    assert!(run_cmd(&["SELECT"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert!(run_cmd(&["SELECT", "abc"], &mut auth)
        .0
        .starts_with("-ERR value is not an integer"));
    assert!(run_cmd(&["SELECT", "-1"], &mut auth)
        .0
        .starts_with("-ERR DB index is out of range"));
    assert!(run_cmd(&["SELECT", "16"], &mut auth)
        .0
        .starts_with("-ERR DB index is out of range"));
    assert_eq!(
        run_cmd(&["CLIENT", "SETINFO", "LIB-NAME", "x"], &mut auth).0,
        "+OK\r\n"
    );
    assert_eq!(run_cmd(&["CLIENT", "GETNAME"], &mut auth).0, "$-1\r\n");
    assert_eq!(run_cmd(&["CLIENT", "ID"], &mut auth).0, ":0\r\n");
    assert!(run_cmd(&["CLIENT", "LIST"], &mut auth)
        .0
        .starts_with("-ERR"));
    assert!(run_cmd(&["CLIENT"], &mut auth).0.starts_with("-ERR"));

    // GET / MGET / MSET / DEL / EXISTS / DBSIZE
    assert!(run_cmd(&["GET"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert_eq!(run_cmd(&["GET", "nope"], &mut auth).0, "$-1\r\n");
    assert!(run_cmd(&["MGET"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    let mut mget_65 = vec!["MGET"];
    let owned_keys: Vec<String> = (0..65).map(|i| format!("k{}", i)).collect();
    for k in &owned_keys {
        mget_65.push(k.as_str());
    }
    assert!(run_cmd(&mget_65, &mut auth).0.contains("at most 64 keys"));

    assert!(run_cmd(&["MSET", "k1"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert_eq!(
        run_cmd(&["MSET", "a", "1", "b", "2"], &mut auth).0,
        "+OK\r\n"
    );
    assert_eq!(
        run_cmd(&["MGET", "a", "missing", "b"], &mut auth).0,
        "*3\r\n$1\r\n1\r\n$-1\r\n$1\r\n2\r\n"
    );
    assert!(run_cmd(&["EXISTS"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert_eq!(
        run_cmd(&["EXISTS", "a", "b", "missing"], &mut auth).0,
        ":2\r\n"
    );
    assert!(run_cmd(&["DEL"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert_eq!(run_cmd(&["DEL", "a", "missing"], &mut auth).0, ":1\r\n");
    assert!(run_cmd(&["DBSIZE"], &mut auth).0.starts_with(':'));

    // SET full option matrix and syntax errors
    assert!(run_cmd(&["SET", "k"], &mut auth)
        .0
        .starts_with("-ERR wrong number"));
    assert_eq!(run_cmd(&["SET", "s1", "v1", "NX"], &mut auth).0, "+OK\r\n");
    assert_eq!(run_cmd(&["SET", "s1", "v2", "NX"], &mut auth).0, "$-1\r\n");
    assert_eq!(
        run_cmd(&["SET", "s1", "v2", "XX", "GET", "PX", "60000"], &mut auth).0,
        "$2\r\nv1\r\n"
    );
    assert_eq!(
        run_cmd(&["SET", "s1", "v3", "KEEPTTL", "GET"], &mut auth).0,
        "$2\r\nv2\r\n"
    );
    assert_eq!(
        run_cmd(&["SET", "s_new", "v0", "GET"], &mut auth).0,
        "$-1\r\n"
    );
    for bad_set in [
        &["SET", "k", "v", "EX"][..],
        &["SET", "k", "v", "EX", "0"],
        &["SET", "k", "v", "EX", "99999999"],
        &["SET", "k", "v", "PX"],
        &["SET", "k", "v", "PX", "0"],
        &["SET", "k", "v", "PX", "abc"],
        &["SET", "k", "v", "NX", "NX"],
        &["SET", "k", "v", "NX", "XX"],
        &["SET", "k", "v", "EX", "10", "PX", "1000"],
        &["SET", "k", "v", "KEEPTTL", "EX", "10"],
        &["SET", "k", "v", "BOGUS"],
    ] {
        assert!(
            run_cmd(bad_set, &mut auth).0.starts_with("-ERR"),
            "accepted {:?}",
            bad_set
        );
    }

    // EXPIRE / PEXPIRE / TTL / PTTL
    assert!(run_cmd(&["EXPIRE", "s1"], &mut auth).0.starts_with("-ERR"));
    assert!(run_cmd(&["EXPIRE", "s1", "abc"], &mut auth)
        .0
        .starts_with("-ERR"));
    assert!(run_cmd(&["EXPIRE", "s1", "99999999"], &mut auth)
        .0
        .starts_with("-ERR"));
    assert_eq!(run_cmd(&["EXPIRE", "missing", "60"], &mut auth).0, ":0\r\n");
    assert_eq!(run_cmd(&["EXPIRE", "s1", "60"], &mut auth).0, ":1\r\n");
    assert_eq!(run_cmd(&["PEXPIRE", "s1", "60000"], &mut auth).0, ":1\r\n");
    assert!(run_cmd(&["TTL"], &mut auth).0.starts_with("-ERR"));
    assert_eq!(run_cmd(&["TTL", "missing"], &mut auth).0, ":-2\r\n");
    assert!(run_cmd(&["TTL", "s1"], &mut auth).0.starts_with(':'));
    assert!(run_cmd(&["PTTL", "s1"], &mut auth).0.starts_with(':'));
    assert_eq!(run_cmd(&["EXPIRE", "s1", "-5"], &mut auth).0, ":1\r\n");
    assert_eq!(run_cmd(&["TTL", "s1"], &mut auth).0, ":-2\r\n");

    // INCR / DECR / INCRBY / DECRBY
    assert!(run_cmd(&["INCR"], &mut auth).0.starts_with("-ERR"));
    assert!(run_cmd(&["INCRBY", "c"], &mut auth).0.starts_with("-ERR"));
    assert!(run_cmd(&["INCRBY", "c", "abc"], &mut auth)
        .0
        .starts_with("-ERR"));
    assert!(run_cmd(&["DECRBY", "c", "-9223372036854775808"], &mut auth)
        .0
        .starts_with("-ERR"));
    assert_eq!(run_cmd(&["INCR", "c1"], &mut auth).0, ":1\r\n");
    assert_eq!(run_cmd(&["DECR", "c1"], &mut auth).0, ":0\r\n");
    assert_eq!(run_cmd(&["INCRBY", "c1", "10"], &mut auth).0, ":10\r\n");
    assert_eq!(run_cmd(&["DECRBY", "c1", "3"], &mut auth).0, ":7\r\n");

    // No-password AUTH branch
    let mut cfg_nopass = Config::default();
    cfg_nopass.dir = dir.path().display().to_string();
    let srv_nopass = Server::new(cfg_nopass, Arc::clone(&store), "0.3.0-test");
    let mut buf = Vec::new();
    let mut a2 = false;
    {
        let mut w = xrockscache::resp::Writer::unbuffered(&mut buf);
        srv_nopass.execute(&mut w, &[b"AUTH".to_vec()], &mut a2);
        let _ = w.flush();
    }
    assert_eq!(buf, b"+OK\r\n");
    assert!(a2);

    // Store closed error propagation across commands
    store.close().unwrap();
    for cmd in [
        &["GET", "b"][..],
        &["MGET", "b"],
        &["SET", "b", "1"],
        &["MSET", "b", "1"],
        &["DEL", "b"],
        &["EXISTS", "b"],
        &["EXPIRE", "b", "10"],
        &["TTL", "b"],
        &["INCR", "c1"],
        &["INCRBY", "c1", "2"],
    ] {
        assert!(
            run_cmd(cmd, &mut auth).0.starts_with("-ERR"),
            "expected error after close for {:?}",
            cmd
        );
    }
}

#[tokio::test]
async fn test_resp_server_maxclients_malformed_and_listen_and_serve() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());

    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let mut cfg = Config::default();
    cfg.dir = dir.path().display().to_string();
    cfg.bind = "127.0.0.1".to_string();
    cfg.port = port;
    cfg.maxclients = 1;

    let (tx, rx) = watch::channel(false);
    let srv = Server::new(cfg, Arc::clone(&store), "0.3.0-test");
    let srv_ref = Arc::clone(&srv);
    let handle = tokio::spawn(async move { srv.listen_and_serve(rx).await });

    // Wait for bind
    tokio::time::sleep(Duration::from_millis(50)).await;
    let addr = format!("127.0.0.1:{}", port);

    // First client holds the single slot
    let mut c1 = TcpStream::connect(&addr).await.unwrap();
    let reply = send_resp(&mut c1, &encode_resp(&["PING"])).await;
    assert_eq!(reply, "+PONG\r\n");

    // Empty inline line is skipped cleanly
    c1.write_all(b"\r\n").await.unwrap();
    let reply2 = send_resp(&mut c1, &encode_resp(&["PING"])).await;
    assert_eq!(reply2, "+PONG\r\n");

    // Second client should be rejected due to maxclients = 1
    let mut c2 = TcpStream::connect(&addr).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(1), c2.read(&mut buf))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0);

    // Send malformed protocol on c1 -> server replies -ERR and closes
    let bad_reply = send_resp(&mut c1, "*bad\r\n").await;
    assert!(bad_reply.starts_with("-ERR"));
    drop(c1);

    // Wait for active_connections to return to 0
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while srv_ref.active_connections() != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(srv_ref.active_connections(), 0);

    // Large response (>64KiB) exercises resp_buf shrink path + clean EOF without QUIT
    let big_val = "X".repeat(80 * 1024);
    store
        .set(
            b"big_resp",
            big_val.as_bytes(),
            SetOptions {
                ttl: Some(Duration::ZERO),
                ..Default::default()
            },
        )
        .unwrap();
    let mut c3 = TcpStream::connect(&addr).await.unwrap();
    // TTL on no-expiration key returns -1
    let ttl_reply = send_resp(&mut c3, &encode_resp(&["TTL", "big_resp"])).await;
    assert_eq!(ttl_reply, ":-1\r\n");

    c3.write_all(encode_resp(&["GET", "big_resp"]).as_bytes())
        .await
        .unwrap();
    c3.flush().await.unwrap();
    let mut read_total = 0usize;
    let mut tmp = vec![0u8; 16384];
    while read_total < big_val.len() {
        let n = c3.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        read_total += n;
    }
    // Clean EOF without QUIT
    drop(c3);

    // Open an idle connection and trigger server shutdown while it is waiting in handle_conn
    let _idle_conn = TcpStream::connect(&addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let _ = tx.send(true);
    handle.await.unwrap().unwrap();
    store.close().unwrap();
}

#[tokio::test]
async fn test_http_api_all_endpoints_and_error_paths() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    store
        .set(
            b"k1",
            b"v1",
            SetOptions {
                ttl: Some(Duration::from_secs(120)),
                ..Default::default()
            },
        )
        .unwrap();

    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let mut cfg = Config::default();
    cfg.http_bind = "127.0.0.1".to_string();
    cfg.http_port = port;
    cfg.http_enabled = true;

    let (tx, rx) = watch::channel(false);
    let api = HttpApiServer::from_config(&cfg, Arc::clone(&store))
        .with_request_timeout(Duration::from_secs(5))
        .with_max_concurrent_requests(16);
    let handle = tokio::spawn(async move { api.listen_and_serve(rx).await });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();

    // /get validation & 404 & 200
    assert!(http_get(addr, "/get", None)
        .await
        .starts_with("HTTP/1.1 400"));
    assert!(http_get(addr, "/get?key=missing", None)
        .await
        .starts_with("HTTP/1.1 404"));
    let res = http_get(addr, "/get?key=k1", None).await;
    assert!(res.starts_with("HTTP/1.1 200"));
    assert!(res.contains("\"value\":\"v1\""));

    // /mget validation & 200
    assert!(http_get(addr, "/mget", None)
        .await
        .starts_with("HTTP/1.1 400"));
    assert!(http_get(addr, "/mget?keys=,,,", None)
        .await
        .starts_with("HTTP/1.1 400"));
    let keys_65 = (0..65)
        .map(|i| format!("k{}", i))
        .collect::<Vec<_>>()
        .join(",");
    assert!(http_get(addr, &format!("/mget?keys={}", keys_65), None)
        .await
        .starts_with("HTTP/1.1 400"));
    let mget_res = http_get(addr, "/mget?keys=k1,missing", None).await;
    assert!(mget_res.starts_with("HTTP/1.1 200"));
    assert!(mget_res.contains("\"value\":\"v1\""));
    assert!(mget_res.contains("\"value\":null"));

    // /exists validation
    assert!(http_get(addr, "/exists", None)
        .await
        .starts_with("HTTP/1.1 400"));
    assert!(http_get(addr, "/exists?keys=,,,", None)
        .await
        .starts_with("HTTP/1.1 400"));

    // /ttl validation, missing (-2), and present (>0)
    assert!(http_get(addr, "/ttl", None)
        .await
        .starts_with("HTTP/1.1 400"));
    let ttl_miss = http_get(addr, "/ttl?key=missing", None).await;
    assert!(ttl_miss.starts_with("HTTP/1.1 200"));
    assert!(ttl_miss.contains("\"ttl_seconds\":-2"));
    let ttl_hit = http_get(addr, "/ttl?key=k1", None).await;
    assert!(ttl_hit.starts_with("HTTP/1.1 200"));
    assert!(!ttl_hit.contains("\"ttl_seconds\":-2"));

    // /ttl on key with no expiration -> -1
    store
        .set(
            b"noexp",
            b"v",
            SetOptions {
                ttl: Some(Duration::ZERO),
                ..Default::default()
            },
        )
        .unwrap();
    let ttl_noexp = http_get(addr, "/ttl?key=noexp", None).await;
    assert!(ttl_noexp.starts_with("HTTP/1.1 200"));
    assert!(ttl_noexp.contains("\"ttl_seconds\":-1"));

    // /status works without auth when auth_keys is empty
    let status_ok = http_get(addr, "/status", None).await;
    assert!(status_ok.starts_with("HTTP/1.1 200"));
    assert!(status_ok.contains("\"get_hits\":2"));
    assert!(status_ok.contains("\"get_misses\":2"));
    assert!(status_ok.contains("\"disk_watermark_level\":\"normal\""));

    // Close store -> /get, /mget, /exists, /ttl, /status return 500
    store.close().unwrap();
    assert!(http_get(addr, "/get?key=k1", None)
        .await
        .starts_with("HTTP/1.1 500"));
    assert!(http_get(addr, "/mget?keys=k1", None)
        .await
        .starts_with("HTTP/1.1 500"));
    assert!(http_get(addr, "/exists?keys=k1", None)
        .await
        .starts_with("HTTP/1.1 500"));
    assert!(http_get(addr, "/ttl?key=k1", None)
        .await
        .starts_with("HTTP/1.1 500"));
    assert!(http_get(addr, "/status", None)
        .await
        .starts_with("HTTP/1.1 500"));

    let _ = tx.send(true);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn test_multi_db_resp_and_http_isolation() {
    let dir = tempdir().unwrap();
    let store = Arc::new(
        Store::open_with_options(
            dir.path(),
            StoreOptions {
                databases: 4,
                ..Default::default()
            },
        )
        .unwrap(),
    );

    let mut cfg = Config::default();
    cfg.dir = dir.path().display().to_string();
    cfg.databases = 4;

    let resp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resp_addr = resp_listener.local_addr().unwrap();
    let (resp_tx, resp_rx) = watch::channel(false);
    let srv = Server::new(cfg, Arc::clone(&store), "0.3.0-multidb-test");
    let resp_handle = tokio::spawn(async move { srv.serve(resp_listener, resp_rx).await });

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let (http_tx, mut http_rx) = watch::channel(false);
    let api = HttpApiServer::new(HttpApiConfig {
        bind: "127.0.0.1".to_string(),
        port: http_addr.port(),
        store: Arc::clone(&store),
        auth_keys: Vec::new(),
    });
    let router = api.router();
    let http_handle = tokio::spawn(async move {
        axum::serve(http_listener, router)
            .with_graceful_shutdown(async move {
                let _ = http_rx.wait_for(|v| *v).await;
            })
            .await
    });

    // Two independent RESP connections: c1 stays on db0, c2 switches to db1.
    let mut c1 = TcpStream::connect(resp_addr).await.unwrap();
    let mut c2 = TcpStream::connect(resp_addr).await.unwrap();

    assert_eq!(
        send_resp(&mut c1, &encode_resp(&["SET", "k", "v0"])).await,
        "+OK\r\n"
    );
    assert_eq!(
        send_resp(&mut c1, &encode_resp(&["INCR", "cnt"])).await,
        ":1\r\n"
    );

    assert_eq!(
        send_resp(&mut c2, &encode_resp(&["SELECT", "1"])).await,
        "+OK\r\n"
    );
    assert_eq!(
        send_resp(&mut c2, &encode_resp(&["SET", "k", "v1", "EX", "120"])).await,
        "+OK\r\n"
    );
    assert_eq!(
        send_resp(&mut c2, &encode_resp(&["MSET", "m1", "a", "m2", "b"])).await,
        "+OK\r\n"
    );
    assert_eq!(
        send_resp(&mut c2, &encode_resp(&["INCR", "cnt"])).await,
        ":1\r\n"
    );

    // Verify per-connection DB isolation
    assert_eq!(
        send_resp(&mut c1, &encode_resp(&["GET", "k"])).await,
        "$2\r\nv0\r\n"
    );
    assert_eq!(
        send_resp(&mut c2, &encode_resp(&["GET", "k"])).await,
        "$2\r\nv1\r\n"
    );
    assert_eq!(
        send_resp(&mut c1, &encode_resp(&["GET", "m1"])).await,
        "$-1\r\n"
    );
    assert_eq!(
        send_resp(&mut c2, &encode_resp(&["GET", "m1"])).await,
        "$1\r\na\r\n"
    );

    // Out-of-range SELECT preserves previous selection (db1)
    assert!(send_resp(&mut c2, &encode_resp(&["SELECT", "4"]))
        .await
        .starts_with("-ERR DB index is out of range"));
    assert_eq!(
        send_resp(&mut c2, &encode_resp(&["GET", "k"])).await,
        "$2\r\nv1\r\n"
    );

    // INFO reports databases, active_databases, db0, db1
    let info = send_resp(&mut c1, &encode_resp(&["INFO"])).await;
    assert!(info.contains("databases:4"));
    assert!(info.contains("active_databases:2"));
    assert!(info.contains("db0:keys="));
    assert!(info.contains("db1:keys="));

    // HTTP API ?db= queries
    let g0 = http_get(http_addr, "/get?key=k", None).await;
    assert!(g0.starts_with("HTTP/1.1 200") && g0.contains("\"value\":\"v0\""));

    let g0_explicit = http_get(http_addr, "/get?key=k&db=0", None).await;
    assert!(g0_explicit.starts_with("HTTP/1.1 200") && g0_explicit.contains("\"value\":\"v0\""));

    let g1 = http_get(http_addr, "/get?key=k&db=1", None).await;
    assert!(g1.starts_with("HTTP/1.1 200") && g1.contains("\"value\":\"v1\""));

    let g2 = http_get(http_addr, "/get?key=k&db=2", None).await;
    assert!(g2.starts_with("HTTP/1.1 404"));

    // Invalid / out-of-range ?db= -> 400
    for bad_path in [
        "/get?key=k&db=4",
        "/get?key=k&db=-1",
        "/get?key=k&db=abc",
        "/mget?keys=k&db=4",
        "/exists?keys=k&db=4",
        "/ttl?key=k&db=4",
    ] {
        let r = http_get(http_addr, bad_path, None).await;
        assert!(
            r.starts_with("HTTP/1.1 400"),
            "expected 400 for {}, got {}",
            bad_path,
            r
        );
    }

    let mg1 = http_get(http_addr, "/mget?keys=k,m1&db=1", None).await;
    assert!(
        mg1.starts_with("HTTP/1.1 200")
            && mg1.contains("\"value\":\"v1\"")
            && mg1.contains("\"value\":\"a\"")
    );

    let ex1 = http_get(http_addr, "/exists?keys=k,m1&db=1", None).await;
    assert!(ex1.starts_with("HTTP/1.1 200") && ex1.contains("\"count\":2"));

    let ex0 = http_get(http_addr, "/exists?keys=k,m1&db=0", None).await;
    assert!(ex0.starts_with("HTTP/1.1 200") && ex0.contains("\"count\":1"));

    let ttl1 = http_get(http_addr, "/ttl?key=k&db=1", None).await;
    assert!(ttl1.starts_with("HTTP/1.1 200") && !ttl1.contains("\"ttl_seconds\":-2"));

    let ttl2 = http_get(http_addr, "/ttl?key=k&db=2", None).await;
    assert!(ttl2.starts_with("HTTP/1.1 200") && ttl2.contains("\"ttl_seconds\":-2"));

    let status = http_get(http_addr, "/status", None).await;
    assert!(status.starts_with("HTTP/1.1 200"));
    assert!(status.contains("\"databases\":4"));
    assert!(status.contains("\"active_databases\":2"));
    assert!(status.contains("\"db0\":"));
    assert!(status.contains("\"db1\":"));

    drop(c1);
    drop(c2);
    let _ = resp_tx.send(true);
    let _ = http_tx.send(true);
    resp_handle.await.unwrap().unwrap();
    http_handle.await.unwrap().unwrap();
    store.close().unwrap();
}

#[tokio::test]
async fn test_dms_compatibility_commands_type_scan_config_info_time_strlen() {
    let dir = tempdir().unwrap();
    let store = Arc::new(
        Store::open_with_options(
            dir.path(),
            StoreOptions {
                databases: 8,
                ..Default::default()
            },
        )
        .unwrap(),
    );

    let mut cfg = Config::default();
    cfg.dir = dir.path().display().to_string();
    cfg.databases = 8;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    let srv = Server::new(cfg, Arc::clone(&store), "0.3.0-dms-test");
    let handle = tokio::spawn(async move { srv.serve(listener, rx).await });

    let mut conn = TcpStream::connect(addr).await.unwrap();

    // Populate db0 and db1
    assert_eq!(
        send_resp(
            &mut conn,
            &encode_resp(&["MSET", "dms:a", "hello", "dms:b", "world!", "other:1", "x"])
        )
        .await,
        "+OK\r\n"
    );

    // TYPE & STRLEN
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["TYPE", "dms:a"])).await,
        "+string\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["TYPE", "missing"])).await,
        "+none\r\n"
    );
    assert!(send_resp(&mut conn, &encode_resp(&["TYPE"]))
        .await
        .starts_with("-ERR wrong number"));
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["STRLEN", "dms:b"])).await,
        ":6\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["STRLEN", "missing"])).await,
        ":0\r\n"
    );
    assert!(send_resp(&mut conn, &encode_resp(&["STRLEN"]))
        .await
        .starts_with("-ERR wrong number"));

    // SCAN with MATCH, COUNT, TYPE string, TYPE hash, and invalid syntax
    let scan_dms = send_resp(
        &mut conn,
        &encode_resp(&[
            "SCAN", "0", "MATCH", "dms:*", "COUNT", "10", "TYPE", "string",
        ]),
    )
    .await;
    assert!(scan_dms.starts_with("*2\r\n$1\r\n0\r\n*2\r\n"));
    assert!(scan_dms.contains("dms:a") && scan_dms.contains("dms:b"));

    let scan_hash = send_resp(&mut conn, &encode_resp(&["SCAN", "0", "TYPE", "hash"])).await;
    assert_eq!(scan_hash, "*2\r\n$1\r\n0\r\n*0\r\n");

    assert!(send_resp(&mut conn, &encode_resp(&["SCAN"]))
        .await
        .starts_with("-ERR wrong number"));
    assert!(send_resp(&mut conn, &encode_resp(&["SCAN", "abc"]))
        .await
        .starts_with("-ERR invalid cursor"));
    assert!(
        send_resp(&mut conn, &encode_resp(&["SCAN", "0", "COUNT", "0"]))
            .await
            .starts_with("-ERR value is not an integer")
    );
    assert!(send_resp(&mut conn, &encode_resp(&["SCAN", "0", "MATCH"]))
        .await
        .starts_with("-ERR syntax error"));
    assert!(send_resp(&mut conn, &encode_resp(&["SCAN", "0", "BOGUS"]))
        .await
        .starts_with("-ERR syntax error"));

    // CONFIG GET (read-only) & CONFIG SET rejection
    let cfg_db = send_resp(&mut conn, &encode_resp(&["CONFIG", "GET", "databases"])).await;
    assert_eq!(cfg_db, "*2\r\n$9\r\ndatabases\r\n$1\r\n8\r\n");

    let cfg_all = send_resp(&mut conn, &encode_resp(&["CONFIG", "GET", "*"])).await;
    assert!(
        cfg_all.contains("databases")
            && cfg_all.contains("maxmemory")
            && cfg_all.contains("maxclients")
            && cfg_all.contains("compaction-schedule")
    );

    assert!(send_resp(
        &mut conn,
        &encode_resp(&["CONFIG", "SET", "databases", "4"])
    )
    .await
    .starts_with("-ERR unsupported CONFIG"));
    assert!(send_resp(&mut conn, &encode_resp(&["CONFIG"]))
        .await
        .starts_with("-ERR wrong number"));
    assert!(send_resp(&mut conn, &encode_resp(&["CONFIG", "GET"]))
        .await
        .starts_with("-ERR wrong number"));

    // TIME
    let time_res = send_resp(&mut conn, &encode_resp(&["TIME"])).await;
    assert!(time_res.starts_with("*2\r\n$"));

    // INFO sections required by DMS
    let info_all = send_resp(&mut conn, &encode_resp(&["INFO"])).await;
    assert!(info_all.contains("redis_version:7.0.0"));
    assert!(info_all.contains("# Clients"));
    assert!(info_all.contains("# Memory"));
    assert!(info_all.contains("used_memory:"));
    assert!(info_all.contains("maxmemory:"));
    assert!(info_all.contains("# Stats"));
    assert!(info_all.contains("keyspace_hits:"));
    assert!(info_all.contains("# Replication"));
    assert!(info_all.contains("role:master"));
    assert!(info_all.contains("db0:keys="));
    assert!(info_all.contains("rocksdb_block_cache_usage_bytes:"));
    assert!(info_all.contains("rocksdb_total_blob_file_size_bytes:"));
    assert!(info_all.contains("rocksdb_compaction_schedule:02:30"));

    let info_mem = send_resp(&mut conn, &encode_resp(&["INFO", "memory"])).await;
    assert!(info_mem.contains("# Memory"));
    assert!(!info_mem.contains("# Server"));

    assert!(send_resp(&mut conn, &encode_resp(&["INFO", "a", "b"]))
        .await
        .starts_with("-ERR wrong number"));

    drop(conn);
    let _ = tx.send(true);
    handle.await.unwrap().unwrap();
    store.close().unwrap();
}

#[tokio::test]
async fn test_extended_string_commands_and_prometheus_metrics() {
    let dir = tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());

    let mut cfg = Config::default();
    cfg.dir = dir.path().display().to_string();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);

    let srv = Server::new(cfg, Arc::clone(&store), "0.3.0-rust-test");
    let handle = tokio::spawn(async move { srv.serve(listener, rx).await });

    let mut conn = TcpStream::connect(addr).await.unwrap();

    // SETEX & PSETEX
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["SETEX", "k_ex", "60", "v_ex"])).await,
        "+OK\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["GET", "k_ex"])).await,
        "$4\r\nv_ex\r\n"
    );
    assert_eq!(
        send_resp(
            &mut conn,
            &encode_resp(&["PSETEX", "k_px", "60000", "v_px"])
        )
        .await,
        "+OK\r\n"
    );
    assert!(
        send_resp(&mut conn, &encode_resp(&["SETEX", "k_bad", "0", "v"]))
            .await
            .starts_with("-ERR invalid expire time")
    );
    assert!(send_resp(&mut conn, &encode_resp(&["SETEX", "k_bad"]))
        .await
        .starts_with("-ERR wrong number"));

    // SETNX
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["SETNX", "k_nx", "first"])).await,
        ":1\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["SETNX", "k_nx", "second"])).await,
        ":0\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["GET", "k_nx"])).await,
        "$5\r\nfirst\r\n"
    );

    // GETEX (plain, EX, PX, PERSIST rejection)
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["GETEX", "k_nx"])).await,
        "$5\r\nfirst\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["GETEX", "k_nx", "EX", "120"])).await,
        "$5\r\nfirst\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["GETEX", "k_nx", "PX", "60000"])).await,
        "$5\r\nfirst\r\n"
    );
    assert!(
        send_resp(&mut conn, &encode_resp(&["GETEX", "k_nx", "PERSIST"]))
            .await
            .starts_with("-ERR PERSIST is not supported")
    );
    assert_eq!(
        send_resp(
            &mut conn,
            &encode_resp(&["GETEX", "missing_key", "EX", "60"])
        )
        .await,
        "$-1\r\n"
    );

    // GETDEL
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["GETDEL", "k_nx"])).await,
        "$5\r\nfirst\r\n"
    );
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["GETDEL", "k_nx"])).await,
        "$-1\r\n"
    );

    // UNLINK (alias of DEL)
    assert_eq!(
        send_resp(&mut conn, &encode_resp(&["UNLINK", "k_ex", "k_px", "nope"])).await,
        ":2\r\n"
    );

    // Verify Prometheus /metrics endpoint (both unauthenticated and authenticated)
    let api_open = HttpApiServer::new(HttpApiConfig {
        bind: "127.0.0.1".to_string(),
        port: 0,
        store: Arc::clone(&store),
        auth_keys: vec![],
    });
    let app_open = api_open.router();
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let (htx, mut hrx) = watch::channel(false);
    let http_task = tokio::spawn(async move {
        axum::serve(http_listener, app_open)
            .with_graceful_shutdown(async move {
                let _ = hrx.wait_for(|v| *v).await;
            })
            .await
            .unwrap();
    });

    let mut hs = TcpStream::connect(http_addr).await.unwrap();
    hs.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = Vec::new();
    hs.read_to_end(&mut raw).await.unwrap();
    let resp = String::from_utf8_lossy(&raw);
    assert!(resp.starts_with("HTTP/1.1 200 OK"));
    assert!(resp.contains("text/plain; version=0.0.4"));
    assert!(resp.contains("xrockscache_up 1"));
    assert!(resp.contains("xrockscache_get_hits_total"));
    assert!(resp.contains("xrockscache_sets_total"));
    assert!(resp.contains("xrockscache_dels_total"));
    assert!(resp.contains("xrockscache_get_duration_seconds_bucket{le=\"+Inf\"}"));
    assert!(resp.contains("xrockscache_set_duration_seconds_bucket{le=\"+Inf\"}"));
    assert!(resp.contains("xrockscache_rocksdb_l0_files"));
    assert!(resp.contains("xrockscache_disk_watermark_level 0"));

    let _ = htx.send(true);
    http_task.await.unwrap();

    drop(conn);
    let _ = tx.send(true);
    handle.await.unwrap().unwrap();
    store.close().unwrap();
}
