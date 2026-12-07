//! What the machine is busy with, as pulse tells it.
//!
//! pulse is a program of its own. Where it is installed, lumen runs
//! `pulse watch --json` and reads a line every few seconds: whether the
//! machine is busy, and what each pane's shell and everything it started
//! use. Which shells to look at, lumen says by writing their process ids to
//! pulse's input, so one pulse serves every window.
//!
//! Without pulse none of this is shown, and nothing else is missing.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use gpui::{App, AppContext, Context, Entity, EntityId, Global, Subscription, Task};
use serde::Deserialize;

use crate::config::Config;

/// What a shell and everything it started use.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Use {
    pub pid: u32,
    /// There is no such process any more.
    pub gone: bool,
    /// CPUs' worth of work.
    pub cores: f32,
    /// Bytes.
    pub memory: u64,
    pub processes: u32,
    /// The heaviest thing the shell started, with all below it: what the pane runs.
    pub job: Option<String>,
    /// For several panes taken together: the work of the pane the job is from.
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

    /// Something works here, or holds memory worth a look.
    pub fn notable(&self) -> bool {
        self.cores >= 0.2 || self.memory >= 1 << 30
    }

    /// The work and the memory: `5.6 cores · 4.1 GB`.
    pub fn work(&self) -> String {
        format!("{} · {}", cores(self.cores), bytes(self.memory))
    }

    /// In a few words: `cargo build · 5.6 cores · 4.1 GB`.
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

/// One line of `pulse watch --json`. pulse may add fields: what lumen
/// doesn't know, it leaves alone.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Reading {
    /// The version of the format: 1.
    pub v: u32,
    /// Too much is going on for a measurement to mean anything.
    pub busy: bool,
    pub reasons: Vec<String>,
    /// The verdict in one line, as pulse words it.
    pub line: String,
    pub cpu: Cpu,
    pub mem: Memory,
    pub pids: Vec<Use>,
}

impl Reading {
    /// What a line of pulse's output says. None for anything else: another
    /// program by the same name, or a format lumen doesn't know.
    pub fn parse(line: &str) -> Option<Reading> {
        let reading: Reading = serde_json::from_str(line).ok()?;
        (reading.v == 1 && reading.cpu.of > 0).then_some(reading)
    }

    /// The machine as a whole: `cpu 8.0 of 16 cores · memory 24.0 of 62.0 GB`.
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

/// CPUs' worth of work, as pulse words it.
pub fn cores(cores: f32) -> String {
    if (cores * 10.).round() == 10. { "1.0 core".to_string() } else { format!("{cores:.1} cores") }
}

/// A size, as pulse words it: `300 MB`, `4.1 GB`.
pub fn bytes(bytes: u64) -> String {
    const GB: u64 = 1 << 30;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else {
        format!("{} MB", (bytes as f64 / (1 << 20) as f64).round())
    }
}

/// Where pulse is: in a folder of `path` (the `PATH` lumen was started
/// with), or where `go install` and install scripts put a program. A lumen
/// started from the desktop's menu may not have been told of those folders,
/// though every shell in it has.
///
/// A folder that is not named from the root is passed over: an empty entry
/// in `PATH` means the folder lumen happens to be started in, and a file
/// called pulse there is not the user's program.
fn find(path: Option<&std::ffi::OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    let named: Vec<PathBuf> = path.map(|path| std::env::split_paths(path).collect()).unwrap_or_default();
    let usual = home.into_iter().flat_map(|home| [home.join("go/bin"), home.join(".local/bin")]);
    named.into_iter().chain(usual).filter(|folder| folder.is_absolute()).map(|folder| folder.join("pulse")).find(
        |program| std::fs::metadata(program).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0),
    )
}

/// The line that tells pulse which processes to report on from now on.
fn asking(pids: &[u32]) -> String {
    let mut line = "pids".to_string();
    for pid in pids {
        line.push(' ');
        line.push_str(&pid.to_string());
    }
    line.push('\n');
    line
}

/// The longest line that is read. A reading is a few thousand bytes: what
/// goes on and on without a line's end is not pulse, and is not kept.
const LONGEST: u64 = 1 << 20;

