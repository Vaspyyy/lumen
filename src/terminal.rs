//! One running terminal: the program, its PTY, and the SIMD VT grid it writes to.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;

use crate::commands;
use crate::config::{Clipboard, Config, CursorShape};
use crate::graphics;
use crate::palette;
use crate::pty::{PtyHandle, PtyWriter, SharedState, Shell, WakeSignal, spawn_io};
use crate::vt::{
    Column, CursorShape as VteCursorShape, CursorStyle, Line, Osc52, Point as GridPoint, Scroll, Selection,
    SelectionType, Side, Term, TermConfig, TermEvent, TermMode, WindowSize,
};

/// The grid's size in cells, and a cell's size in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
    pub cell_width: f32,
    pub cell_height: f32,
}

impl alacritty_terminal::grid::Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

impl From<TermSize> for WindowSize {
    fn from(s: TermSize) -> Self {
        WindowSize {
            num_lines: s.rows as u16,
            num_cols: s.cols as u16,
            // Whole pixels are all a program can be told: the nearest ones.
            cell_width: s.cell_width.round() as u16,
            cell_height: s.cell_height.round() as u16,
        }
    }
}

#[derive(Clone, Debug)]
pub enum TerminalEvent {
    /// New visible output arrived.
    Wakeup,
    /// The title or the working directory changed.
    Title,
    Bell,
    /// A command was sent off, or one ended.
    Command(CommandEvent),
    /// A program has something to tell the user.
    Notify(commands::Note),
    /// OSC 52 clipboard write request.
    ClipboardStore(u8, String),
    /// OSC 52 clipboard read request (caller replies with `reply_clipboard`).
    ClipboardLoad(u8),
    /// The program ended.
    Exited,
}

/// What happened to a command, as far as the window cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandEvent {
    Started,
    Ended {
        /// It ended with an error of its own.
        failed: bool,
    },
}

/// How long a `/proc/<pid>/cwd` fallback lookup is cached for tab title display
/// when the shell has emitted neither an OSC title nor OSC 7.
const CWD_CACHE_TTL: Duration = Duration::from_secs(2);

pub struct Terminal {
    pub term: Arc<Mutex<Term>>,
    /// The images the program has put on screen.
    pub images: graphics::Shared,
    /// The commands the shell has told of.
    pub commands: commands::Shared,
    shared: Arc<SharedState>,
    commands_seen: (Option<u32>, (u64, u64)),
    writer: Arc<PtyWriter>,
    pub size: TermSize,
    title: Option<String>,
    /// Latest CWD announced via OSC 7 (zero `/proc` syscalls).
    osc7_cwd: Option<PathBuf>,
    /// Debounced `/proc/<pid>/cwd` cache for title display when no OSC title/OSC 7 is set.
    cached_cwd: Option<(Instant, Option<PathBuf>)>,
    shell_pid: u32,
    proc_cwd: PathBuf,
    /// The environment of the launch it was started for, if not lumen's own.
    #[allow(dead_code)]
    pub env: Option<Env>,
    pub exited: bool,
}

/// What a new terminal starts with.
#[derive(Clone, Default)]
pub struct Spawn {
    pub cwd: Option<PathBuf>,
    /// A program and its arguments, instead of the shell.
    pub command: Option<Vec<String>>,
    /// The environment of the launch it is for, in place of lumen's own.
    #[allow(dead_code)]
    pub env: Option<Env>,
}

/// An environment, sorted by name. Shared: every terminal of a window gets the same one.
pub type Env = Arc<Vec<(String, String)>>;

