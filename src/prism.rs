//! Prism desktop/terminal host integration for lumen.
//!
//! Provides:
//! 1. An off-UI-thread [`Monitor`] that polls `prism brief --json` for active
//!    pane working directories (debounced, zero idle wakeups, zero render-thread
//!    blocking) to drive the persistent Prism status pill and drawer tooltip.
//! 2. Fast `path:Symbol` resolution ([`resolve_symbol_line`]) for clickable
//!    Prism symbol refs in scrollback, using `prism seek --json` with a zero-spawn
//!    in-process line-scanner fallback.
//! 3. Rich OSC 133 command-block classification and summaries
//!    ([`classify_command`], [`summarize_block`]) for `crux`, `recap`, `glint`,
//!    `lens`, `seek`, `peek`, `splice`, `pack`, and `prism`.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::platform::WindowId;

/// Locates the `prism` executable on `PATH` or in `~/go/bin` / `~/.local/bin`.
pub fn find(path: Option<&std::ffi::OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    let named: Vec<PathBuf> = path.map(|p| std::env::split_paths(p).collect()).unwrap_or_default();
    let usual = home.into_iter().flat_map(|h| [h.join("go/bin"), h.join(".local/bin")]);
    named
        .into_iter()
        .chain(usual)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("prism"))
        .find(|prog| std::fs::metadata(prog).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0))
}

/// Changed symbol entry from `prism brief --json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ChangedSymbol {
    pub ref_id: String,
    pub kind: String,
    pub mark: String,
    pub line: u32,
    pub end: u32,
}

/// Last `crux` test/build verdict from `prism brief --json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LastRun {
    pub command: String,
    pub exit: i32,
    pub by: String,
    pub age: String,
    pub failing: Vec<String>,
}

/// Suggested next command from `prism brief --json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NextAction {
    pub cmd: String,
    pub why: String,
}

/// Compact repo & work snapshot for one working directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub root: PathBuf,
    pub repo_name: String,
    pub branch: String,
    pub head_short: String,
    pub stack: String,
    pub uncommitted_count: usize,
    pub branch_file_count: usize,
    pub changed_symbols: Vec<ChangedSymbol>,
    pub last_run: Option<LastRun>,
    pub next: Vec<NextAction>,
}

impl Snapshot {
    /// Short label rendered inside the tab bar's Prism status pill.
    pub fn pill_label(&self) -> String {
        let mut parts = Vec::new();
        if !self.branch.is_empty() {
            parts.push(truncate_chars(&self.branch, 18));
        } else if !self.head_short.is_empty() {
            parts.push(self.head_short.clone());
        } else if !self.repo_name.is_empty() {
            parts.push(truncate_chars(&self.repo_name, 16));
        }
        let changed = self.changed_symbols.len();
        if changed > 0 {
            parts.push(format!("{changed}Δ"));
        } else if self.uncommitted_count > 0 {
            parts.push(format!("{}M", self.uncommitted_count));
        }
        if let Some(ref run) = self.last_run {
            if run.exit == 0 {
                parts.push("✓".into());
            } else {
                parts.push("✗".into());
            }
        }
        parts.join(" ")
    }