/// The next line of `output`, without its end, reusing `line` to avoid per-reading allocations.
fn next_line_into(output: &mut impl BufRead, longest: u64, line: &mut Vec<u8>) -> Option<Option<String>> {
    line.clear();
    let read = output.by_ref().take(longest).read_until(b'\n', line).ok()?;
    if line.last() != Some(&b'\n') {
        return (read as u64 >= longest).then_some(None);
    }
    Some(Some(String::from_utf8_lossy(line).trim_end_matches(['\n', '\r']).to_string()))
}

#[cfg(test)]
fn next_line(output: &mut impl BufRead, longest: u64) -> Option<Option<String>> {
    let mut line = Vec::new();
    next_line_into(output, longest, &mut line)
}

/// Makes writing to pulse's input fail where it would wait. A pulse that
/// has stopped reading must not stop lumen with it.
fn never_wait(input: &ChildStdin) {
    let fd = input.as_raw_fd();
    // SAFETY: `fd` is open for as long as `input` is borrowed, and these calls only change its flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// How long pulse may say nothing before it is taken for stuck, where it
/// is asked for a reading every `every` seconds.
fn patience(every: u32) -> Duration {
    Duration::from_secs(u64::from(every) * 3 + 5)
}

/// A pulse that is running, and its input.
struct Watch {
    child: Child,
    input: ChildStdin,
    /// What it is still to be told: what its input would not take at once.
    unsent: Vec<u8>,
    /// When it last said something, or was started.
    heard: Instant,
    _lines: Task<()>,
    _stuck: Task<()>,
}

impl Watch {
    /// Tells pulse what is waiting, as far as its input takes it now. The
    /// rest is told later, from where this stopped: a line is never told
    /// in part and then again from its start.
    fn tell(&mut self, more: &str) {
        self.unsent.extend_from_slice(more.as_bytes());
        self.unsent = send(&mut self.input, std::mem::take(&mut self.unsent));
    }
}

/// Writes `bytes` to `input` as far as that goes without waiting, and gives
/// back what is left.
fn send(input: &mut impl Write, mut bytes: Vec<u8>) -> Vec<u8> {
    while !bytes.is_empty() {
        match input.write(&bytes) {
            Ok(0) => break,
            Ok(sent) => drop(bytes.drain(..sent)),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {},
            // It would wait: pulse is not reading now. Or pulse is gone, and its
            // output ending says so.
            Err(_) => break,
        }
    }
    bytes
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// How long until pulse is looked for again where it was not found: it may
/// have been installed since.
const LOOK_AGAIN: Duration = Duration::from_secs(30);

/// After this many starts that led to nothing, pulse is left alone.
const TRIES: u32 = 3;
/// The wait before pulse is started again after it ended.
const AGAIN: Duration = Duration::from_secs(20);
/// How long pulse waits for lumen's first frame: a window that isn't shown gets none.
const FIRST_FRAME: Duration = Duration::from_secs(1);

/// The one pulse of this lumen, and what it said last.
pub struct Monitor {
    reading: Option<Reading>,
    uses: HashMap<u32, Use>,
    /// The shells each window wants to know about.
    wanted: HashMap<EntityId, Vec<u32>>,
    /// What pulse was last asked about.
    asked: Vec<u32>,
    /// The program, where it was found.
    program: Option<PathBuf>,
    watch: Option<Watch>,
    /// Starts in a row that ended without a reading.
    failed: u32,
    again: Option<Task<()>>,
    /// What the config said about pulse when this last looked.
    config: Option<crate::config::Pulse>,
    /// Whether pulse may start: once lumen has shown its first frame. Started next to
    /// it, pulse (and its first look at the GPU) made that frame late.
    ready: bool,
    /// Per-window flag: true when the window shows the tab bar or has a running tracked command.
    needed: HashMap<EntityId, bool>,
    /// Delayed shutdown when every window stops needing pulse so short commands don't churn spawns.
    idle_stop: Option<Task<()>>,
    _config: Subscription,
}

/// Where the monitor is found.
pub struct Pulse(pub Entity<Monitor>);

impl Global for Pulse {}

/// Gets pulse ready, if the config wants it and it is there. It starts with
/// [`begin_after_first_frame`].
pub fn init(cx: &mut App) {
    let monitor = cx.new(|cx| {
        let mut monitor = Monitor {
            reading: None,
            uses: HashMap::new(),
            wanted: HashMap::new(),
            asked: Vec::new(),
            program: None,
            watch: None,
            failed: 0,
            again: None,
            config: None,
            ready: false,
            needed: HashMap::new(),
            idle_stop: None,
            _config: cx.observe_global::<Config>(Monitor::config_changed),
        };
        monitor.config_changed(cx);
        monitor
    });
    cx.set_global(Pulse(monitor));
}

/// Starts pulse once the first window has shown a frame, or a moment later for a
/// window that isn't shown.
pub fn begin_after_first_frame(cx: &mut App) {
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, _| {
            // a next-frame callback runs before that frame is drawn: the one it adds runs after
            window.on_next_frame(|window, _| window.on_next_frame(|_, cx| begin(cx)));
        });
    }
    cx.spawn(async |cx| {
        cx.background_executor().timer(FIRST_FRAME).await;
        cx.update(begin);
    })
    .detach();
}

