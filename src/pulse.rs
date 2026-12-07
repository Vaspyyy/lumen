//! In-process Linux `/proc` telemetry replacing the external Go `pulse watch --json` child process.
//!
//! Samples `/proc/stat`, `/proc/meminfo`, and each tracked shell's descendant process tree
//! strictly when a window shows a tab bar or runs a tracked command — zero background daemon,
//! zero idle threads, zero wakeups when unneeded. `OpenPulse` still launches `pulse` if installed.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::config::Config;
use crate::platform::WindowId;

/// What a shell and everything it started use.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Use {
    pub pid: u32,
    pub gone: bool,
    pub cores: f32,
    pub memory: u64,
    pub processes: u32,
    pub job: Option<String>,
    #[serde(skip)]
    most: f32,
}

impl Use {
    /// Two panes' use as one tab's. The job is that of the pane that works most.
    pub fn with(mut self, other: &Use) -> Use {
        if other.job.is_some() && (self.job.is_none() || other.cores > self.most) {
            self.job = other.job.clone();
            self.most = other.cores;
        }
        self.cores += other.cores;
        self.memory += other.memory;
        self.processes += other.processes;
        self
    }

    pub fn notable(&self) -> bool {
        self.cores >= 0.2 || self.memory >= 1 << 30
    }

    pub fn work(&self) -> String {
        format!("{} · {}", cores(self.cores), bytes(self.memory))
    }

