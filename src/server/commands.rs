use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::resp::Writer;
use crate::server::Server;
use crate::store::{SetMode, SetOptions, MAX_TTL};

impl Server {
    /// Returns true if the command touches RocksDB storage and should execute on the blocking pool.
    /// Pure-memory commands (PING, ECHO, AUTH, HELLO, SELECT, CLIENT, COMMAND, QUIT, unknown)
    /// return false and can run directly on the async task without thread hopping.
    pub(crate) fn is_store_command(cmd_upper: &str) -> bool {
        matches!(
            cmd_upper,
            "GET"
                | "MGET"
                | "SET"
                | "MSET"
                | "DEL"
                | "EXISTS"
                | "EXPIRE"
                | "PEXPIRE"
                | "TTL"
                | "PTTL"
                | "DBSIZE"
                | "INFO"
                | "INCR"
                | "DECR"
                | "INCRBY"
                | "DECRBY"
        )
    }

    pub fn execute<W: Write>(
        &self,
        w: &mut Writer<W>,
        args: &[Vec<u8>],
        authenticated: &mut bool,
    ) -> bool {
        let mut current_db = 0usize;
        self.execute_in_db(w, args, authenticated, &mut current_db)
    }

    pub fn execute_in_db<W: Write>(
        &self,
        w: &mut Writer<W>,
        args: &[Vec<u8>],
        authenticated: &mut bool,
        current_db: &mut usize,
    ) -> bool {
        if args.is_empty() {
            return false;
        }
        let cmd = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
        match cmd.as_str() {
            "PING" => {
                if args.len() > 1 {
                    let _ = w.bulk_bytes(&args[1]);
                } else {
                    let _ = w.simple_string("PONG");
                }
            }
            "ECHO" => {
                if args.len() != 2 {
                    let _ = w.error("ERR wrong number of arguments for 'echo' command");
                } else {
                    let _ = w.bulk_bytes(&args[1]);
                }
            }
            "AUTH" => self.cmd_auth(w, args, authenticated),
            "HELLO" => {
                if args.len() > 1 && args[1] != b"2" {
                    let _ = w.error("NOPROTO only RESP2 is supported");
                    return false;
                }
                if args.len() > 2 {
                    let _ = w.error("ERR unsupported HELLO options; use AUTH first");
                    return false;
                }
                if !*authenticated {
                    let _ = w.error("NOAUTH Authentication required.");
                    return false;
                }
                let _ = w.array_len(6);
                let _ = w.bulk_string("server");
                let _ = w.bulk_string("xrockscache");
                let _ = w.bulk_string("version");
                let _ = w.bulk_string(&self.version);
                let _ = w.bulk_string("proto");
                let _ = w.integer(2);
            }
            "QUIT" => {
                let _ = w.simple_string("OK");
                return true;
            }
            "GET" => self.cmd_get(w, args, *current_db),
            "MGET" => self.cmd_mget(w, args, *current_db),
            "SET" => self.cmd_set(w, args, *current_db),
            "MSET" => self.cmd_mset(w, args, *current_db),
            "DEL" => self.cmd_del(w, args, *current_db),
            "EXISTS" => self.cmd_exists(w, args, *current_db),
            "EXPIRE" => self.cmd_expire(w, args, *current_db, Duration::from_secs(1)),
            "PEXPIRE" => self.cmd_expire(w, args, *current_db, Duration::from_millis(1)),
            "TTL" => self.cmd_ttl(w, args, *current_db, Duration::from_secs(1)),
            "PTTL" => self.cmd_ttl(w, args, *current_db, Duration::from_millis(1)),
            "DBSIZE" => {
                let _ = w.integer(self.store.dbsize_in_db(*current_db));
            }
            "INFO" => self.cmd_info(w),
            "SELECT" => self.cmd_select(w, args, current_db),
            "COMMAND" => {
                let _ = w.array_len(0);
            }
            "CLIENT" => self.cmd_client(w, args),
            "INCR" => self.cmd_incr_by(w, args, *current_db, 1),
            "DECR" => self.cmd_incr_by(w, args, *current_db, -1),
            "INCRBY" => self.cmd_incr_by_arg(w, args, *current_db, 1),
            "DECRBY" => self.cmd_incr_by_arg(w, args, *current_db, -1),
            _ => {
                let name = String::from_utf8_lossy(&args[0]);
                let _ = w.error(&format!("ERR unknown command '{}'", name));
            }
        }
        false
    }