/// Stops pulse until the next window's first frame: the daemon's last window has closed,
/// and a lumen that waits looks at nothing.
pub fn pause(cx: &mut App) {
    let Some(Pulse(monitor)) = cx.try_global::<Pulse>() else { return };
    monitor.clone().update(cx, |monitor, cx| {
        monitor.ready = false;
        monitor.failed = 0;
        monitor.again = None;
        monitor.idle_stop = None;
        monitor.watch = None;
        monitor.reading = None;
        monitor.uses.clear();
        cx.notify();
    });
}

/// Lets pulse start, the first time it is called, while a window is open: a window that
/// closed again within [`FIRST_FRAME`] leaves a daemon with none.
fn begin(cx: &mut App) {
    if cx.windows().is_empty() {
        return;
    }
    let Some(Pulse(monitor)) = cx.try_global::<Pulse>() else { return };
    monitor.clone().update(cx, |monitor, cx| {
        if !monitor.ready {
            monitor.ready = true;
            if monitor.enabled() && monitor.any_needed() {
                monitor.start(cx);
            }
        }
    });
}

impl Monitor {
    /// What pulse said last, if it runs.
    pub fn reading(&self) -> Option<&Reading> {
        self.reading.as_ref()
    }

    /// Resolves the `pulse` executable even before the background watcher has started.
    pub fn resolve_program(&self) -> Option<PathBuf> {
        self.program.clone().or_else(|| find(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref()))
    }

    /// What a shell and everything it started use, as of the last reading.
    pub fn of(&self, pid: u32) -> Option<&Use> {
        self.uses.get(&pid).filter(|found| !found.gone)
    }

    /// A window says which shells it has, and whether any visible UI or running command needs pulse.
    pub fn sync_window(&mut self, window: EntityId, pids: Vec<u32>, needed: bool, cx: &mut Context<Self>) {
        self.wanted.insert(window, pids);
        self.needed.insert(window, needed);
        self.ask();
        self.sync_running(cx);
    }

    /// A window is gone.
    pub fn forget(&mut self, window: EntityId, cx: &mut Context<Self>) {
        self.wanted.remove(&window);
        self.needed.remove(&window);
        self.ask();
        self.sync_running(cx);
    }

    fn any_needed(&self) -> bool {
        self.needed.values().any(|&needed| needed)
    }