    pub fn describe(&self) -> String {
        match &self.job {
            Some(job) => format!("{job} · {}", self.work()),
            None => self.work(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Cpu {
    pub cores: f32,
    pub of: u32,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Memory {
    pub used: u64,
    pub total: u64,
}

/// One machine + per-shell telemetry snapshot.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Reading {
    pub v: u32,
    pub busy: bool,
    pub reasons: Vec<String>,
    pub line: String,
    pub cpu: Cpu,
    pub mem: Memory,
    pub pids: Vec<Use>,
}

impl Reading {
    #[allow(dead_code)]
    pub fn parse(line: &str) -> Option<Reading> {
        let reading: Reading = serde_json::from_str(line).ok()?;
        (reading.v == 1 && reading.cpu.of > 0).then_some(reading)
    }

    pub fn machine(&self) -> String {
        let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        format!(
            "cpu {:.1} of {} cores · memory {:.1} of {:.1} GB",
            self.cpu.cores,
            self.cpu.of,
            gb(self.mem.used),
            gb(self.mem.total)
        )
    }
}

pub fn cores(cores: f32) -> String {
    if (cores * 10.).round() == 10. { "1.0 core".to_string() } else { format!("{cores:.1} cores") }
}

pub fn bytes(bytes: u64) -> String {
    const GB: u64 = 1 << 30;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else {
        format!("{} MB", (bytes as f64 / (1 << 20) as f64).round())
    }
}

/// Locates the `pulse` executable for `OpenPulse` without running a daemon.
pub fn find(path: Option<&std::ffi::OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    let named: Vec<PathBuf> = path.map(|path| std::env::split_paths(path).collect()).unwrap_or_default();
    let usual = home.into_iter().flat_map(|home| [home.join("go/bin"), home.join(".local/bin")]);
    named.into_iter().chain(usual).filter(|folder| folder.is_absolute()).map(|folder| folder.join("pulse")).find(
        |program| std::fs::metadata(program).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0),
    )
}

#[derive(Clone, Copy, Default)]
struct SysCpuSample {
    busy_ticks: u64,
    total_ticks: u64,
}

/// In-process `/proc` monitor owned directly by the main loop.
pub struct Monitor {
    enabled: bool,
    every: Duration,
    ready: bool,
    ready_at: Option<Instant>,
    next_sample: Option<Instant>,
    reading: Option<Reading>,
    uses: HashMap<u32, Use>,
    wanted: HashMap<WindowId, Vec<u32>>,
    needed: HashMap<WindowId, bool>,
    prev_sys: Option<(Instant, SysCpuSample)>,
    prev_proc: HashMap<u32, u64>,
    cpu_count: u32,
    ticks_per_sec: f64,
    page_size: u64,
}

impl Monitor {
    pub fn new(config: &Config) -> Self {
        let cpu_count = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
        // SAFETY: `sysconf` queries immutable POSIX kernel constants.
        let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        Self {
            enabled: config.pulse.enabled,
            every: Duration::from_secs(u64::from(config.pulse.every.max(1))),
            ready: false,
            ready_at: None,
            next_sample: None,
            reading: None,
            uses: HashMap::new(),
            wanted: HashMap::new(),
            needed: HashMap::new(),
            prev_sys: None,
            prev_proc: HashMap::new(),
            cpu_count,
            ticks_per_sec,
            page_size,
        }
    }

    pub fn configure(&mut self, config: &Config) {
        let every = Duration::from_secs(u64::from(config.pulse.every.max(1)));
        if self.enabled == config.pulse.enabled && self.every == every {
            return;
        }
        self.enabled = config.pulse.enabled;
        self.every = every;
        if !self.enabled {
            self.reading = None;
            self.uses.clear();
            self.next_sample = None;
        } else if self.ready && self.any_needed() {
            self.next_sample = Some(Instant::now() + self.every);
        }
    }

    pub fn arm_after_first_frame(&mut self) {
        if !self.ready && self.ready_at.is_none() {
            // Defer first `/proc` walk past initial startup & first paint.
            self.ready_at = Some(Instant::now() + Duration::from_secs(1));
        }
    }

    pub fn pause(&mut self) {
        self.ready = false;
        self.ready_at = None;
        self.next_sample = None;
        self.reading = None;
        self.uses.clear();
        self.prev_sys = None;
        self.prev_proc.clear();
    }

    pub fn sync_window(&mut self, window: WindowId, pids: Vec<u32>, needed: bool) {
        self.wanted.insert(window, pids);
        self.needed.insert(window, needed);
        if self.enabled && self.ready && self.any_needed() {
            self.next_sample.get_or_insert_with(|| Instant::now() + self.every);
        } else if !self.any_needed() {
            self.next_sample = None;
            self.reading = None;
            self.uses.clear();
            self.prev_sys = None;
            self.prev_proc.clear();
        }
    }

    pub fn forget(&mut self, window: WindowId) {
        self.wanted.remove(&window);
        self.needed.remove(&window);
        if !self.any_needed() {
            self.next_sample = None;
            self.reading = None;
            self.uses.clear();
            self.prev_sys = None;
            self.prev_proc.clear();
        }
    }

    #[inline]
    fn any_needed(&self) -> bool {
        self.needed.values().any(|&v| v)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.enabled || !self.any_needed() {
            return None;
        }
        if !self.ready {
            return self.ready_at;
        }
        self.next_sample
    }

    /// Runs a sample if due. Returns `true` when `reading` changed so windows can repaint.
    pub fn tick(&mut self, now: Instant) -> bool {
        if !self.enabled || !self.any_needed() {
            return false;
        }
        if !self.ready {
            if self.ready_at.is_some_and(|at| now >= at) {
                self.ready = true;
                self.ready_at = None;
                // Take baseline tick counters silently without painting yet.
                self.prev_sys = read_sys_cpu().map(|s| (now, s));
                self.next_sample = Some(now + self.every);
            }
            return false;
        }
        if self.next_sample.is_none_or(|at| now < at) {
            return false;
        }
        self.next_sample = Some(now + self.every);
        self.sample(now);
        true
    }

    pub fn reading(&self) -> Option<&Reading> {
        self.reading.as_ref()
    }

    pub fn of(&self, pid: u32) -> Option<&Use> {
        self.uses.get(&pid).filter(|u| !u.gone)
    }

    pub fn resolve_program(&self) -> Option<PathBuf> {
        find(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref())
    }

    fn sample(&mut self, now: Instant) {
        let sys_now = read_sys_cpu().unwrap_or_default();
        let (elapsed_s, sys_cores) = match self.prev_sys.replace((now, sys_now)) {
            Some((prev_t, prev_s)) => {
                let dt = now.duration_since(prev_t).as_secs_f64().max(0.1);
                let dt_total = sys_now.total_ticks.saturating_sub(prev_s.total_ticks);
                let dt_busy = sys_now.busy_ticks.saturating_sub(prev_s.busy_ticks);
                let c = if dt_total > 0 { (dt_busy as f64 / dt_total as f64) * f64::from(self.cpu_count) } else { 0.0 };
                (dt, c as f32)
            },
            None => (self.every.as_secs_f64(), 0.0),
        };
        let (mem_used, mem_total) = read_meminfo();

        let mut roots: Vec<u32> = self.wanted.values().flatten().copied().collect();
        roots.sort_unstable();
        roots.dedup();

        let mut uses = HashMap::with_capacity(roots.len());
        let mut pids_out = Vec::with_capacity(roots.len());
        let mut next_proc = HashMap::new();

        if !roots.is_empty() {
            let (procs, children) = scan_proc_trees(&roots, self.page_size);
            for &root in &roots {
                let Some(root_info) = procs.get(&root) else {
                    let u = Use { pid: root, gone: true, ..Use::default() };
                    pids_out.push(u.clone());
                    uses.insert(root, u);
                    continue;
                };
                let mut stack = vec![root];
                let mut total_cores = 0.0f32;
                let mut total_mem = 0u64;
                let mut count = 0u32;
                let mut best_child: Option<(f32, u64, String)> = None;
                let _ = root_info;

                while let Some(p) = stack.pop() {
                    if let Some(info) = procs.get(&p) {
                        count += 1;
                        total_mem = total_mem.saturating_add(info.rss_bytes);
                        let ticks = info.cpu_ticks;
                        next_proc.insert(p, ticks);
                        let p_cores = self
                            .prev_proc
                            .get(&p)
                            .map(|&prev| {
                                let delta = ticks.saturating_sub(prev) as f64;
                                (delta / self.ticks_per_sec / elapsed_s) as f32
                            })
                            .unwrap_or(0.0);
                        total_cores += p_cores;
                        if p != root {
                            let replace = best_child.as_ref().is_none_or(|(bc, bm, _)| {
                                p_cores > *bc + 0.01 || ((p_cores - *bc).abs() <= 0.01 && info.rss_bytes > *bm)
                            });
                            if replace {
                                best_child = Some((p_cores, info.rss_bytes, info.comm.clone()));
                            }
                        }
                    }
                    if let Some(kids) = children.get(&p) {
                        stack.extend(kids.iter().copied());
                    }
                }
                let u = Use {
                    pid: root,
                    gone: false,
                    cores: total_cores,
                    memory: total_mem,
                    processes: count,
                    job: best_child.map(|(_, _, name)| name),
                    most: total_cores,
                };
                pids_out.push(u.clone());
                uses.insert(root, u);
            }
        }

        self.prev_proc = next_proc;
        let mem_frac = if mem_total > 0 { mem_used as f32 / mem_total as f32 } else { 0.0 };
        let busy = sys_cores >= (self.cpu_count as f32 * 0.5).max(1.5) || mem_frac >= 0.88;
        let mut reasons = Vec::new();
        if sys_cores >= (self.cpu_count as f32 * 0.5).max(1.5) {
            reasons.push(format!("cpu {:.1} of {} cores", sys_cores, self.cpu_count));
        }
        if mem_frac >= 0.88 {
            reasons.push(format!("memory {:.0}% used", mem_frac * 100.0));
        }
        let line = if busy {
            format!("busy: {}", reasons.join(", "))
        } else {
            format!("quiet: cpu {:.1} of {} cores", sys_cores, self.cpu_count)
        };
        self.uses = uses;
        self.reading = Some(Reading {
            v: 1,
            busy,
            reasons,
            line,
            cpu: Cpu { cores: sys_cores, of: self.cpu_count },
            mem: Memory { used: mem_used, total: mem_total },
            pids: pids_out,
        });
    }
}

struct ProcEntry {
    ppid: u32,
    comm: String,
    cpu_ticks: u64,
    rss_bytes: u64,
}

fn read_sys_cpu() -> Option<SysCpuSample> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    let mut vals = line.split_whitespace().filter_map(|s| s.parse::<u64>().ok());
    let user = vals.next().unwrap_or(0);
    let nice = vals.next().unwrap_or(0);
    let sys = vals.next().unwrap_or(0);
    let idle = vals.next().unwrap_or(0);
    let iowait = vals.next().unwrap_or(0);
    let irq = vals.next().unwrap_or(0);
    let softirq = vals.next().unwrap_or(0);
    let steal = vals.next().unwrap_or(0);
    let busy = user + nice + sys + irq + softirq + steal;
    let total = busy + idle + iowait;
    Some(SysCpuSample { busy_ticks: busy, total_ticks: total })
}

fn read_meminfo() -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total_kb = 0u64;
    let mut avail_kb = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
        if total_kb > 0 && avail_kb > 0 {
            break;
        }
    }
    (total_kb.saturating_sub(avail_kb) * 1024, total_kb * 1024)
}

