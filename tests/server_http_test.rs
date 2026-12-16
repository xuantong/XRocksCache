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
use xrockscache::store::{SetOptions, Store};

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

    let _ = tx.send(true);
    handle.await.unwrap().unwrap();
    store.close().unwrap();
}