const SET_HERE: &[&str] =
    &["TERM", "COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "USER", "HOME", "WINDOWID", "ALACRITTY_WINDOW_ID"];

fn program(spawn: &Spawn, config: &Config, ours: impl Iterator<Item = String>) -> std::io::Result<Option<Shell>> {
    let (program, args) = match &spawn.command {
        Some(argv) if !argv.is_empty() => (Some(argv[0].clone()), argv[1..].to_vec()),
        _ => (config.shell.clone(), Vec::new()),
    };
    let Some(env) = &spawn.env else { return Ok(program.map(|program| Shell::new(program, args))) };
    let theirs = |name: &str| env.iter().find(|(key, _)| key == name).map(|(_, value)| value);
    let program = program.or_else(|| theirs("SHELL").filter(|shell| !shell.is_empty()).cloned());
    let unset: Vec<String> = ours
        .filter(|name| {
            theirs(name).is_none()
                && name != "SHELL"
                && !SET_HERE.contains(&name.as_str())
                && !config.env.contains_key(name)
        })
        .collect();
    if unset.is_empty() {
        return Ok(program.map(|program| Shell::new(program, args)));
    }
    let program = program.or_else(|| std::env::var("SHELL").ok()).unwrap_or_else(|| "/bin/sh".into());
    if program.contains('=') {
        return Ok(Some(Shell::new(program, args)));
    }
    if !runnable(&program, theirs("PATH").map(String::as_str), spawn.cwd.as_deref()) {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("there is no program {program}")));
    }
    let mut wrapped: Vec<String> = unset.into_iter().flat_map(|name| ["-u".to_string(), name]).collect();
    wrapped.push("--".into());
    wrapped.push(program);
    wrapped.extend(args);
    Ok(Some(Shell::new("/usr/bin/env".into(), wrapped)))
}

fn runnable(program: &str, path: Option<&str>, cwd: Option<&std::path::Path>) -> bool {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    let executable =
        |file: &Path| file.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    let from_cwd = |file: &Path| match cwd {
        Some(cwd) if file.is_relative() => cwd.join(file),
        _ => file.to_path_buf(),
    };
    if program.contains('/') {
        return executable(&from_cwd(Path::new(program)));
    }
    path.unwrap_or("/usr/local/bin:/usr/bin:/bin")
        .split(':')
        .map(|dir| if dir.is_empty() { "." } else { dir })
        .any(|dir| executable(&from_cwd(&Path::new(dir).join(program))))
}

/// A terminal whose program is running, ready to be wrapped into a pane (or kept as a prewarmed spare).
pub struct Started {
    term: Arc<Mutex<Term>>,
    images: graphics::Shared,
    commands: commands::Shared,
    shared: Arc<SharedState>,
    writer: Arc<PtyWriter>,
    size: TermSize,
    shell_pid: u32,
    initial_cwd: Option<PathBuf>,
    env: Option<Env>,
}

impl Started {
    pub fn into_terminal(self) -> Terminal {
        Terminal::from_started(self)
    }
}

impl Terminal {
    /// Starts the program on a new PTY (safe to invoke from a background prewarm thread).
    pub fn start(spawn: Spawn, config: &Config, size: TermSize, wake: WakeSignal) -> std::io::Result<Started> {
        let shell = program(&spawn, config, std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()))?;
        let launch_env = spawn.env.clone();
        let initial_cwd = spawn.cwd.clone();
        let mut env: HashMap<String, String> = spawn.env.iter().flat_map(|env| env.iter().cloned()).collect();
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("COLORTERM".into(), "truecolor".into());
        env.insert("TERM_PROGRAM".into(), "lumen".into());
        env.insert("TERM_PROGRAM_VERSION".into(), env!("CARGO_PKG_VERSION").into());
        env.extend(config.env.iter().map(|(name, value)| (name.clone(), value.clone())));
        let pty = PtyHandle::spawn(shell, spawn.cwd.as_deref(), &env, size.into())?;
        let shell_pid = pty.child_pid();