    fn cmd_select<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], current_db: &mut usize) {
        if args.len() != 2 {
            let _ = w.error("ERR wrong number of arguments for 'select' command");
            return;
        }
        let Some(idx) = parse_i64(&args[1]) else {
            let _ = w.error("ERR value is not an integer or out of range");
            return;
        };
        if idx < 0 || (idx as usize) >= self.store.databases() {
            let _ = w.error("ERR DB index is out of range");
            return;
        }
        *current_db = idx as usize;
        let _ = w.simple_string("OK");
    }

    fn cmd_auth<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], authenticated: &mut bool) {
        if self.cfg.requirepass.is_empty() {
            *authenticated = true;
            let _ = w.simple_string("OK");
            return;
        }
        if args.len() != 2 && args.len() != 3 {
            let _ = w.error("ERR wrong number of arguments for 'auth' command");
            return;
        }
        let password = &args[args.len() - 1];
        *authenticated = false;
        if !constant_time_eq(password.as_slice(), self.cfg.requirepass.as_bytes())
            || (args.len() == 3 && args[1] != b"default")
        {
            let _ = w.error("WRONGPASS invalid username-password pair or user is disabled.");
            return;
        }
        *authenticated = true;
        let _ = w.simple_string("OK");
    }

    fn cmd_get<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize) {
        if args.len() != 2 {
            let _ = w.error("ERR wrong number of arguments for 'get' command");
            return;
        }
        match self.store.get_with_error_in_db(db, &args[1]) {
            Ok(Some(value)) => {
                let _ = w.bulk_bytes(&value);
            }
            Ok(None) => {
                let _ = w.nil();
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_mget<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize) {
        if args.len() < 2 {
            let _ = w.error("ERR wrong number of arguments for 'mget' command");
            return;
        }
        if args.len() > 65 {
            let _ = w.error("ERR MGET supports at most 64 keys");
            return;
        }
        let keys: Vec<&[u8]> = args[1..].iter().map(|k| k.as_slice()).collect();
        match self.store.mget_in_db(db, &keys) {
            Ok(values) => {
                let _ = w.array_len(values.len());
                for val in values {
                    match val {
                        Some(v) => {
                            let _ = w.bulk_bytes(&v);
                        }
                        None => {
                            let _ = w.nil();
                        }
                    }
                }
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_set<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize) {
        if args.len() < 3 {
            let _ = w.error("ERR wrong number of arguments for 'set' command");
            return;
        }
        let mut opts = SetOptions::default();
        let mut seen: HashSet<String> = HashSet::new();
        let mut i = 3;
        while i < args.len() {
            let option = String::from_utf8_lossy(&args[i]).to_ascii_uppercase();
            if !seen.insert(option.clone()) {
                let _ = w.error("ERR syntax error");
                return;
            }
            match option.as_str() {
                "EX" => {
                    i += 1;
                    if i >= args.len() {
                        let _ = w.error("ERR syntax error");
                        return;
                    }
                    let n = parse_i64(&args[i]);
                    let max_secs = MAX_TTL.as_secs() as i64;
                    match n {
                        Some(v) if v > 0 && v <= max_secs => {
                            opts.ttl = Some(Duration::from_secs(v as u64));
                        }
                        _ => {
                            let _ = w.error(
                                "ERR invalid expire time; ttl exceeds 15 days or is not positive",
                            );
                            return;
                        }
                    }
                }
                "PX" => {
                    i += 1;
                    if i >= args.len() {
                        let _ = w.error("ERR syntax error");
                        return;
                    }
                    let n = parse_i64(&args[i]);
                    let max_ms = MAX_TTL.as_millis() as i64;
                    match n {
                        Some(v) if v > 0 && v <= max_ms => {
                            opts.ttl = Some(Duration::from_millis(v as u64));
                        }
                        _ => {
                            let _ = w.error(
                                "ERR invalid expire time; ttl exceeds 15 days or is not positive",
                            );
                            return;
                        }
                    }
                }
                "NX" => opts.mode = SetMode::NX,
                "XX" => opts.mode = SetMode::XX,
                "GET" => opts.get = true,
                "KEEPTTL" => opts.keep_ttl = true,
                _ => {
                    let _ = w.error("ERR syntax error");
                    return;
                }
            }
            i += 1;
        }

        if (seen.contains("NX") && seen.contains("XX"))
            || (seen.contains("EX") && seen.contains("PX"))
            || (seen.contains("KEEPTTL") && (seen.contains("EX") || seen.contains("PX")))
        {
            let _ = w.error("ERR syntax error");
            return;
        }

        let want_get = opts.get;
        let has_mode = opts.mode != SetMode::Always;
        match self.store.set_in_db(db, &args[1], &args[2], opts) {
            Ok((old, stored)) => {
                if want_get {
                    match old {
                        Some(v) => {
                            let _ = w.bulk_bytes(&v);
                        }
                        None => {
                            let _ = w.nil();
                        }
                    }
                    return;
                }
                if !stored && has_mode {
                    let _ = w.nil();
                    return;
                }
                let _ = w.simple_string("OK");
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_mset<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize) {
        if args.len() < 3 || args.len() % 2 == 0 {
            let _ = w.error("ERR wrong number of arguments for 'mset' command");
            return;
        }
        let mut pairs = Vec::with_capacity((args.len() - 1) / 2);
        let mut i = 1;
        while i < args.len() {
            pairs.push((args[i].as_slice(), args[i + 1].as_slice()));
            i += 2;
        }
        if let Err(err) = self.store.mset_in_db(db, &pairs) {
            let _ = w.error(&format_err(&err));
            return;
        }
        let _ = w.simple_string("OK");
    }

    fn cmd_del<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize) {
        if args.len() < 2 {
            let _ = w.error("ERR wrong number of arguments for 'del' command");
            return;
        }
        let keys: Vec<&[u8]> = args[1..].iter().map(|k| k.as_slice()).collect();
        match self.store.del_in_db(db, &keys) {
            Ok(n) => {
                let _ = w.integer(n);
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_exists<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize) {
        if args.len() < 2 {
            let _ = w.error("ERR wrong number of arguments for 'exists' command");
            return;
        }
        let keys: Vec<&[u8]> = args[1..].iter().map(|k| k.as_slice()).collect();
        match self.store.exists_with_error_in_db(db, &keys) {
            Ok(n) => {
                let _ = w.integer(n);
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_expire<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize, unit: Duration) {
        if args.len() != 3 {
            let _ = w.error("ERR wrong number of arguments for expire command");
            return;
        }
        let max_units = (MAX_TTL.as_nanos() / unit.as_nanos()) as i64;
        let Some(mut n) = parse_i64(&args[2]) else {
            let _ = w.error("ERR invalid expire time");
            return;
        };
        if n > max_units {
            let _ = w.error("ERR invalid expire time");
            return;
        }
        if n < 0 {
            n = 0;
        }
        let ttl = Duration::from_nanos((n as u64).saturating_mul(unit.as_nanos() as u64));
        match self.store.expire_in_db(db, &args[1], ttl) {
            Ok(true) => {
                let _ = w.integer(1);
            }
            Ok(false) => {
                let _ = w.integer(0);
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_ttl<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize, unit: Duration) {
        if args.len() != 2 {
            let _ = w.error("ERR wrong number of arguments for ttl command");
            return;
        }
        match self.store.ttl_with_error_in_db(db, &args[1]) {
            Ok((_, false, _)) => {
                let _ = w.integer(-2);
            }
            Ok((_, true, false)) => {
                let _ = w.integer(-1);
            }
            Ok((ttl, true, true)) => {
                let v = (ttl.as_nanos() / unit.as_nanos()) as i64;
                let _ = w.integer(v);
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_info<W: Write>(&self, w: &mut Writer<W>) {
        let stats = self.store.stats();
        let get_stat = |k: &str| stats.get(k).map(String::as_str).unwrap_or("");
        let keyspace_lines = match self.store.status() {
            Ok(st) => {
                let mut ks = String::new();
                for idx in 0..st.databases {
                    let name = format!("db{}", idx);
                    if let Some(keys) = st.db_keys.get(&name) {
                        ks.push_str(&format!("{}:keys={},expires=0\r\n", name, keys));
                    }
                }
                ks
            }
            Err(_) => format!(
                "db0:keys={},expires={}\r\n",
                get_stat("keys"),
                get_stat("expires")
            ),
        };
        let mut body = format!(
            "# Server\r\n\
xrockscache_version:{}\r\n\
uptime_in_seconds:{}\r\n\
connected_clients:{}\r\n\
\r\n\
# Keyspace\r\n\
{}\
\r\n\
# XRocksCache\r\n\
databases:{}\r\n\
active_databases:{}\r\n\
max_key_bytes:{}\r\n\
max_value_bytes:{}\r\n\
max_ttl_seconds:{}\r\n\
aof_path:{}\r\n\
rocksdb_path:{}\r\n\
rocksdb_estimate_live_data_size:{}\r\n\
rocksdb_pending_compaction_bytes:{}\r\n\
rocksdb_auto_tuned:{}\r\n\
rocksdb_compression:{}\r\n\
rocksdb_disk_budget_bytes:{}\r\n\
rocksdb_memory_budget_bytes:{}\r\n\
rocksdb_block_cache_bytes:{}\r\n\
rocksdb_write_buffer_bytes:{}\r\n\
rocksdb_target_file_size_bytes:{}\r\n\
rocksdb_blob_files_enabled:{}\r\n\
rocksdb_min_blob_size_bytes:{}\r\n\
rocksdb_blob_file_size_bytes:{}\r\n\
rocksdb_blob_gc_enabled:{}\r\n\
rocksdb_max_background_jobs:{}\r\n\
rocksdb_max_subcompactions:{}\r\n\
rocksdb_soft_pending_bytes:{}\r\n\
rocksdb_hard_pending_bytes:{}\r\n\
rocksdb_rate_limiter_bytes_sec:{}\r\n\
rocksdb_periodic_compaction_sec:{}\r\n\
disk_warn_watermark_bytes:{}\r\n\
disk_slowdown_watermark_bytes:{}\r\n\
disk_reject_watermark_bytes:{}\r\n\
active_expire_enabled:{}\r\n\
active_expire_bucket_seconds:{}\r\n\
active_expire_interval_seconds:{}\r\n\
active_expire_cycle_budget_ms:{}\r\n\
active_expire_max_deletes_per_cycle:{}\r\n",
            self.version,
            self.started.elapsed().as_secs(),
            self.active.load(Ordering::SeqCst),
            keyspace_lines,
            get_stat("databases"),
            get_stat("active_databases"),
            get_stat("max_key"),
            get_stat("max_value"),
            get_stat("max_ttl_sec"),
            get_stat("aof_path"),
            get_stat("rocksdb_path"),
            get_stat("rocksdb_estimate_live_data_size"),
            get_stat("rocksdb_pending_compaction_bytes"),
            get_stat("rocksdb_auto_tuned"),
            get_stat("rocksdb_compression"),
            get_stat("rocksdb_disk_budget_bytes"),
            get_stat("rocksdb_memory_budget_bytes"),
            get_stat("rocksdb_block_cache_bytes"),
            get_stat("rocksdb_write_buffer_bytes"),
            get_stat("rocksdb_target_file_size_bytes"),
            get_stat("rocksdb_blob_files_enabled"),
            get_stat("rocksdb_min_blob_size_bytes"),
            get_stat("rocksdb_blob_file_size_bytes"),
            get_stat("rocksdb_blob_gc_enabled"),
            get_stat("rocksdb_max_background_jobs"),
            get_stat("rocksdb_max_subcompactions"),
            get_stat("rocksdb_soft_pending_bytes"),
            get_stat("rocksdb_hard_pending_bytes"),
            get_stat("rocksdb_rate_limiter_bytes_sec"),
            get_stat("rocksdb_periodic_compaction_sec"),
            get_stat("disk_warn_watermark_bytes"),
            get_stat("disk_slowdown_watermark_bytes"),
            get_stat("disk_reject_watermark_bytes"),
            get_stat("active_expire_enabled"),
            get_stat("active_expire_bucket_seconds"),
            get_stat("active_expire_interval_seconds"),
            get_stat("active_expire_cycle_budget_ms"),
            get_stat("active_expire_max_deletes_cycle"),
        );
        for key in [
            "get_hits",
            "get_misses",
            "get_hit_ratio",
            "disk_watermark_level",
            "disk_usage_bytes",
            "disk_free_bytes",
            "disk_reserve_bytes",
            "disk_sample_failed",
            "rocksdb_background_errors",
            "rocksdb_oldest_sst_age_sec",
            "rocksdb_immutable_memtables",
            "rocksdb_num_running_compactions",
            "rocksdb_num_running_flushes",
            "rocksdb_memtable_bytes",
            "rocksdb_l0_files",
            "write_rate_bytes_sec",
        ] {
            body.push_str(key);
            body.push(':');
            body.push_str(get_stat(key));
            body.push_str("\r\n");
        }
        let _ = w.bulk_string(&body);
    }

    fn cmd_client<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>]) {
        if args.len() >= 2 {
            match String::from_utf8_lossy(&args[1])
                .to_ascii_uppercase()
                .as_str()
            {
                "SETINFO" | "SETNAME" => {
                    let _ = w.simple_string("OK");
                    return;
                }
                "GETNAME" => {
                    let _ = w.nil();
                    return;
                }
                "ID" => {
                    let _ = w.integer(0);
                    return;
                }
                _ => {}
            }
        }
        let _ = w.error("ERR unsupported CLIENT subcommand");
    }

    fn cmd_incr_by<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize, delta: i64) {
        if args.len() != 2 {
            let _ = w.error("ERR wrong number of arguments for increment command");
            return;
        }
        match self.store.incr_by_in_db(db, &args[1], delta) {
            Ok(v) => {
                let _ = w.integer(v);
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }

    fn cmd_incr_by_arg<W: Write>(&self, w: &mut Writer<W>, args: &[Vec<u8>], db: usize, sign: i64) {
        if args.len() != 3 {
            let _ = w.error("ERR wrong number of arguments for increment command");
            return;
        }
        let Some(delta) = parse_i64(&args[2]) else {
            let _ = w.error("ERR value is not an integer or out of range");
            return;
        };
        if sign == -1 && delta == i64::MIN {
            let _ = w.error("ERR value is not an integer or out of range");
            return;
        }
        match self.store.incr_by_in_db(db, &args[1], sign * delta) {
            Ok(v) => {
                let _ = w.integer(v);
            }
            Err(err) => {
                let _ = w.error(&format_err(&err));
            }
        }
    }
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

fn parse_i64(bytes: &[u8]) -> Option<i64> {
    std::str::from_utf8(bytes).ok()?.parse::<i64>().ok()
}

fn format_err(err: &str) -> String {
    if err.starts_with("ERR ") || err.starts_with("WRONGPASS ") || err.starts_with("NOAUTH ") {
        err.to_string()
    } else {
        format!("ERR {}", err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_err_prefixes_plain_messages() {
        assert_eq!(format_err("ERR already"), "ERR already");
        assert_eq!(format_err("WRONGPASS bad"), "WRONGPASS bad");
        assert_eq!(format_err("NOAUTH req"), "NOAUTH req");
        assert_eq!(format_err("raw failure"), "ERR raw failure");
    }
}
