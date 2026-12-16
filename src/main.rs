use std::env;
use std::process::ExitCode;
use std::sync::Arc;

use tokio::sync::watch;
use tracing::{error, info, warn};

use xrockscache::config::Config;
use xrockscache::httpapi::HttpApiServer;
use xrockscache::logging::{self, LogConfig};
use xrockscache::server::Server;
use xrockscache::store::{build_rocksdb_tuning, detect_resource_profile, Store, StoreOptions};

const VERSION: &str = "0.3.0-rust";

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    config_path: String,
    show_version: bool,
    show_help: bool,
    bind: Option<String>,
    port: Option<u16>,
    dir: Option<String>,
    requirepass: Option<String>,
}

fn parse_port(val: &str) -> Result<u16, String> {
    let p: i32 = val.parse().map_err(|_| "invalid port".to_string())?;
    if !(1..=65535).contains(&p) {
        return Err("invalid port".to_string());
    }
    Ok(p as u16)
}

fn parse_cli_bool(val: &str, flag: &str) -> Result<bool, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!("invalid boolean value for {}: {}", flag, val)),
    }
}

fn parse_cli_args() -> Result<CliArgs, String> {
    parse_cli_args_from(env::args().skip(1))
}

fn parse_cli_args_from<I, S>(iter: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut cli = CliArgs {
        config_path: "xrockscache.conf".to_string(),
        show_version: false,
        show_help: false,
        bind: None,
        port: None,
        dir: None,
        requirepass: None,
    };

    let mut args = iter.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        if let Some((flag, inline_val)) = arg.split_once('=') {
            match flag {
                "-c" | "--config" => {
                    cli.config_path = inline_val.to_string();
                }
                "-version" | "--version" => {
                    cli.show_version = parse_cli_bool(inline_val, flag)?;
                }
                "-bind" | "--bind" => {
                    cli.bind = Some(inline_val.to_string());
                }
                "-port" | "--port" => {
                    cli.port = Some(parse_port(inline_val)?);
                }
                "-dir" | "--dir" => {
                    cli.dir = Some(inline_val.to_string());
                }
                "-requirepass" | "--requirepass" => {
                    cli.requirepass = Some(inline_val.to_string());
                }
                "-h" | "--help" => {
                    cli.show_help = parse_cli_bool(inline_val, flag)?;
                }
                _ => {
                    return Err(format!("unknown flag: {}", arg));
                }
            }
            continue;
        }

        match arg.as_str() {
            "-c" | "--config" => {
                cli.config_path = args.next().ok_or("missing value for -c")?;
            }
            "-version" | "--version" => {
                cli.show_version = true;
            }
            "-bind" | "--bind" => {
                cli.bind = Some(args.next().ok_or("missing value for -bind")?);
            }
            "-port" | "--port" => {
                let val = args.next().ok_or("missing value for -port")?;
                cli.port = Some(parse_port(&val)?);
            }
            "-dir" | "--dir" => {
                cli.dir = Some(args.next().ok_or("missing value for -dir")?);
            }
            "-requirepass" | "--requirepass" => {
                cli.requirepass = Some(args.next().ok_or("missing value for -requirepass")?);
            }
            "-h" | "--help" => {
                cli.show_help = true;
            }
            other => {
                return Err(format!("unknown flag: {}", other));
            }
        }
    }
    Ok(cli)
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xrockscache stopped: {}", err);
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let cli = parse_cli_args()?;
    if cli.show_help {
        println!(
            "Usage: xrockscache [-c config] [-bind addr] [-port port] [-dir data_dir] [-requirepass pass] [-version]"
        );
        return Ok(());
    }
    if cli.show_version {
        println!("xrockscache {}", VERSION);
        return Ok(());
    }

    let mut cfg = Config::load(&cli.config_path).map_err(|e| e.to_string())?;
    if let Some(bind) = cli.bind {
        cfg.bind = bind;
    }
    if let Some(port) = cli.port {
        cfg.port = port;
    }
    if let Some(dir) = cli.dir {
        cfg.dir = dir;
    }
    if let Some(pass) = cli.requirepass {
        cfg.requirepass = pass;
    }
    if cfg.port == 0 {
        return Err("invalid port".to_string());
    }
    if cfg.http_enabled {
        if cfg.http_port == 0 {
            return Err("invalid http-port".to_string());
        }
        if cfg.http_port == cfg.port {
            return Err("http-port must differ from RESP port".to_string());
        }
    }

    let log_writer = logging::init(&LogConfig {
        dir: cfg.log_dir.clone(),
        level: cfg.log_level.clone(),
        format: cfg.log_format.clone(),
        retention_days: cfg.log_retention_days,
    })
    .map_err(|e| format!("init logger failed: {}", e))?;

    info!(
        disk_type = %cfg.disk_type,
        disk_pl = %cfg.disk_pl,
        disk_capacity_gib = cfg.disk_capacity_gib,
        version = VERSION,
        config = %cli.config_path,
        bind = %cfg.bind,
        port = cfg.port,
        dir = %cfg.dir,
        log_dir = %cfg.log_dir,
        log_level = %cfg.log_level,
        log_format = %cfg.log_format,
        log_retention_days = cfg.log_retention_days,
        expiration_strategy = "rocksdb_compaction_filter",
        "starting xrockscache"
    );

    if cfg.active_expire_enabled {
        warn!("legacy active expiration settings are ignored; RocksDB compaction controls physical reclamation");
    }

    let profile = detect_resource_profile(&cfg.dir);
    let rocks_tuning = build_rocksdb_tuning(profile);
    info!(
        auto_tuned = rocks_tuning.auto_tuned,
        compression = %rocks_tuning.compression,
        disk_budget_bytes = rocks_tuning.disk_budget_bytes,
        memory_budget_bytes = rocks_tuning.memory_budget_bytes,
        block_cache_bytes = rocks_tuning.block_cache_size_bytes,
        write_buffer_bytes = rocks_tuning.write_buffer_size_bytes,
        target_file_size_bytes = rocks_tuning.target_file_size_base_bytes,
        blob_files_enabled = rocks_tuning.enable_blob_files,
        min_blob_size_bytes = rocks_tuning.min_blob_size_bytes,
        blob_file_size_bytes = rocks_tuning.blob_file_size_bytes,
        blob_gc_enabled = rocks_tuning.enable_blob_garbage_collection,
        max_background_jobs = rocks_tuning.max_background_jobs,
        max_subcompactions = rocks_tuning.max_subcompactions,
        soft_pending_compaction_bytes = rocks_tuning.soft_pending_compaction_bytes_limit,
        hard_pending_compaction_bytes = rocks_tuning.hard_pending_compaction_bytes_limit,
        rate_limiter_bytes_per_sec = rocks_tuning.rate_limiter_bytes_per_sec,
        periodic_compaction_seconds = rocks_tuning.periodic_compaction_seconds,
        disk_warn_watermark_bytes = rocks_tuning.disk_warn_watermark_bytes,
        disk_slowdown_watermark_bytes = rocks_tuning.disk_slowdown_watermark_bytes,
        disk_reject_watermark_bytes = rocks_tuning.disk_reject_watermark_bytes,
        "rocksdb tuning calculated"
    );

    let kv = Arc::new(Store::open_with_options(
        &cfg.dir,
        StoreOptions {
            write_rate_mib: cfg.write_rate_mib,
            tuning: Some(rocks_tuning),
            ..StoreOptions::default()
        },
    )?);

    let (http_shutdown_tx, http_shutdown_rx) = watch::channel(false);
    let (resp_shutdown_tx, resp_shutdown_rx) = watch::channel(false);

    let http_handle = if cfg.http_enabled {
        let http_srv = HttpApiServer::from_config(&cfg, Arc::clone(&kv));
        Some(tokio::spawn(async move {
            if let Err(err) = http_srv.listen_and_serve(http_shutdown_rx).await {
                error!(error = %err, "http_api_server_failed");
            }
        }))
    } else {
        None
    };

    let srv = Server::new(cfg.clone(), Arc::clone(&kv), VERSION);
    let mut resp_handle = tokio::spawn(async move { srv.listen_and_serve(resp_shutdown_rx).await });

    let mut serve_err: Option<String> = None;
    let mut resp_finished = false;
    tokio::select! {
        _ = shutdown_signal() => {
            info!("shutdown_signal_received");
        }
        res = &mut resp_handle => {
            resp_finished = true;
            match res {
                Ok(Ok(())) => info!("resp_server_stopped"),
                Ok(Err(e)) => {
                    error!(error = %e, "resp_server_stopped");
                    serve_err = Some(e.to_string());
                }
                Err(e) => {
                    error!(error = %e, "resp_server_join_failed");
                    serve_err = Some(e.to_string());
                }
            }
        }
    }

    // Shutdown in dependency order: HTTP API -> RESP Server -> Store.
    let _ = http_shutdown_tx.send(true);
    if let Some(handle) = http_handle {
        let _ = handle.await;
        info!("http_api_stopped");
    }

    let _ = resp_shutdown_tx.send(true);
    if !resp_finished {
        match resp_handle.await {
            Ok(Ok(())) => info!("resp_server_stopped"),
            Ok(Err(e)) => {
                error!(error = %e, "resp_server_shutdown_error");
                serve_err = Some(e.to_string());
            }
            Err(e) => {
                error!(error = %e, "resp_server_join_failed");
                serve_err = Some(e.to_string());
            }
        }
    }

    if let Err(e) = kv.close() {
        error!(error = %e, "store close failed");
    } else {
        info!("store_closed");
    }

    if let Some(writer) = log_writer {
        let _ = writer.close();
    }

    if let Some(err) = serve_err {
        return Err(err);
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args_equals_and_space_forms() {
        let cli = parse_cli_args_from([
            "-c=custom.conf",
            "-bind=0.0.0.0",
            "-port=6379",
            "--dir=/tmp/xrc",
            "-requirepass=p=a=s=s",
        ])
        .unwrap();
        assert_eq!(cli.config_path, "custom.conf");
        assert_eq!(cli.bind.as_deref(), Some("0.0.0.0"));
        assert_eq!(cli.port, Some(6379));
        assert_eq!(cli.dir.as_deref(), Some("/tmp/xrc"));
        assert_eq!(cli.requirepass.as_deref(), Some("p=a=s=s"));
        assert!(!cli.show_version);
        assert!(!cli.show_help);

        let cli2 = parse_cli_args_from([
            "--config",
            "other.conf",
            "--port",
            "7777",
            "-version=true",
            "-h",
        ])
        .unwrap();
        assert_eq!(cli2.config_path, "other.conf");
        assert_eq!(cli2.port, Some(7777));
        assert!(cli2.show_version);
        assert!(cli2.show_help);

        let cli3 = parse_cli_args_from(["--version=false"]).unwrap();
        assert!(!cli3.show_version);
    }

    #[test]
    fn test_parse_cli_args_rejects_invalid_inputs() {
        assert!(parse_cli_args_from(["-port=0"]).is_err());
        assert!(parse_cli_args_from(["-port=70000"]).is_err());
        assert!(parse_cli_args_from(["-port=abc"]).is_err());
        assert!(parse_cli_args_from(["-c"]).is_err());
        assert!(parse_cli_args_from(["-version=maybe"]).is_err());
        assert!(parse_cli_args_from(["-unknown=1"]).is_err());
        assert!(parse_cli_args_from(["--unknown"]).is_err());
    }
}