fn read_proc_entry(pid: u32, page_size: u64, path: &mut String) -> Option<ProcEntry> {
    use std::fmt::Write;
    path.clear();
    let _ = write!(path, "/proc/{pid}/stat");
    let stat = std::fs::read_to_string(&*path).ok()?;
    let (lp, rp) = (stat.find('(')?, stat.rfind(')')?);
    if rp <= lp || rp + 2 >= stat.len() {
        return None;
    }
    let comm = stat[lp + 1..rp].to_string();
    let mut fields = stat[rp + 2..].split_whitespace();
    // Field 0 after ')' is state; 1 = ppid; 11 = utime; 12 = stime; 21 = rss (pages).
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().unwrap_or(0);
    let utime = fields.nth(9)?.parse::<u64>().unwrap_or(0);
    let stime = fields.next()?.parse::<u64>().unwrap_or(0);
    let rss_pages = fields.nth(8)?.parse::<u64>().unwrap_or(0);
    Some(ProcEntry {
        ppid,
        comm,
        cpu_ticks: utime.saturating_add(stime),
        rss_bytes: rss_pages.saturating_mul(page_size),
    })
}

/// Walks only the tracked shell subtrees via `/proc/<pid>/task/*/children` (Linux `CONFIG_PROC_CHILDREN`),
/// falling back to a full `/proc` scan only if the kernel does not expose `children` files.
fn scan_proc_trees(roots: &[u32], page_size: u64) -> (HashMap<u32, ProcEntry>, HashMap<u32, Vec<u32>>) {
    let mut procs = HashMap::with_capacity(roots.len() * 4);
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut stack: Vec<u32> = roots.to_vec();
    let mut path = String::with_capacity(48);
    let mut fallback = false;

    while let Some(pid) = stack.pop() {
        if procs.contains_key(&pid) {
            continue;
        }
        let Some(entry) = read_proc_entry(pid, page_size, &mut path) else {
            continue;
        };
        procs.insert(pid, entry);

        // Fast single-thread check: `/proc/<pid>/task/<pid>/children` first; inspect extra threads only if needed.
        use std::fmt::Write;
        path.clear();
        let _ = write!(path, "/proc/{pid}/task");
        let Ok(tids) = std::fs::read_dir(&path) else { continue };
        let mut kids = Vec::new();
        for tid_ent in tids.flatten() {
            let tid_name = tid_ent.file_name();
            let Some(tid_s) = tid_name.to_str() else { continue };
            path.clear();
            let _ = write!(path, "/proc/{pid}/task/{tid_s}/children");
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    for tok in text.split_whitespace() {
                        if let Ok(cpid) = tok.parse::<u32>() {
                            kids.push(cpid);
                            stack.push(cpid);
                        }
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Only trigger full fallback if the thread directory itself still exists (no CONFIG_PROC_CHILDREN).
                    path.clear();
                    let _ = write!(path, "/proc/{pid}/task/{tid_s}");
                    if std::path::Path::new(&path).exists() {
                        fallback = true;
                        break;
                    }
                },
                Err(_) => {},
            }
        }
        if fallback {
            break;
        }
        if !kids.is_empty() {
            kids.sort_unstable();
            kids.dedup();
            children.insert(pid, kids);
        }
    }

    if fallback {
        let all = scan_proc(page_size);
        let mut map: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&pid, info) in &all {
            map.entry(info.ppid).or_default().push(pid);
        }
        return (all, map);
    }
    (procs, children)
}

