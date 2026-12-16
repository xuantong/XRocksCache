use std::fs;
use std::path::{Path, PathBuf};

/// Constrains detected host memory and CPU count using cgroup v1/v2 limits when running on Linux.
/// On non-Linux hosts or bare-metal environments without cgroup limits, returns the input values unchanged.
pub fn constrain_resources(mut memory: u64, mut cpus: usize) -> (u64, usize) {
    let mut roots = vec![
        PathBuf::from("/sys/fs/cgroup"),
        PathBuf::from("/sys/fs/cgroup/memory"),
        PathBuf::from("/sys/fs/cgroup/cpu"),
    ];

    if let Ok(data) = fs::read_to_string("/proc/self/cgroup") {
        for line in data.lines() {
            let mut parts = line.splitn(3, ':');
            let _id = parts.next();
            let controllers = match parts.next() {
                Some(c) => c,
                None => continue,
            };
            let rel_path = match parts.next() {
                Some(p) => p.trim_start_matches('/'),
                None => continue,
            };
            if controllers.is_empty() {
                roots.push(Path::new("/sys/fs/cgroup").join(rel_path));
            }
            for controller in controllers.split(',') {
                if controller == "memory" || controller == "cpu" {
                    roots.push(Path::new("/sys/fs/cgroup").join(controller).join(rel_path));
                }
            }
        }
    }

    for root in roots {
        let mut dir = root.as_path();
        while dir.starts_with("/sys/fs/cgroup") {
            for name in ["memory.max", "memory.limit_in_bytes"] {
                if let Ok(text) = fs::read_to_string(dir.join(name)) {
                    if let Ok(value) = text.trim().parse::<u64>() {
                        if value > 0 && (memory == 0 || value < memory) {
                            memory = value;
                        }
                    }
                }
            }

            let mut quota: i64 = 0;
            let mut period: i64 = 0;
            if let Ok(text) = fs::read_to_string(dir.join("cpu.max")) {
                let fields: Vec<&str> = text.split_whitespace().collect();
                if fields.len() == 2 {
                    quota = fields[0].parse().unwrap_or(0);
                    period = fields[1].parse().unwrap_or(0);
                }
            } else {
                if let Ok(q) = fs::read_to_string(dir.join("cpu.cfs_quota_us")) {
                    quota = q.trim().parse().unwrap_or(0);
                }
                if let Ok(p) = fs::read_to_string(dir.join("cpu.cfs_period_us")) {
                    period = p.trim().parse().unwrap_or(0);
                }
            }
            if quota > 0 && period > 0 {
                let limit = ((quota + period - 1) / period) as usize;
                if limit > 0 && limit < cpus {
                    cpus = limit;
                }
            }

            match dir.parent() {
                Some(parent) if parent != dir => dir = parent,
                _ => break,
            }
        }
    }

    (memory, cpus)
}