    /// Multi-line hover card (Prism drawer summary) for the status pill.
    pub fn tooltip_lines(&self, machine_line: Option<&str>) -> Vec<String> {
        let mut lines = Vec::new();
        let mut head = self.repo_name.clone();
        if !self.branch.is_empty() {
            head.push_str(" · ");
            head.push_str(&self.branch);
        } else if !self.head_short.is_empty() {
            head.push_str(" · ");
            head.push_str(&self.head_short);
        }
        if !self.stack.is_empty() {
            head.push_str(" · ");
            head.push_str(&truncate_chars(&self.stack, 32));
        }
        if !head.is_empty() {
            lines.push(head);
        }

        if self.uncommitted_count == 0 && self.branch_file_count == 0 && self.changed_symbols.is_empty() {
            lines.push("changes: clean".into());
        } else {
            let mut summary = Vec::new();
            if self.uncommitted_count > 0 {
                summary.push(format!("{} uncommitted", self.uncommitted_count));
            }
            if !self.changed_symbols.is_empty() {
                summary.push(format!("{} changed symbols", self.changed_symbols.len()));
            }
            if !summary.is_empty() {
                lines.push(format!("changes: {}", summary.join(", ")));
            }
            for sym in self.changed_symbols.iter().take(4) {
                lines.push(format!("  [{}] {}", sym.mark, truncate_chars(&sym.ref_id, 52)));
            }
            if self.changed_symbols.len() > 4 {
                lines.push(format!("  … +{} more", self.changed_symbols.len() - 4));
            }
        }

        if let Some(ref run) = self.last_run {
            let verdict = if run.exit == 0 { "ok".to_string() } else { format!("FAILED (exit {})", run.exit) };
            lines.push(format!("last crux: {verdict} `{}` ({} ago)", truncate_chars(&run.command, 36), run.age));
            for f in run.failing.iter().take(2) {
                lines.push(format!("  [failing] {}", truncate_chars(f, 52)));
            }
        }

        if let Some(load) = machine_line
            && !load.is_empty()
        {
            lines.push(format!("pulse: {load}"));
        }

        if let Some(next) = self.next.first() {
            lines.push(format!("click runs prism · shift+click runs `{}`", truncate_chars(&next.cmd, 34)));
        } else {
            lines.push("click runs prism".into());
        }
        lines
    }

    /// Whether the last recorded `crux` run failed.
    pub fn last_run_failed(&self) -> bool {
        self.last_run.as_ref().is_some_and(|r| r.exit != 0)
    }

    /// Whether the last recorded `crux` run passed.
    pub fn last_run_ok(&self) -> bool {
        self.last_run.as_ref().is_some_and(|r| r.exit == 0)
    }

    /// Preferred next command for shift-click on the Prism status pill.
    pub fn primary_next_cmd(&self) -> Option<&str> {
        self.next.first().map(|n| n.cmd.as_str())
    }
}