        let inner = Term::new(term_options(config), size.rows, size.cols);
        let shared = Arc::new(SharedState::new(inner.mode().bits(), wake));
        let term = Arc::new(Mutex::new(inner));
        let images = graphics::Shared::default();
        let commands = commands::Shared::new(commands::Log::new(shell_pid).into());
        let cell = (size.cell_width, size.cell_height);
        let writer = spawn_io(
            term.clone(),
            shared.clone(),
            palette::snapshot(&config.colors),
            size.into(),
            cell,
            pty,
            images.clone(),
            commands.clone(),
        )?;
        Ok(Started { term, images, commands, shared, writer, size, shell_pid, initial_cwd, env: launch_env })
    }

    pub fn from_started(started: Started) -> Self {
        let Started { term, images, commands, shared, writer, size, shell_pid, initial_cwd, env } = started;
        let cached_cwd = initial_cwd.map(|dir| (Instant::now(), Some(dir)));
        Self {
            term,
            images,
            commands,
            shared,
            commands_seen: (None, (0, 0)),
            writer,
            size,
            title: None,
            osc7_cwd: None,
            cached_cwd,
            shell_pid,
            proc_cwd: PathBuf::from(format!("/proc/{shell_pid}/cwd")),
            env,
            exited: false,
        }
    }

    /// Drains all pending PTY events and command notifications into `out`.
    pub fn drain_events(&mut self, out: &mut Vec<TerminalEvent>) {
        let woke = self.shared.wakeup_pending.swap(false, Ordering::AcqRel);
        let pending = {
            let mut lock = self.shared.events.lock();
            if lock.is_empty() { Vec::new() } else { std::mem::take(&mut *lock) }
        };
        let mut dirty_blink = false;
        for ev in pending {
            match ev {
                TermEvent::Title(t) => {
                    if self.title.as_deref() != Some(t.as_str()) {
                        self.title = Some(t);
                        out.push(TerminalEvent::Title);
                    }
                },
                TermEvent::ResetTitle => {
                    if self.title.take().is_some() {
                        out.push(TerminalEvent::Title);
                    }
                },
                TermEvent::Cwd(dir) => {
                    self.osc7_cwd = Some(dir);
                    if self.title.is_none() {
                        out.push(TerminalEvent::Title);
                    }
                },
                TermEvent::Bell => out.push(TerminalEvent::Bell),
                TermEvent::ClipboardStore(target, text) => out.push(TerminalEvent::ClipboardStore(target, text)),
                TermEvent::ClipboardLoad(target) => out.push(TerminalEvent::ClipboardLoad(target)),
                TermEvent::CursorBlinkingChange => dirty_blink = true,
                TermEvent::Exited => {
                    if !self.exited {
                        self.exited = true;
                        out.push(TerminalEvent::Exited);
                    }
                },
            }
        }
        if woke {
            crate::lag::woke();
            if self.shared.commands_dirty.swap(false, Ordering::AcqRel) {
                self.notice_commands(out);
            }
            out.push(TerminalEvent::Wakeup);
        } else if dirty_blink {
            self.bump_generation();
            out.push(TerminalEvent::Wakeup);
        }
    }

    fn notice_commands(&mut self, out: &mut Vec<TerminalEvent>) {
        let (running, ended, notes) = {
            let mut log = self.commands.lock().unwrap();
            let notes = log.take_notes();
            (log.running().map(|(id, _)| id), log.ended(), notes)
        };
        for note in notes {
            out.push(TerminalEvent::Notify(note));
        }
        let (was_running, had_ended) = std::mem::replace(&mut self.commands_seen, (running, ended));
        if ended.0 != had_ended.0 {
            // Invalidate fallback CWD cache when a command finishes.
            self.cached_cwd = None;
            out.push(TerminalEvent::Command(CommandEvent::Ended { failed: ended.1 != had_ended.1 }));
        }
        if running.is_some() && running != was_running {
            self.cached_cwd = None;
            out.push(TerminalEvent::Command(CommandEvent::Started));
        }
    }

    /// Sends bytes to the program immediately via direct non-blocking `write()`.
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.writer.write_now(&bytes);
        }
    }

    /// Answers an OSC 52 clipboard load request.
    pub fn reply_clipboard(&self, target: u8, text: &str) {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        let reply = format!("\x1b]52;{};{}\x1b\\", target as char, encoded);
        self.writer.write_reply(reply.as_bytes());
    }

    /// Takes on what a changed config says about the terminal itself.
    pub fn configure(&self, config: &Config) {
        self.term.lock().set_options(term_options(config));
        self.writer.set_palette(palette::snapshot(&config.colors));
        self.bump_generation();
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    #[inline]
    pub fn bump_generation(&self) {
        self.shared.generation.fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub fn has_commands(&self) -> bool {
        self.shared.has_commands.load(Ordering::Acquire)
    }

    /// Clears any active selection and snaps back to the bottom of scrollback under one lock.
    pub fn prepare_input(&self) -> bool {
        let mut term = self.term.lock();
        let had_selection = term.selection.take().is_some();
        let was_scrolled = term.grid().display_offset() > 0;
        if was_scrolled {
            term.scroll_display(Scroll::Bottom);
        }
        if had_selection || was_scrolled {
            self.bump_generation();
            true
        } else {
            false
        }
    }

    pub fn resize(&mut self, size: TermSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.writer.resize(size.into(), (size.cell_width, size.cell_height));
        commands::resize(&self.commands, &mut self.term.lock(), size);
        self.bump_generation();
    }

    #[inline]
    pub fn mode(&self) -> TermMode {
        TermMode::from_bits_truncate(self.shared.mode.load(Ordering::Acquire))
    }

    pub fn scroll(&self, scroll: Scroll) {
        self.term.lock().scroll_display(scroll);
        self.bump_generation();
    }

    /// The title the program set, or the folder the shell is in (using cached OSC 7 / TTL `/proc`).
    pub fn title(&mut self) -> String {
        if let Some(title) = self.title.as_ref().filter(|t| !t.is_empty()) {
            return title.clone();
        }
        let dir = if let Some(ref osc7) = self.osc7_cwd {
            Some(osc7.clone())
        } else {
            let now = Instant::now();
            match &self.cached_cwd {
                Some((at, cached)) if now.duration_since(*at) < CWD_CACHE_TTL => cached.clone(),
                _ => {
                    let fresh = std::fs::read_link(&self.proc_cwd).ok();
                    self.cached_cwd = Some((now, fresh.clone()));
                    fresh
                },
            }
        };
        format_dir_title(dir.as_deref())
    }

    pub fn shell_pid(&self) -> u32 {
        self.shell_pid
    }

    pub fn typing(&self) -> Option<String> {
        let term = self.term.lock();
        let log = self.commands.lock().unwrap();
        commands::typing(&log, &term)
    }

    /// Current working directory of the shell (for opening a new tab/split beside this one).
    pub fn cwd(&self) -> Option<PathBuf> {
        self.osc7_cwd.clone().or_else(|| std::fs::read_link(&self.proc_cwd).ok())
    }

    pub fn start_selection(&self, ty: SelectionType, point: GridPoint, side: Side) {
        let mut term = self.term.lock();
        term.selection = Some(Selection::new(ty, point, side));
        self.bump_generation();
    }

    pub fn update_selection(&self, point: GridPoint, side: Side) {
        let mut term = self.term.lock();
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side);
            self.bump_generation();
        }
    }

    #[allow(dead_code)]
    pub fn clear_selection(&self) {
        if self.term.lock().selection.take().is_some() {
            self.bump_generation();
        }
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term.lock().selection_to_string().filter(|s| !s.is_empty())
    }

    pub fn grid_point(&self, col: usize, row: usize) -> GridPoint {
        let term = self.term.lock();
        let offset = term.grid().display_offset() as i32;
        let col = col.min(self.size.cols.saturating_sub(1));
        let row = row.min(self.size.rows.saturating_sub(1));
        GridPoint::new(Line(row as i32 - offset), Column(col))
    }
}

