// threads.rs - per-thread and per-core CPU numbers for the system monitor.
//
// Spliced into lib.rs with `include!("threads.rs");` (same way as commands.rs), plus
// `get_thread_stats,` in tauri::generate_handler![..]. Reads /proc directly, so it needs no
// extra crates. The monitor only calls it while its "Threads" tab is open, so it costs nothing
// the rest of the time.
//
// cpu_percent is the share of ONE core (like top): 100 = a thread using a whole core.
// `core` is the CPU a thread last ran on (field 39 of /proc/<pid>/task/<tid>/stat).

#[derive(Clone)]
#[cfg_attr(not(qb_test), derive(serde::Serialize))]
pub struct QbThreadRow {
    pub pid: u32,
    pub tid: u32,
    pub name: String,
    pub proc_kind: String,
    pub cpu_percent: f32,
    pub core: u32,
}

#[derive(Clone)]
#[cfg_attr(not(qb_test), derive(serde::Serialize))]
pub struct QbThreadStats {
    pub ncores: usize,
    /// Whole-machine load per logical CPU, 0..100.
    pub cores: Vec<f32>,
    /// How much of each core the browser's threads used (by the core they last ran on), 0..100.
    pub browser_cores: Vec<f32>,
    /// Busiest threads first (only those above ~0.1%, capped).
    pub threads: Vec<QbThreadRow>,
    pub thread_count: usize,
    pub process_count: usize,
    /// Sum of EVERY thread's cpu_percent (also the ones too small to be listed), in % of one core.
    pub total_cpu_percent: f32,
}

struct QbThreadSampler {
    at: Option<std::time::Instant>,
    ticks: std::collections::HashMap<(u32, u32), u64>,
    cpu_prev: Vec<(u64, u64)>, // per core: (busy, total) jiffies
    cores_at: Option<std::time::Instant>,
    cores_last: Vec<f32>,
    last: Option<QbThreadStats>,
}

fn qb_thread_sampler() -> &'static std::sync::Mutex<QbThreadSampler> {
    static S: std::sync::OnceLock<std::sync::Mutex<QbThreadSampler>> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        std::sync::Mutex::new(QbThreadSampler {
            at: None,
            ticks: std::collections::HashMap::new(),
            cpu_prev: Vec::new(),
            cores_at: None,
            cores_last: Vec::new(),
            last: None,
        })
    })
}

/// Splits a /proc/<pid>/stat style line into (comm, fields after the closing parenthesis).
/// The command name may contain spaces and parentheses, so it is found by the LAST ')'.
/// fields[0] is field 3 (state), so field N lives at fields[N - 3].
fn qb_split_stat(s: &str) -> Option<(&str, Vec<&str>)> {
    let l = s.find('(')?;
    let r = s.rfind(')')?;
    if r < l { return None; }
    Some((&s[l + 1..r], s[r + 1..].split_whitespace().collect()))
}

fn qb_proc_kind(pid: u32) -> String {
    let Ok(raw) = std::fs::read(format!("/proc/{}/cmdline", pid)) else { return "?".into() };
    let mut kind: Option<String> = None;
    let mut sub: Option<String> = None;
    for a in raw.split(|b| *b == 0).filter(|a| !a.is_empty()) {
        let a = String::from_utf8_lossy(a);
        if let Some(t) = a.strip_prefix("--type=") { kind = Some(t.to_string()); }
        if let Some(t) = a.strip_prefix("--utility-sub-type=") {
            // e.g. network.mojom.NetworkService -> network
            sub = Some(t.split('.').next().unwrap_or(t).to_string());
        }
    }
    match (kind, sub) {
        (None, _) => "Main app".into(),
        (Some(k), Some(s)) if k == "utility" => format!("utility ({})", s),
        (Some(k), _) => k,
    }
}

/// The process itself plus every descendant (renderers, GPU, network, zygote, ...).
fn qb_process_tree(root: u32) -> Vec<u32> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(s) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else { continue };
            let Some((_, f)) = qb_split_stat(&s) else { continue };
            if let Some(ppid) = f.get(1).and_then(|v| v.parse::<u32>().ok()) {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() {
        if let Some(kids) = children.get(&out[i]) { out.extend(kids.iter().copied()); }
        i += 1;
    }
    out
}

/// Per logical CPU (busy, total) jiffies from /proc/stat. Guest time is already inside user.
fn qb_core_times() -> Vec<(u64, u64)> {
    let Ok(s) = std::fs::read_to_string("/proc/stat") else { return Vec::new() };
    let mut out = Vec::new();
    for line in s.lines() {
        let Some(rest) = line.strip_prefix("cpu") else { continue };
        if !rest.starts_with(|c: char| c.is_ascii_digit()) { continue; } // skip the aggregate "cpu " line
        let v: Vec<u64> = line.split_whitespace().skip(1).take(8).filter_map(|n| n.parse().ok()).collect();
        if v.len() < 4 { continue; }
        let total: u64 = v.iter().sum();
        let idle = v[3] + v.get(4).copied().unwrap_or(0); // idle + iowait
        out.push((total.saturating_sub(idle), total));
    }
    out
}