#[derive(Deserialize)]
struct BriefEnvelope {
    #[serde(default)]
    repo: Option<BriefRepo>,
    #[serde(default)]
    result: Option<BriefResult>,
    #[serde(default)]
    next: Vec<NextAction>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BriefRepo {
    root: String,
    git: bool,
    branch: String,
    head: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BriefResult {
    root: String,
    stack: String,
    uncommitted: Vec<String>,
    branch_files: Vec<String>,
    symbols: Vec<RawChangedSymbol>,
    last_run: Option<LastRun>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawChangedSymbol {
    #[serde(rename = "ref")]
    ref_id: String,
    kind: String,
    mark: String,
    line: u32,
    end: u32,
}

/// Parses `prism brief --json` (`prism/1` envelope) into a [`Snapshot`].
/// Returns `None` if the directory is not a git repo or JSON is invalid.
pub fn parse_brief_json(bytes: &[u8]) -> Option<Snapshot> {
    let env: BriefEnvelope = serde_json::from_slice(bytes).ok()?;
    let repo = env.repo?;
    if !repo.git {
        return None;
    }
    let result = env.result.unwrap_or_default();
    let root_str = if !result.root.is_empty() { result.root } else { repo.root };
    let root = PathBuf::from(&root_str);
    let repo_name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let head_short = repo.head.chars().take(7).collect();
    let changed_symbols = result
        .symbols
        .into_iter()
        .map(|s| ChangedSymbol { ref_id: s.ref_id, kind: s.kind, mark: s.mark, line: s.line, end: s.end })
        .collect();
    Some(Snapshot {
        root,
        repo_name,
        branch: repo.branch,
        head_short,
        stack: result.stack,
        uncommitted_count: result.uncommitted.len(),
        branch_file_count: result.branch_files.len(),
        changed_symbols,
        last_run: result.last_run,
        next: env.next,
    })
}

struct CachedEntry {
    snapshot: Option<Snapshot>,
    fetched_at: Instant,
    dirty: bool,
}

/// Off-UI-thread Prism repo briefing monitor owned by the main event loop.
///
/// Mirrors [`crate::pulse::Monitor`]: zero work when `prism` is absent or no
/// window shows the tab bar, debounced refreshes, and instant invalidation when
/// a command finishes in an active pane.
pub struct Monitor {
    bin: Option<PathBuf>,
    ready: bool,
    ready_at: Option<Instant>,
    wanted: HashMap<WindowId, Option<PathBuf>>,
    needed: HashMap<WindowId, bool>,
    cache: HashMap<PathBuf, CachedEntry>,
    in_flight: HashSet<PathBuf>,
    tx: Sender<(PathBuf, Option<Snapshot>)>,
    rx: Receiver<(PathBuf, Option<Snapshot>)>,
    refresh_every: Duration,
}

impl Monitor {
    pub fn new() -> Self {
        let bin = find(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref());
        let (tx, rx) = mpsc::channel();
        Self {
            bin,
            ready: false,
            ready_at: None,
            wanted: HashMap::new(),
            needed: HashMap::new(),
            cache: HashMap::new(),
            in_flight: HashSet::new(),
            tx,
            rx,
            refresh_every: Duration::from_secs(6),
        }
    }

    pub fn arm_after_first_frame(&mut self) {
        if self.bin.is_some() && !self.ready && self.ready_at.is_none() {
            self.ready_at = Some(Instant::now() + Duration::from_millis(600));
        }
    }

    pub fn pause(&mut self) {
        self.ready = false;
        self.ready_at = None;
    }

    pub fn sync_window(&mut self, window: WindowId, cwd: Option<PathBuf>, needed: bool) {
        self.wanted.insert(window, cwd);
        self.needed.insert(window, needed);
    }

    pub fn forget(&mut self, window: WindowId) {
        self.wanted.remove(&window);
        self.needed.remove(&window);
    }

    /// Marks `cwd` stale so the next `tick` refreshes it (e.g. after a command exits).
    pub fn invalidate(&mut self, cwd: &Path) {
        if let Some(entry) = self.cache.get_mut(cwd) {
            entry.dirty = true;
        }
    }

    #[inline]
    fn any_needed(&self) -> bool {
        self.bin.is_some() && self.needed.values().any(|&v| v)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.any_needed() {
            return None;
        }
        if !self.ready {
            return self.ready_at;
        }
        let mut earliest: Option<Instant> = None;
        for (wid, cwd) in &self.wanted {
            if !self.needed.get(wid).copied().unwrap_or(false) {
                continue;
            }
            let Some(cwd) = cwd else { continue };
            if self.in_flight.contains(cwd) {
                // Poll soon to pick up background thread result quickly.
                let soon = Instant::now() + Duration::from_millis(120);
                earliest = Some(earliest.map_or(soon, |e| e.min(soon)));
                continue;
            }
            let due = match self.cache.get(cwd) {
                None => Instant::now(),
                Some(entry) if entry.dirty => entry.fetched_at + Duration::from_millis(400),
                Some(entry) => entry.fetched_at + self.refresh_every,
            };
            earliest = Some(earliest.map_or(due, |e| e.min(due)));
        }
        earliest
    }

    /// Drains finished background `prism brief --json` polls and launches due
    /// refreshes. Returns `true` when any cached snapshot changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        while let Ok((cwd, snap)) = self.rx.try_recv() {
            self.in_flight.remove(&cwd);
            let prev = self.cache.get(&cwd).and_then(|e| e.snapshot.as_ref());
            if prev != snap.as_ref() {
                changed = true;
            }
            self.cache.insert(cwd, CachedEntry { snapshot: snap, fetched_at: now, dirty: false });
        }

        if !self.any_needed() {
            return changed;
        }
        if !self.ready {
            if self.ready_at.is_some_and(|at| now >= at) {
                self.ready = true;
                self.ready_at = None;
            } else {
                return changed;
            }
        }
        let Some(ref bin) = self.bin else { return changed };

        let mut to_fetch = Vec::new();
        for (wid, cwd) in &self.wanted {
            if !self.needed.get(wid).copied().unwrap_or(false) {
                continue;
            }
            let Some(cwd) = cwd else { continue };
            if self.in_flight.contains(cwd) {
                continue;
            }
            let stale = match self.cache.get(cwd) {
                None => true,
                Some(entry) if entry.dirty => {
                    now.saturating_duration_since(entry.fetched_at) >= Duration::from_millis(400)
                },
                Some(entry) => now.saturating_duration_since(entry.fetched_at) >= self.refresh_every,
            };
            if stale && !to_fetch.contains(cwd) {
                to_fetch.push(cwd.clone());
            }
        }

        for cwd in to_fetch {
            self.in_flight.insert(cwd.clone());
            let bin = bin.clone();
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let snap = fetch_brief(&bin, &cwd);
                let _ = tx.send((cwd, snap));
            });
        }

