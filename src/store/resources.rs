use std::fs;
use std::path::Path;

/// Detects effective available CPU cores, constrained by Linux cgroup v1/v2 quotas when present.
pub fn detect_effective_cpus() -> usize {
    let raw = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    let (_, cpus) = constrain_resources(0, raw);
    cpus.max(1)
}

/// Constrains detected host memory and CPU count using cgroup v1/v2 limits when running on Linux.
/// On non-Linux hosts or bare-metal environments without cgroup limits, returns the input values unchanged.
pub fn constrain_resources(memory: u64, cpus: usize) -> (u64, usize) {
    constrain_resources_with_paths(
        memory,
        cpus,
        Path::new("/sys/fs/cgroup"),
        Path::new("/proc/self/cgroup"),
    )
}

fn constrain_resources_with_paths(
    mut memory: u64,
    mut cpus: usize,
    cgroup_root: &Path,
    proc_cgroup: &Path,
) -> (u64, usize) {
    let mut roots = vec![
        cgroup_root.to_path_buf(),
        cgroup_root.join("memory"),
        cgroup_root.join("cpu"),
    ];

    if let Ok(data) = fs::read_to_string(proc_cgroup) {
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
                roots.push(cgroup_root.join(rel_path));
            }
            for controller in controllers.split(',') {
                if controller == "memory" || controller == "cpu" {
                    roots.push(cgroup_root.join(controller).join(rel_path));
                }
            }
        }
    }

    for root in roots {
        let mut dir = root.as_path();
        while dir.starts_with(cgroup_root) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constrain_resources_cgroup_v2_and_v1() {
        let tmp = tempfile::tempdir().unwrap();

        // cgroup v2 nested path
        let cg2 = tmp.path().join("cg2");
        let pod_dir = cg2.join("kubepods/pod1");
        fs::create_dir_all(&pod_dir).unwrap();
        fs::write(pod_dir.join("memory.max"), "4294967296\n").unwrap();
        fs::write(pod_dir.join("cpu.max"), "250000 100000\n").unwrap();
        let proc_cg2 = tmp.path().join("proc_cg2");
        fs::write(&proc_cg2, "malformed_line\n0::/kubepods/pod1\n").unwrap();

        let (mem, cpus) =
            constrain_resources_with_paths(16 * 1024 * 1024 * 1024, 16, &cg2, &proc_cg2);
        assert_eq!(mem, 4294967296);
        assert_eq!(cpus, 3); // ceil(250000 / 100000)

        // cgroup v1 separate memory & cpu controllers
        let cg1 = tmp.path().join("cg1");
        let mem_dir = cg1.join("memory/docker/abc");
        let cpu_dir = cg1.join("cpu/docker/abc");
        fs::create_dir_all(&mem_dir).unwrap();
        fs::create_dir_all(&cpu_dir).unwrap();
        fs::write(mem_dir.join("memory.limit_in_bytes"), "2147483648\n").unwrap();
        fs::write(cpu_dir.join("cpu.cfs_quota_us"), "200000\n").unwrap();
        fs::write(cpu_dir.join("cpu.cfs_period_us"), "100000\n").unwrap();
        let proc_cg1 = tmp.path().join("proc_cg1");
        fs::write(
            &proc_cg1,
            "1:memory:/docker/abc\n2:cpu:/docker/abc\n3:onlytwo\n",
        )
        .unwrap();

        let (mem1, cpus1) =
            constrain_resources_with_paths(8 * 1024 * 1024 * 1024, 8, &cg1, &proc_cg1);
        assert_eq!(mem1, 2147483648);
        assert_eq!(cpus1, 2);
    }
}