extern "C" {
    fn sysconf(name: i32) -> i64;
}

/// Per-core load since the previous call (cached for calls less than 0.3 s apart).
fn qb_sample_cores(s: &mut QbThreadSampler, now: std::time::Instant) -> Vec<f32> {
    if let Some(t) = s.cores_at {
        if now.duration_since(t).as_secs_f64() < 0.3 && !s.cores_last.is_empty() { return s.cores_last.clone(); }
    }
    let cores_now = qb_core_times();
    let ncores = cores_now.len();
    let mut cores = vec![0f32; ncores];
    if s.cpu_prev.len() == ncores {
        for i in 0..ncores {
            let db = cores_now[i].0.saturating_sub(s.cpu_prev[i].0) as f32;
            let dtot = cores_now[i].1.saturating_sub(s.cpu_prev[i].1) as f32;
            if dtot > 0.0 { cores[i] = (db / dtot * 100.0).clamp(0.0, 100.0); }
        }
    }
    s.cpu_prev = cores_now;
    s.cores_at = Some(now);
    s.cores_last = cores.clone();
    cores
}

/// `cores_only` skips the process/thread scan (the Usage graph's per-core view only needs the cores).
pub fn qb_thread_stats(cores_only: bool) -> QbThreadStats {
    let mut s = qb_thread_sampler().lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();

    let cores = qb_sample_cores(&mut s, now);
    let ncores = cores.len();
    if cores_only {
        return QbThreadStats {
            ncores, cores, browser_cores: vec![0f32; ncores], threads: Vec::new(),
            thread_count: 0, process_count: 0, total_cpu_percent: 0.0,
        };
    }

    let dt = s.at.map(|t| now.duration_since(t).as_secs_f64());
    // Two full callers in the same moment: hand back the previous answer instead of dividing by ~0.
    if let (Some(dt), Some(last)) = (dt, s.last.as_ref()) {
        if dt < 0.3 { return last.clone(); }
    }

    let clk = {
        let v = unsafe { sysconf(2) }; // _SC_CLK_TCK
        if v > 0 { v as f64 } else { 100.0 }
    };

    // ---- per-thread load ----
    let pids = qb_process_tree(std::process::id());
    let mut new_ticks: std::collections::HashMap<(u32, u32), u64> = std::collections::HashMap::new();
    let mut rows: Vec<QbThreadRow> = Vec::new();
    let mut thread_count = 0usize;
    let mut browser_cores = vec![0f32; ncores];
    let mut total_cpu = 0f32;

    for pid in &pids {
        let kind = qb_proc_kind(*pid);
        let Ok(dir) = std::fs::read_dir(format!("/proc/{}/task", pid)) else { continue };
        for e in dir.flatten() {
            let Some(tid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(text) = std::fs::read_to_string(format!("/proc/{}/task/{}/stat", pid, tid)) else { continue };
            let Some((comm, f)) = qb_split_stat(&text) else { continue };
            let num = |n: usize| f.get(n - 3).and_then(|v| v.parse::<u64>().ok());
            let (Some(ut), Some(st)) = (num(14), num(15)) else { continue };
            let core = num(39).unwrap_or(0) as u32;
            let ticks = ut + st;
            thread_count += 1;
            new_ticks.insert((*pid, tid), ticks);

            let cpu = match (dt, s.ticks.get(&(*pid, tid))) {
                (Some(dt), Some(prev)) if dt > 0.0 => {
                    (ticks.saturating_sub(*prev) as f64 / (clk * dt) * 100.0) as f32
                }
                _ => 0.0,
            };
            total_cpu += cpu;
            if (core as usize) < ncores { browser_cores[core as usize] += cpu; }
            if cpu >= 0.1 {
                rows.push(QbThreadRow { pid: *pid, tid, name: comm.to_string(), proc_kind: kind.clone(), cpu_percent: cpu, core });
            }
        }
    }
    for b in browser_cores.iter_mut() { *b = b.clamp(0.0, 100.0); }
    rows.sort_by(|a, b| b.cpu_percent.partial_cmp(&a.cpu_percent).unwrap_or(std::cmp::Ordering::Equal).then(a.tid.cmp(&b.tid)));
    rows.truncate(80);

    s.ticks = new_ticks;
    s.at = Some(now);
    let out = QbThreadStats { ncores, cores, browser_cores, threads: rows, thread_count, process_count: pids.len(), total_cpu_percent: total_cpu };
    s.last = Some(out.clone());
    out
}

// Not `pub`: like everything in commands.rs this is spliced into the crate root, where Tauri rejects
// `pub` commands. Async + spawn_blocking keeps the /proc reads off the main thread.
#[cfg(not(qb_test))]
#[tauri::command]
async fn get_thread_stats(cores_only: Option<bool>) -> Result<QbThreadStats, String> {
    let co = cores_only.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || qb_thread_stats(co)).await.map_err(|e| e.to_string())
}