        // Bound cache size so long-lived sessions don't retain old paths forever.
        if self.cache.len() > 64 {
            let active: HashSet<&PathBuf> = self.wanted.values().flatten().collect();
            self.cache.retain(|k, _| active.contains(k));
        }

        changed
    }

    /// Returns the latest cached Prism snapshot for `cwd`, if it is a git repo.
    pub fn of(&self, cwd: Option<&Path>) -> Option<&Snapshot> {
        let cwd = cwd?;
        self.cache.get(cwd).and_then(|e| e.snapshot.as_ref())
    }

    pub fn program(&self) -> Option<&Path> {
        self.bin.as_deref()
    }
}

fn fetch_brief(bin: &Path, cwd: &Path) -> Option<Snapshot> {
    let out = Command::new(bin)
        .args(["brief", "--json"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_brief_json(&out.stdout)
}

/// Resolves a Prism `path:Symbol` ref to its 1-based starting line number.
///
/// Tries `prism seek --json <raw_ref>` first (using Prism's exact `outline`
/// parser and `#N` disambiguators), then falls back to a fast in-process scan
/// of `path` so `$EDITOR` still jumps accurately without `prism` on `PATH`.
pub fn resolve_symbol_line(path: &Path, symbol: &str, raw_ref: &str, cwd: Option<&Path>) -> u32 {
    if let Some(bin) = find(std::env::var_os("PATH").as_deref(), dirs::home_dir().as_deref()) {
        let mut cmd = Command::new(bin);
        cmd.args(["seek", "--json", "--no-context", raw_ref]).stdin(Stdio::null()).stderr(Stdio::null());
        if let Some(dir) = cwd.or_else(|| path.parent()) {
            cmd.current_dir(dir);
        }
        if let Ok(out) = cmd.output()
            && out.status.success()
            && let Some(line) = parse_seek_symbol_line(&out.stdout)
        {
            return line;
        }
    }
    scan_symbol_line(path, symbol).unwrap_or(1)
}

#[derive(Deserialize)]
struct SeekEnvelope {
    #[serde(default)]
    result: Option<SeekResult>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SeekResult {
    definitions: Vec<SeekSymbol>,
    groups: Vec<SeekGroup>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SeekSymbol {
    line: u32,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SeekGroup {
    symbol: Option<SeekSymbol>,
}

fn parse_seek_symbol_line(bytes: &[u8]) -> Option<u32> {
    let env: SeekEnvelope = serde_json::from_slice(bytes).ok()?;
    let res = env.result?;
    if let Some(def) = res.definitions.first()
        && def.line > 0
    {
        return Some(def.line);
    }
    res.groups.first().and_then(|g| g.symbol.as_ref()).map(|s| s.line).filter(|&l| l > 0)
}

/// Fast zero-spawn fallback line scanner for `Type.Method`, `mod::fn`, or `Name#2`.
pub fn scan_symbol_line(path: &Path, symbol: &str) -> Option<u32> {
    let content = std::fs::read_to_string(path).ok()?;
    let (base, nth) = match symbol.rsplit_once('#') {
        Some((s, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
            (s, n.parse::<usize>().ok().filter(|&v| v > 0).unwrap_or(1))
        },
        _ => (symbol, 1),
    };
    let leaf = base.rsplit(['.', ':']).next().filter(|s| !s.is_empty()).unwrap_or(base);
    let mut seen = 0usize;
    let mut first_word_hit = None;
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if !contains_ident(trimmed, leaf) {
            continue;
        }
        let line_no = (idx + 1) as u32;
        if first_word_hit.is_none() {
            first_word_hit = Some(line_no);
        }
        if looks_like_definition(trimmed, leaf) {
            seen += 1;
            if seen == nth {
                return Some(line_no);
            }
        }
    }
    first_word_hit
}

fn contains_ident(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let nbytes = needle.as_bytes();
    if nbytes.is_empty() || bytes.len() < nbytes.len() {
        return false;
    }
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_id(bytes[abs - 1]);
        let right_idx = abs + nbytes.len();
        let right_ok = right_idx == bytes.len() || !is_id(bytes[right_idx]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn looks_like_definition(trimmed: &str, leaf: &str) -> bool {
    // Strip common visibility/modifier prefixes across Go, Rust, JS/TS, Python, Java, C#.
    let prefixes = [
        "pub(crate) ",
        "pub(super) ",
        "pub ",
        "async ",
        "unsafe ",
        "extern ",
        "export ",
        "default ",
        "static ",
        "const ",
        "final ",
        "abstract ",
        "private ",
        "protected ",
        "public ",
    ];
    let mut rest = trimmed;
    loop {
        let mut stripped = false;
        for p in prefixes {
            if let Some(after) = rest.strip_prefix(p) {
                rest = after.trim_start();
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }
    let kw = [
        "func ",
        "fn ",
        "type ",
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "impl<",
        "def ",
        "class ",
        "function ",
        "interface ",
        "let ",
        "var ",
        "const ",
        "mod ",
    ];
    kw.iter().any(|k| rest.starts_with(k)) && contains_ident(rest, leaf)
}

/// Which Prism suite tool an OSC 133 command block ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrismTool {
    Prism,
    Crux,
    Recap,
    Glint,
    Seek,
    Lens,
    Peek,
    Splice,
    Pack,
    Doc,
    Pr,
    Probe,
    Trace,
}

impl PrismTool {
    pub fn label(self) -> &'static str {
        match self {
            PrismTool::Prism => "prism",
            PrismTool::Crux => "crux",
            PrismTool::Recap => "recap",
            PrismTool::Glint => "glint",
            PrismTool::Seek => "seek",
            PrismTool::Lens => "lens",
            PrismTool::Peek => "peek",
            PrismTool::Splice => "splice",
            PrismTool::Pack => "pack",
            PrismTool::Doc => "doc",
            PrismTool::Pr => "pr",
            PrismTool::Probe => "probe",
            PrismTool::Trace => "trace",
        }
    }
}

/// Classifies an OSC 133 command string if it invoked a Prism suite tool.
pub fn classify_command(text: &str) -> Option<PrismTool> {
    let mut words = text.split_whitespace();
    // Skip leading env assignments (`FOO=1 crux go test ./...`) and `command`/`time`.
    let mut first = loop {
        let w = words.next()?;
        if w == "command" || w == "env" || w == "time" {
            continue;
        }
        if w.contains('=') && !w.starts_with('-') && !w.contains('/') {
            continue;
        }
        break w;
    };
    if let Some((_, tail)) = first.rsplit_once('/') {
        first = tail;
    }
    match first {
        "crux" => Some(PrismTool::Crux),
        "recap" => Some(PrismTool::Recap),
        "glint" => Some(PrismTool::Glint),
        "seek" => Some(PrismTool::Seek),
        "lens" => Some(PrismTool::Lens),
        "peek" => Some(PrismTool::Peek),
        "splice" => Some(PrismTool::Splice),
        "pack" => Some(PrismTool::Pack),
        "prism" => match words.next() {
            Some("crux") => Some(PrismTool::Crux),
            Some("recap") => Some(PrismTool::Recap),
            Some("glint") => Some(PrismTool::Glint),
            Some("seek") => Some(PrismTool::Seek),
            Some("lens") => Some(PrismTool::Lens),
            Some("peek") => Some(PrismTool::Peek),
            Some("splice") => Some(PrismTool::Splice),
            Some("pack") => Some(PrismTool::Pack),
            Some("doc") => Some(PrismTool::Doc),
            Some("pr") | Some("forge") => Some(PrismTool::Pr),
            Some("probe") => Some(PrismTool::Probe),
            Some("trace") => Some(PrismTool::Trace),
            _ => Some(PrismTool::Prism),
        },
        _ => None,
    }
}

/// Structured summary extracted from an OSC 133 Prism command block's output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSummary {
    pub tool: PrismTool,
    pub headline: Option<String>,
    pub details: Vec<String>,
    pub next_cmd: Option<String>,
}

/// Parses key lines from a Prism tool's terminal output for rich command block tooltips & actions.
pub fn summarize_block(tool: PrismTool, output: &str, image_count: usize) -> BlockSummary {
    let mut headline: Option<String> = None;
    let mut details: Vec<String> = Vec::new();
    let mut next_cmd: Option<String> = None;

    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("next:") {
            if next_cmd.is_none() {
                // `next: <cmd>   <why>` -> extract command before the 2+ space column separator.
                let rest = rest.trim();
                let cmd = rest.split("  ").next().unwrap_or(rest).trim();
                if !cmd.is_empty() {
                    next_cmd = Some(cmd.to_string());
                }
            }
            continue;
        }
        match tool {
            PrismTool::Crux => {
                if headline.is_none() && (line.starts_with('✓') || line.starts_with('✗')) {
                    headline = Some(truncate_chars(line, 68));
                } else if (line.starts_with("tests:") || line.starts_with("in ")) && details.len() < 3 {
                    details.push(truncate_chars(line, 64));
                }
            },
            PrismTool::Recap => {
                if headline.is_none() {
                    headline = Some(truncate_chars(line, 68));
                } else if (line.starts_with('+')
                    || line.starts_with('-')
                    || line.starts_with('~')
                    || line.starts_with('[')
                    || line.contains("changed"))
                    && details.len() < 3
                {
                    details.push(truncate_chars(line, 64));
                }
            },
            PrismTool::Glint => {
                if headline.is_none() {
                    headline = Some(truncate_chars(line, 68));
                } else if (line.starts_with("changed:") || line.starts_with("commands:") || line.contains("files,"))
                    && details.len() < 2
                {
                    details.push(truncate_chars(line, 64));
                }
            },
            PrismTool::Lens => {
                if headline.is_none() {
                    headline = Some(truncate_chars(line, 68));
                } else if (line.contains("diff")
                    || line.contains("LUFS")
                    || line.contains("px")
                    || line.contains("changed")
                    || line.contains("warning"))
                    && details.len() < 3
                {
                    details.push(truncate_chars(line, 64));
                }
            },
            PrismTool::Seek
            | PrismTool::Peek
            | PrismTool::Splice
            | PrismTool::Pack
            | PrismTool::Doc
            | PrismTool::Pr
            | PrismTool::Probe
            | PrismTool::Trace
            | PrismTool::Prism => {
                if headline.is_none() {
                    headline = Some(truncate_chars(line, 68));
                } else if details.len() < 2 {
                    details.push(truncate_chars(line, 64));
                }
            },
        }
    }

    if image_count > 0 && matches!(tool, PrismTool::Glint | PrismTool::Lens) {
        let noun = if image_count == 1 { "inline image" } else { "inline images" };
        details.push(format!("{image_count} {noun}"));
    }

    BlockSummary { tool, headline, details, next_cmd }
}

fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prism_brief_json_envelope() {
        let json = r#"{
          "schema": "prism/1",
          "tool": "prism",
          "version": "1.0.0",
          "repo": {
            "root": "/home/u/Projekte/Prism",
            "git": true,
            "branch": "main",
            "head": "6c3d866deadbeef"
          },
          "result": {
            "root": "/home/u/Projekte/Prism",
            "stack": "Go · go 1.26",
            "uncommitted": ["cmd/prism/brief.go"],
            "symbols": [
              {"ref": "cmd/prism/brief.go:runBrief", "kind": "func", "mark": "changed", "line": 44, "end": 120}
            ],
            "last_run": {
              "command": "go test ./...",
              "exit": 1,
              "by": "crux",
              "age": "12s",
              "failing": ["cmd/prism/main_test.go:TestDispatch"]
            }
          },
          "next": [
            {"cmd": "seek cmd/prism/main_test.go:TestDispatch", "why": "inspect failing test"}
          ]
        }"#
        .as_bytes();
        let snap = parse_brief_json(json).expect("valid snapshot");
        assert_eq!(snap.repo_name, "Prism");
        assert_eq!(snap.branch, "main");
        assert_eq!(snap.head_short, "6c3d866");
        assert_eq!(snap.changed_symbols.len(), 1);
        assert!(snap.last_run_failed());
        assert_eq!(snap.pill_label(), "main 1Δ ✗");
        assert_eq!(snap.primary_next_cmd(), Some("seek cmd/prism/main_test.go:TestDispatch"));
        let tips = snap.tooltip_lines(Some("cpu 1.2 of 16 cores"));
        assert!(tips.iter().any(|l| l.contains("Prism · main")));
        assert!(tips.iter().any(|l| l.contains("cmd/prism/brief.go:runBrief")));
        assert!(tips.iter().any(|l| l.contains("FAILED (exit 1)")));
        assert!(tips.iter().any(|l| l.contains("pulse: cpu 1.2 of 16 cores")));
    }

    #[test]
    fn non_git_brief_is_ignored() {
        let json = br#"{"schema":"prism/1","repo":{"root":"/tmp","git":false},"result":{}}"#;
        assert_eq!(parse_brief_json(json), None);
    }

    #[test]
    fn classifies_prism_suite_commands() {
        assert_eq!(classify_command("crux cargo test"), Some(PrismTool::Crux));
        assert_eq!(classify_command("FOO=1 /home/u/go/bin/recap main..HEAD"), Some(PrismTool::Recap));
        assert_eq!(classify_command("prism seek src/main.rs:main"), Some(PrismTool::Seek));
        assert_eq!(classify_command("prism"), Some(PrismTool::Prism));
        assert_eq!(classify_command("glint -A ."), Some(PrismTool::Glint));
        assert_eq!(classify_command("lens diff a.png b.png"), Some(PrismTool::Lens));
        assert_eq!(classify_command("prism doc net/http Request"), Some(PrismTool::Doc));
        assert_eq!(classify_command("prism pr 42"), Some(PrismTool::Pr));
        assert_eq!(classify_command("prism forge 42"), Some(PrismTool::Pr));
        assert_eq!(classify_command("prism probe ports"), Some(PrismTool::Probe));
        assert_eq!(classify_command("prism trace compare 'a' 'b'"), Some(PrismTool::Trace));
        assert_eq!(classify_command("cargo test"), None);
    }

    #[test]
    fn summarizes_crux_and_recap_blocks() {
        let crux_out = "\
context: 2 changed symbols
✗ failed  go test ./...  (exit 1, 1.2s)
tests: 1 failed, 4/5 packages ok
  TestFoo  foo_test.go:18
    in foo_test.go:TestFoo [changed]
next: crux go test -run '^TestFoo$' ./...   reruns the 1 failed test
";
        let s = summarize_block(PrismTool::Crux, crux_out, 0);
        assert_eq!(s.headline.as_deref(), Some("✗ failed  go test ./...  (exit 1, 1.2s)"));
        assert!(s.details.iter().any(|d| d.starts_with("tests:")));
        assert!(s.details.iter().any(|d| d.starts_with("in foo_test.go:TestFoo")));
        assert_eq!(s.next_cmd.as_deref(), Some("crux go test -run '^TestFoo$' ./..."));

        let glint_out = "/repo — git main\nchanged: [M] src/main.rs\n";
        let g = summarize_block(PrismTool::Glint, glint_out, 3);
        assert!(g.details.iter().any(|d| d == "3 inline images"));
    }

    #[test]
    fn scans_symbol_definition_line_and_disambiguator() {
        let dir = std::env::temp_dir().join(format!("lumen-prism-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.rs");
        std::fs::write(
            &file,
            "// comment about foo\nstruct Foo {}\nimpl Foo {\n    pub fn bar(&self) {}\n}\nfn bar() {}\n",
        )
        .unwrap();
        assert_eq!(scan_symbol_line(&file, "Foo"), Some(2));
        assert_eq!(scan_symbol_line(&file, "Foo.bar"), Some(4));
        assert_eq!(scan_symbol_line(&file, "bar#2"), Some(6));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_real_prism_seek_json_definition_line() {
        let json = br#"{
          "schema": "prism/1",
          "tool": "seek",
          "result": {
            "pattern": "runBrief",
            "target": "cmd/prism/brief.go:runBrief",
            "definitions": [
              {"ref": "cmd/prism/brief.go:runBrief", "path": "cmd/prism/brief.go", "name": "runBrief", "kind": "func", "line": 44, "end": 276}
            ],
            "groups": []
          }
        }"#;
        assert_eq!(parse_seek_symbol_line(json), Some(44));
    }
}