fn format_dir_title(dir: Option<&std::path::Path>) -> String {
    match dir {
        Some(dir) => {
            static HOME: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
            let home = HOME.get_or_init(dirs::home_dir);
            if home.as_deref() == Some(dir) {
                "~".into()
            } else {
                dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into())
            }
        },
        None => "lumen".into(),
    }
}

fn term_options(config: &Config) -> TermConfig {
    TermConfig {
        scrolling_history: config.scrollback,
        default_cursor_style: CursorStyle {
            shape: match config.cursor.style {
                CursorShape::Block => VteCursorShape::Block,
                CursorShape::Beam => VteCursorShape::Beam,
                CursorShape::Underline => VteCursorShape::Underline,
            },
            blinking: config.cursor.blink,
        },
        kitty_keyboard: true,
        semantic_escape_chars: config.selection.word_separators.clone(),
        osc52: match config.clipboard {
            Clipboard::Copy => Osc52::OnlyCopy,
            Clipboard::Paste => Osc52::OnlyPaste,
            Clipboard::Both => Osc52::CopyPaste,
            Clipboard::Off => Osc52::Disabled,
        },
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.writer.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ours() -> impl Iterator<Item = String> {
        ["PATH", "HOME", "INVOCATION_ID", "TERM", "VIRTUAL_ENV"].into_iter().map(String::from)
    }

    fn env(vars: &[(&str, &str)]) -> Option<Env> {
        Some(Env::new(vars.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()))
    }

    #[test]
    fn lumens_own_terminals_run_as_asked() {
        let config = Config::default();
        assert_eq!(program(&Spawn::default(), &config, ours()).unwrap(), None);
        let spawn = Spawn { command: Some(vec!["htop".into(), "-d".into(), "5".into()]), ..Default::default() };
        let htop = Shell::new("htop".into(), vec!["-d".into(), "5".into()]);
        assert_eq!(program(&spawn, &config, ours()).unwrap(), Some(htop));
    }

    #[test]
    fn a_launch_gets_its_own_shell_and_nothing_of_lumens_environment() {
        let config = Config::default();
        let spawn = Spawn { env: env(&[("PATH", "/usr/bin:/bin"), ("SHELL", "/bin/sh")]), ..Default::default() };
        let unset = |names: &[&str], program: &str| {
            let mut args: Vec<String> = names.iter().flat_map(|name| ["-u".to_string(), name.to_string()]).collect();
            args.extend(["--".to_string(), program.to_string()]);
            Some(Shell::new("/usr/bin/env".into(), args))
        };
        assert_eq!(program(&spawn, &config, ours()).unwrap(), unset(&["INVOCATION_ID", "VIRTUAL_ENV"], "/bin/sh"));
        let only = ["PATH".to_string()].into_iter();
        assert_eq!(program(&spawn, &config, only).unwrap(), Some(Shell::new("/bin/sh".into(), Vec::new())));
    }

    #[test]
    fn a_launch_is_told_of_a_program_that_is_not_there() {
        let config = Config::default();
        let missing = |program: &str| Spawn {
            command: Some(vec![program.into()]),
            env: env(&[("PATH", "/usr/bin:/bin")]),
            ..Default::default()
        };
        let error = program(&missing("no-such-program-here"), &config, ours()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(program(&missing("/nowhere/sh"), &config, ours()).is_err());
        assert!(program(&missing("sh"), &config, ours()).unwrap().is_some());
    }

    #[test]
    fn a_relative_folder_on_the_path_is_one_from_the_terminals_folder() {
        use std::os::unix::fs::PermissionsExt;
        let cwd = std::env::temp_dir().join(format!("lumen-runnable-{}", std::process::id()));
        std::fs::create_dir_all(cwd.join("bin")).unwrap();
        let tool = cwd.join("bin/lumen-test-tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runnable("lumen-test-tool", Some("bin"), Some(&cwd)));
        assert!(runnable("bin/lumen-test-tool", Some(""), Some(&cwd)));
        assert!(runnable("lumen-test-tool", Some("/nowhere::"), Some(&cwd.join("bin"))));
        assert!(!runnable("lumen-test-tool", Some("bin"), Some(std::path::Path::new("/"))));
        std::fs::remove_dir_all(&cwd).unwrap();
    }
}
