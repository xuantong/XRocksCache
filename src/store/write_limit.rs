use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Schedules shared write byte budgets evenly, waiting at most 1 second.
/// Does not accumulate idle tokens so bursty traffic cannot bypass the rate limit.
pub struct WriteLimiter {
    next: Mutex<Option<Instant>>,
    bytes_per_second: i64,
}

impl WriteLimiter {
    pub fn new(bytes_per_second: i64) -> Self {
        Self {
            next: Mutex::new(None),
            bytes_per_second,
        }
    }

    pub fn bytes_per_second(&self) -> i64 {
        self.bytes_per_second
    }

    pub fn wait(&self, bytes: i64) -> Result<(), String> {
        if bytes < 0 || self.bytes_per_second <= 0 {
            return Err("ERR invalid write budget".to_string());
        }
        if bytes > self.bytes_per_second {
            return Err("ERR write rate limit exceeded".to_string());
        }
        let nanos = (bytes as i128 * 1_000_000_000i128) / (self.bytes_per_second as i128);
        let duration = Duration::from_nanos(nanos as u64);

        let sleep_dur = {
            let mut next_guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let start = match *next_guard {
                Some(prev) if prev > now => prev,
                _ => now,
            };
            let end = start + duration;
            if end.saturating_duration_since(now) > Duration::from_secs(1) {
                return Err("ERR write rate limit exceeded".to_string());
            }
            *next_guard = Some(end);
            end.saturating_duration_since(now)
        };

        if !sleep_dur.is_zero() {
            std::thread::sleep(sleep_dur);
        }
        Ok(())
    }
}
