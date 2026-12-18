pub mod commands;

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::resp::{AsyncReader, AsyncWriter, Writer};
use crate::store::Store;

pub struct Server {
    pub(crate) cfg: Config,
    pub(crate) store: Arc<Store>,
    pub(crate) version: String,
    pub(crate) active: AtomicI64,
    pub(crate) started: Instant,
    read_workers: usize,
    write_workers: usize,
    read_sem: Arc<Semaphore>,
    write_sem: Arc<Semaphore>,
}

struct ActiveConnGuard(Arc<Server>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    pub fn active_connections(&self) -> i64 {
        self.active.load(Ordering::SeqCst)
    }
    pub fn new(cfg: Config, store: Arc<Store>, version: impl Into<String>) -> Arc<Self> {
        let detected_cpus = crate::store::resources::detect_effective_cpus();
        let write_cap = cfg.workers.clamp(1, 256);
        // Scale read concurrency dynamically with actual host/cgroup CPU cores (8x, capped at 256)
        // so upgrading ECS vCPUs immediately boosts disk/cache read concurrency without config edits.
        let read_cap = cfg
            .workers
            .max(detected_cpus)
            .saturating_mul(8)
            .clamp(16, 256);
        Arc::new(Self {
            cfg,
            store,
            version: version.into(),
            active: AtomicI64::new(0),
            started: Instant::now(),
            read_workers: read_cap,
            write_workers: write_cap,
            read_sem: Arc::new(Semaphore::new(read_cap)),
            write_sem: Arc::new(Semaphore::new(write_cap)),
        })
    }

    pub async fn listen_and_serve(
        self: Arc<Self>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let addr = format!("{}:{}", self.cfg.bind, self.cfg.port);
        let listener = TcpListener::bind(&addr).await?;
        self.serve(listener, shutdown_rx).await
    }

    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let local_addr = listener.local_addr()?;
        info!(
            version = %self.version,
            addr = %local_addr,
            dir = %self.cfg.dir,
            read_workers = self.read_workers,
            write_workers = self.write_workers,
            "server listening"
        );

        let mut handles = tokio::task::JoinSet::new();

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                Some(_) = handles.join_next(), if !handles.is_empty() => {}
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, peer_addr)) => {
                            if self.cfg.maxclients > 0
                                && self.active.load(Ordering::SeqCst) as usize >= self.cfg.maxclients
                            {
                                warn!(
                                    max_clients = self.cfg.maxclients,
                                    remote_addr = %peer_addr,
                                    "reject_connection_max_clients"
                                );
                                drop(stream);
                                continue;
                            }
                            let srv = Arc::clone(&self);
                            let conn_shutdown = shutdown_rx.clone();
                            self.active.fetch_add(1, Ordering::SeqCst);
                            let active_guard = ActiveConnGuard(Arc::clone(&self));
                            handles.spawn(async move {
                                let _guard = active_guard;
                                srv.handle_conn(stream, peer_addr, conn_shutdown).await;
                            });
                        }
                        Err(e) => {
                            return Err(e);
                        }
                    }
                }
            }
        }

        // Wait for in-flight connections up to 30 seconds on shutdown.
        let drain = async { while handles.join_next().await.is_some() {} };
        if tokio::time::timeout(Duration::from_secs(30), drain)
            .await
            .is_err()
        {
            handles.abort_all();
        }
        Ok(())
    }

    async fn handle_conn(
        self: &Arc<Self>,
        stream: TcpStream,
        peer_addr: SocketAddr,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let _ = stream.set_nodelay(true);
        let (read_half, write_half) = stream.into_split();
        let mut reader = AsyncReader::new(read_half);
        let mut writer = AsyncWriter::new(write_half);
        let mut authenticated = self.cfg.requirepass.is_empty();
        let mut current_db: usize = 0;
        let mut resp_buf = Vec::with_capacity(256);

        loop {
            if *shutdown_rx.borrow() {
                return;
            }

            let read_res = tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                    continue;
                }
                res = tokio::time::timeout(Duration::from_secs(30), reader.read_command()) => res,
            };

            let args = match read_res {
                Ok(Ok(Some(args))) => args,
                Ok(Ok(None)) => return, // Clean EOF
                Ok(Err(e)) => {
                    warn!(remote_addr = %peer_addr, error = %e, "read_command_failed");
                    let _ = tokio::time::timeout(
                        Duration::from_secs(30),
                        writer.error(&format!("ERR {}", e)),
                    )
                    .await;
                    let _ = tokio::time::timeout(Duration::from_secs(30), writer.flush()).await;
                    return;
                }
                Err(_) => {
                    debug!(remote_addr = %peer_addr, "read_timeout");
                    return;
                }
            };

            if args.is_empty() {
                continue;
            }

            let cmd_upper = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
            if !authenticated && cmd_upper != "AUTH" && cmd_upper != "HELLO" {
                if tokio::time::timeout(
                    Duration::from_secs(30),
                    writer.error("NOAUTH Authentication required."),
                )
                .await
                .is_err()
                {
                    return;
                }
                if tokio::time::timeout(Duration::from_secs(30), writer.flush())
                    .await
                    .is_err()
                {
                    return;
                }
                continue;
            }

            resp_buf.clear();
            let quit = if Self::is_store_command(&cmd_upper) {
                // Separate read & write concurrency pools so slow/rate-limited writes never
                // head-of-line block GET/MGET/EXISTS/TTL/INFO on a read-first cache.
                let sem = if Self::is_write_command(&cmd_upper) {
                    &self.write_sem
                } else {
                    &self.read_sem
                };
                let Ok(_permit) = sem.acquire().await else {
                    return;
                };

                let srv = Arc::clone(self);
                let auth_in = authenticated;
                let db_in = current_db;
                let mut buf = std::mem::take(&mut resp_buf);
                let exec_res = tokio::task::spawn_blocking(move || {
                    let mut auth_flag = auth_in;
                    let mut db_flag = db_in;
                    let quit = {
                        let mut sync_writer = Writer::unbuffered(&mut buf);
                        let quit = srv.execute_in_db(
                            &mut sync_writer,
                            &args,
                            &mut auth_flag,
                            &mut db_flag,
                        );
                        let _ = sync_writer.flush();
                        quit
                    };
                    (buf, auth_flag, db_flag, quit)
                })
                .await;

                match exec_res {
                    Ok((buf, new_auth, new_db, quit)) => {
                        resp_buf = buf;
                        authenticated = new_auth;
                        current_db = new_db;
                        quit
                    }
                    Err(_) => return,
                }
            } else {
                // Pure-memory commands run directly on the async task without blocking pool overhead.
                let mut sync_writer = Writer::unbuffered(&mut resp_buf);
                let quit = self.execute_in_db(
                    &mut sync_writer,
                    &args,
                    &mut authenticated,
                    &mut current_db,
                );
                let _ = sync_writer.flush();
                quit
            };

            let write_ok = tokio::time::timeout(Duration::from_secs(30), async {
                writer.write_raw(&resp_buf).await?;
                writer.flush().await
            })
            .await;

            // Avoid pinning a large buffer on an idle connection after a multi-MiB GET response.
            if resp_buf.capacity() > 64 * 1024 {
                resp_buf = Vec::with_capacity(256);
            }

            match write_ok {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    debug!(remote_addr = %peer_addr, error = %e, "flush_after_execute_failed");
                    return;
                }
                Err(_) => {
                    debug!(remote_addr = %peer_addr, "write_timeout");
                    return;
                }
            }

            if quit {
                return;
            }
        }
    }
}
