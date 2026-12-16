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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn test_write_limiter_queue_exceeds_one_second() {
        let limiter = Arc::new(WriteLimiter::new(10_000));
        // Reserve 0.7s on thread 1, then immediately try to reserve another 0.7s on main thread -> >1s rejected.
        let l1 = Arc::clone(&limiter);
        let t = std::thread::spawn(move || l1.wait(7_000));
        std::thread::sleep(Duration::from_millis(20));
        let second = limiter.wait(7_000);
        let first = t.join().unwrap();
        // Exactly one succeeds and the queued overflow rejects with write rate limit exceeded.
        assert!(first.is_ok() || second.is_ok());
        assert!(first.is_err() || second.is_err());
    }
}