fn scan_proc(page_size: u64) -> HashMap<u32, ProcEntry> {
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return map;
    };
    let mut path = String::with_capacity(32);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        if let Some(info) = read_proc_entry(pid, page_size, &mut path) {
            map.insert(pid, info);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = r#"{"v":1,"at":"2026-11-11T03:30:00+01:00","window_ms":3000,"busy":true,"reasons":["a game (Hades) uses 68% GPU, 2.1 cores and 3.7 GB"],"line":"busy: a game (Hades) uses 68% GPU, 2.1 cores and 3.7 GB","games":["Hades"],"cpu":{"cores":8.04,"of":16,"temp":61.25},"mem":{"used":25769803776,"total":66571993088,"pressure":0},"gpus":[{"name":"RTX 3070","util":71}],"pids":[{"pid":4821,"handle":"4821.kfx","cores":5.56,"memory":4393533440,"processes":10,"job":"cargo build","top":"rustc syn"},{"pid":5133,"gone":true,"cores":0,"memory":0,"processes":0}]}"#;

    #[test]
    fn a_line_of_pulse() {
        let reading = Reading::parse(LINE).unwrap();
        assert!(reading.busy);
        assert_eq!(reading.line, "busy: a game (Hades) uses 68% GPU, 2.1 cores and 3.7 GB");
        assert_eq!(reading.machine(), "cpu 8.0 of 16 cores · memory 24.0 of 62.0 GB");
        assert_eq!(reading.pids.len(), 2);
        assert_eq!(reading.pids[0].describe(), "cargo build · 5.6 cores · 4.1 GB");
        assert!(reading.pids[0].notable());
        assert!(reading.pids[1].gone);
    }

    #[test]
    fn what_is_not_pulse_is_not_read() {
        assert_eq!(Reading::parse(""), None);
        assert_eq!(Reading::parse("pulse: unknown command watch"), None);
        assert_eq!(Reading::parse("{}"), None);
        assert_eq!(Reading::parse(&LINE.replace(r#""v":1"#, r#""v":2"#)), None);
        assert!(Reading::parse(&LINE.replace(r#""v":1"#, r#""v":1,"new":{"a":[1]}"#)).is_some());
    }

    #[test]
    fn sizes_and_work_in_words() {
        assert_eq!(bytes(43_012_096), "41 MB");
        assert_eq!(bytes(1 << 30), "1.0 GB");
        assert_eq!(bytes(9_556_302_233), "8.9 GB");
        assert_eq!(cores(0.), "0.0 cores");
        assert_eq!(cores(1.04), "1.0 core");
        assert_eq!(cores(5.56), "5.6 cores");
        let idle = Use { memory: 43_012_096, ..Use::default() };
        assert_eq!(idle.describe(), "0.0 cores · 41 MB");
        assert!(!idle.notable());
    }

    #[test]
    fn a_tab_is_its_panes_together() {
        let build =
            Use { cores: 5.5, memory: 4 << 30, processes: 10, job: Some("cargo build".into()), ..Use::default() };
        let idle = Use { cores: 0., memory: 1 << 29, processes: 1, ..Use::default() };
        let serve =
            Use { cores: 0.5, memory: 1 << 30, processes: 3, job: Some("npm run dev".into()), ..Use::default() };
        let tab = Use::default().with(&idle).with(&serve).with(&build);
        assert_eq!(tab.describe(), "cargo build · 6.0 cores · 5.5 GB");
        assert_eq!(tab.processes, 14);
        assert_eq!(Use::default().with(&build).with(&serve).job.as_deref(), Some("cargo build"));
        let test = Use { cores: 4., job: Some("cargo test".into()), ..Use::default() };
        let lint = Use { cores: 3., job: Some("cargo clippy".into()), ..Use::default() };
        assert_eq!(Use::default().with(&test).with(&lint).with(&build).job.as_deref(), Some("cargo build"));
    }

    #[test]
    fn pulse_is_found_where_programs_are_put() {
        let scratch = std::env::temp_dir().join(format!("lumen-pulse-{}", std::process::id()));
        let (bin, home) = (scratch.join("bin"), scratch.join("home"));
        let put = |folder: &Path, mode: u32| {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("pulse"), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(folder.join("pulse"), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let path = std::env::join_paths([scratch.join("empty"), bin.clone()]).unwrap();
        assert_eq!(find(Some(&path), Some(&home)), None);
        put(&home.join("go/bin"), 0o755);
        assert_eq!(find(Some(&path), Some(&home)), Some(home.join("go/bin/pulse")));
        assert_eq!(find(None, Some(&home)), Some(home.join("go/bin/pulse")));
        put(&bin, 0o644);
        assert_eq!(find(Some(&path), Some(&home)), Some(home.join("go/bin/pulse")));
        put(&bin, 0o755);
        assert_eq!(find(Some(&path), Some(&home)), Some(bin.join("pulse")));
        assert_eq!(find(None, None), None);
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn a_folder_that_is_not_named_from_the_root_is_passed_over() {
        let scratch = std::env::temp_dir().join(format!("lumen-pulse-here-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("pulse"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(scratch.join("pulse"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let up: PathBuf = std::env::current_dir().unwrap().components().skip(1).map(|_| "..").collect();
        let from_here = up.join(scratch.strip_prefix("/").unwrap());
        let there = from_here.join("pulse").is_file();
        let found = (
            find(Some(from_here.as_os_str()), Some(&from_here)),
            find(Some(std::ffi::OsStr::new("")), None),
            find(Some(scratch.as_os_str()), None),
        );
        std::fs::remove_dir_all(&scratch).unwrap();
        assert!(there);
        assert_eq!(found, (None, None, Some(scratch.join("pulse"))));
    }
}