    fn sync_running(&mut self, cx: &mut Context<Self>) {
        if self.any_needed() {
            self.idle_stop = None;
            if self.ready && self.enabled() && self.watch.is_none() && self.again.is_none() && self.failed < TRIES {
                self.start(cx);
            }
        } else if self.watch.is_some() && self.idle_stop.is_none() {
            self.idle_stop = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(30)).await;
                let _ = this.update(cx, |this, cx| {
                    this.idle_stop = None;
                    if !this.any_needed() {
                        this.watch = None;
                        this.again = None;
                        this.reading = None;
                        this.uses.clear();
                        cx.notify();
                    }
                });
            }));
        }
    }

    fn ask(&mut self) {
        let mut pids: Vec<u32> = self.wanted.values().flatten().copied().collect();
        pids.sort_unstable();
        pids.dedup();
        if pids == self.asked {
            return;
        }
        if let Some(watch) = &mut self.watch {
            watch.tell(&asking(&pids));
        }
        self.asked = pids;
    }

    fn enabled(&self) -> bool {
        self.config.as_ref().is_some_and(|config| config.enabled)
    }

    fn config_changed(&mut self, cx: &mut Context<Self>) {
        let config = cx.global::<Config>().pulse.clone();
        if self.config.as_ref() == Some(&config) {
            return;
        }
        // it is started anew: with another wait between its readings, or not at all
        self.config = Some(config);
        self.failed = 0;
        self.again = None;
        self.idle_stop = None;
        self.watch = None;
        self.reading = None;
        self.uses.clear();
        if self.enabled() && self.ready && self.any_needed() {
            self.start(cx);
        }
        cx.notify();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let every = self.config.as_ref().map_or(3, |config| config.every);
        self.program = find(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref());
        let Some(program) = &self.program else {
            // No pulse on this machine: nothing to show, and nothing to say about it.
            // It may be installed while lumen runs, so it is looked for again later.
            self.again = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(LOOK_AGAIN).await;
                let _ = this.update(cx, |this, cx| {
                    if this.enabled() && this.any_needed() && this.watch.is_none() {
                        this.start(cx);
                    }
                });
            }));
            return;
        };
        let spawned = Command::new(program)
            .args(["watch", "--json", "--every", &every.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        // a pulse that can't be started is not asked again
        let Ok(mut child) = spawned else {
            self.failed = TRIES;
            return;
        };
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        never_wait(&input);
        let (tx, mut rx) = unbounded();
        std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            let mut buf = Vec::new();
            while let Some(line) = next_line_into(&mut output, LONGEST, &mut buf) {
                let too_long = line.is_none();
                // after a line that is too long, nothing more is read
                if tx.unbounded_send(line).is_err() || too_long {
                    break;
                }
            }
        });
        let lines = cx.spawn(async move |this, cx| {
            while let Some(line) = rx.next().await {
                if this.update(cx, |this, cx| this.take(line.as_deref(), cx)).is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| this.ended(cx));
        });
        // A pulse that is still there and says nothing would leave its last reading on
        // show for good: its silence ends it like its output ending does.
        let patience = patience(every);
        let stuck = cx.spawn(async move |this, cx| {
            let mut wait = patience;
            loop {
                cx.background_executor().timer(wait).await;
                let left = this
                    .update(cx, |this, _| this.watch.as_ref().map(|watch| patience.checked_sub(watch.heard.elapsed())));
                match left {
                    Ok(Some(Some(left))) => wait = left.max(Duration::from_millis(100)),
                    Ok(Some(None)) => {
                        let _ = this.update(cx, |this, cx| this.ended(cx));
                        return;
                    },
                    _ => return,
                }
            }
        });
        let mut watch = Watch { child, input, unsent: Vec::new(), heard: Instant::now(), _lines: lines, _stuck: stuck };
        watch.tell(&asking(&self.asked));
        self.watch = Some(watch);
    }

    /// A line pulse printed, or None for one that was too long to read.
    fn take(&mut self, line: Option<&str>, cx: &mut Context<Self>) {
        // a line that was on its way when pulse was let go says nothing any more
        let Some(watch) = &mut self.watch else {
            return;
        };
        let Some(reading) = line.and_then(Reading::parse) else {
            // not the pulse lumen knows: it is not asked again
            self.failed = TRIES;
            self.watch = None;
            self.reading = None;
            self.uses.clear();
            cx.notify();
            return;
        };
        watch.heard = Instant::now();
        // what its input would not take when the panes changed
        watch.tell("");
        self.failed = 0;
        self.uses = reading.pids.iter().map(|found| (found.pid, found.clone())).collect();
        self.reading = Some(reading);
        cx.notify();
    }

    /// pulse's output ended, or it has said nothing for too long: it is let go.
    fn ended(&mut self, cx: &mut Context<Self>) {
        if self.watch.take().is_none() {
            return;
        }
        self.reading = None;
        self.uses.clear();
        self.failed += 1;
        if self.enabled() && self.failed < TRIES {
            self.again = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(AGAIN).await;
                let _ = this.update(cx, |this, cx| {
                    if this.enabled() && this.any_needed() && this.watch.is_none() {
                        this.start(cx);
                    }
                });
            }));
        }
        cx.notify();
    }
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
        // a format from later, whose fields may mean something else
        assert_eq!(Reading::parse(&LINE.replace(r#""v":1"#, r#""v":2"#)), None);
        // fields lumen has never heard of are no reason to stop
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
        // the job of the pane that works most, in whichever order they come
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
        // where `go install` puts it, for a lumen whose PATH doesn't have that folder
        put(&home.join("go/bin"), 0o755);
        assert_eq!(find(Some(&path), Some(&home)), Some(home.join("go/bin/pulse")));
        assert_eq!(find(None, Some(&home)), Some(home.join("go/bin/pulse")));
        // a file that can't be run is not it; one on the PATH comes first
        put(&bin, 0o644);
        assert_eq!(find(Some(&path), Some(&home)), Some(home.join("go/bin/pulse")));
        put(&bin, 0o755);
        assert_eq!(find(Some(&path), Some(&home)), Some(bin.join("pulse")));
        assert_eq!(find(None, None), None);
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn a_folder_that_is_not_named_from_the_root_is_passed_over() {
        // An empty entry in PATH and `.` mean the folder lumen was started in. The
        // same folder, named from here and from the root:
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

    #[test]
    fn a_line_without_end_is_not_read() {
        // pulse ended in the middle of a line: what it had written of it says nothing
        let mut output = std::io::Cursor::new(b"one\r\ntwo\n\nhalf a li".to_vec());
        assert_eq!(next_line(&mut output, 16), Some(Some("one".to_string())));
        assert_eq!(next_line(&mut output, 16), Some(Some("two".to_string())));
        assert_eq!(next_line(&mut output, 16), Some(Some(String::new())));
        assert_eq!(next_line(&mut output, 16), None);
        assert_eq!(next_line(&mut output, 16), None);
        // as long as allowed is read, longer is not
        let mut output = std::io::Cursor::new(b"0123456789abcde\n0123456789abcdef\nmore\n".to_vec());
        assert_eq!(next_line(&mut output, 16), Some(Some("0123456789abcde".to_string())));
        assert_eq!(next_line(&mut output, 16), Some(None));
        let mut endless = std::io::repeat(b'x').take(1 << 30);
        assert_eq!(next_line(&mut BufReader::new(&mut endless), LONGEST), Some(None));
        assert!(endless.limit() > (1 << 30) - 2 * LONGEST);
    }

    /// An input that takes so many bytes and then would wait.
    struct Narrow(Vec<u8>, usize);

    impl Write for Narrow {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let room = self.1 - self.0.len();
            if room == 0 {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let taken = room.min(bytes.len()).min(5);
            self.0.extend_from_slice(&bytes[..taken]);
            Ok(taken)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn what_pulse_does_not_take_at_once_is_told_later() {
        let mut input = Narrow(Vec::new(), 12);
        let mut unsent = send(&mut input, b"pids 4821 5133\n".to_vec());
        assert_eq!(input.0, b"pids 4821 51");
        assert_eq!(unsent, b"33\n");
        // still no room: nothing is lost, and nothing told twice
        unsent = send(&mut input, unsent);
        unsent.extend_from_slice(b"pids 7\n");
        input.1 = 64;
        assert!(send(&mut input, unsent).is_empty());
        assert_eq!(input.0, b"pids 4821 5133\npids 7\n");
    }

    #[test]
    fn a_silent_pulse_is_given_time() {
        assert_eq!(patience(3), Duration::from_secs(14));
        assert_eq!(patience(60), Duration::from_secs(185));
    }

    #[test]
    fn pulse_is_asked_in_its_own_words() {
        assert_eq!(asking(&[4821, 5133]), "pids 4821 5133\n");
        assert_eq!(asking(&[]), "pids\n");
    }
}
