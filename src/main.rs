//! lumen: a native Wayland + Vulkan terminal emulator.

mod actions;
mod blocks;
mod commands;
mod config;
mod editor;
mod element;
mod fonts;
mod graphics;
mod instance;
mod integration;
mod keys;
mod lag;
mod links;
mod mouse;
mod palette;
mod phone;
mod platform;
mod prism;
mod pty;
mod pulse;
mod queries;
mod render;
mod settings;
mod slash;
mod terminal;
mod ui_types;
mod update;
mod view;
mod vt;
mod workspace;

use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use polling::{Event, Events, Poller};

use crate::actions::{KeyMap, MatchResult};
use crate::config::{Config, Launch, StartupMode};
use crate::fonts::FontSystem;
use crate::keys::Press;
use crate::platform::{PlatformEvent, WaylandDisplay, WindowId, WindowSpec};
use crate::pty::WakeSignal;
use crate::render::Renderer;
use crate::terminal::Spawn;
use crate::ui_types::{GraphicalEnvironment, Keystroke};
use crate::workspace::{WindowAction, Workspace};

const KEY_WAKE: usize = 1;
const KEY_WAYLAND: usize = 2;
const KEY_INOTIFY: usize = 3;

/// Debug helper rendering client decorations even on bare displays for screenshots.
pub fn preview() -> bool {
    cfg!(debug_assertions) && std::env::var_os("LUMEN_PREVIEW").is_some()
}

const USAGE: &str = "\
USAGE
    lumen [options] [-e program [args...]]

OPTIONS
    -e, --command <program> [args...]   run this instead of the shell (takes the rest of the line)
    -d, --working-directory <dir>       start in this folder
        --new-window                    a window of its own, where a lumen runs already
        --new-process                   a lumen of its own, that starts from nothing
        --daemon                        wait without a window, so that windows open at once
        --config-path                   print where the config file is read from
    -V, --version                       print the version
    -h, --help                          print this help
";

/// `lumen --help`: exact banner expected by `packaging/install.sh`.
fn help_text(color: bool) -> String {
    let paint = |code: &str, s: &str| if color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() };
    // packaging/install.sh knows a lumen by "✦ lumen" in the program
    let mut text = format!(
        "\n  {} {}  {}\n\n",
        paint("38;5;183;1", "✦ lumen"),
        paint("38;5;59", &format!("v{}", env!("CARGO_PKG_VERSION"))),
        paint("38;5;146;3", "a terminal emulator"),
    );
    for line in
        format!("{USAGE}\n{}\n{}\n{}\n{}", settings::USAGE, update::USAGE, integration::USAGE, phone::USAGE).lines()
    {
        if line.is_empty() {
            text.push('\n');
        } else if line.starts_with(|c: char| c.is_ascii_uppercase()) {
            text.push_str(&format!("  {}\n", paint("38;5;111;1", line)));
        } else {
            text.push_str(line);
            text.push('\n');
        }
    }
    text.push('\n');
    text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    Join,
    Window,
    Process,
    Daemon,
}

struct StartedCli {
    spawn: Spawn,
    how: How,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<StartedCli, i32> {
    let mut spawn = Spawn::default();
    let mut how = How::Join;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                use std::io::IsTerminal;
                let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
                print!("{}", help_text(color));
                return Err(0);
            },
            "-V" | "-v" | "--version" => {
                println!("lumen {}", env!("CARGO_PKG_VERSION"));
                return Err(0);
            },
            "--config-path" => {
                println!("{}", Config::path().display());
                return Err(0);
            },
            "--new-window" => how = How::Window,
            "--new-process" => how = How::Process,
            "--daemon" => how = How::Daemon,
            "-d" | "--working-directory" => match args.next() {
                Some(dir) => spawn.cwd = Some(std::path::absolute(&dir).unwrap_or_else(|_| PathBuf::from(dir))),
                None => {
                    eprintln!("lumen: {arg} wants a folder\nTry 'lumen --help'.");
                    return Err(2);
                },
            },
            "-e" | "--command" => {
                let command: Vec<String> = args.by_ref().collect();
                if command.is_empty() {
                    eprintln!("lumen: {arg} wants a program\nTry 'lumen --help'.");
                    return Err(2);
                }
                spawn.command = Some(command);
            },
            other if other.starts_with('-') => {
                eprintln!("lumen: unknown flag {other} (see lumen --help)");
                return Err(2);
            },
            other => {
                eprintln!("lumen: unknown command {other} (see lumen --help)");
                return Err(2);
            },
        }
    }
    if how == How::Daemon && (spawn.cwd.is_some() || spawn.command.is_some()) {
        eprintln!("lumen: --daemon opens nothing itself: it takes no -d or -e\nTry 'lumen --help'.");
        return Err(2);
    }
    Ok(StartedCli { spawn, how })
}

/// Non-blocking Linux `inotify` watcher attached directly to the main `Poller` (zero extra thread).
struct ConfigWatch {
    fd: OwnedFd,
    dir: PathBuf,
    seen: Option<SystemTime>,
}

impl ConfigWatch {
    fn new() -> Option<Self> {
        let dir = Config::path().parent()?.to_path_buf();
        // SAFETY: creating a non-blocking CLOEXEC inotify instance.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a fresh owned fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut watch = Self { fd, dir, seen: Config::modified() };
        watch.arm();
        Some(watch)
    }

    fn arm(&mut self) {
        const MASK: u32 = libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_TO
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVED_FROM
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        let add = |target: &Path| -> i32 {
            let Ok(cpath) = std::ffi::CString::new(target.as_os_str().as_bytes()) else { return -1 };
            unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), cpath.as_ptr(), MASK) }
        };
        if add(&self.dir) < 0 {
            let mut parent = self.dir.parent();
            while let Some(cand) = parent {
                if add(cand) >= 0 {
                    break;
                }
                parent = cand.parent();
            }
        }
    }

    fn check_changed(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
        self.arm();
        let now = Config::modified();
        if now != self.seen {
            self.seen = now;
            return true;
        }
        false
    }
}

struct AppState {
    daemon: bool,
    quit: bool,
    config: Config,
    keymap: KeyMap,
    wake: WakeSignal,
    poller: Poller,
    display: Option<WaylandDisplay>,
    renderer: Option<Renderer>,
    fonts: FontSystem,
    pulse: pulse::Monitor,
    prism: prism::Monitor,
    windows: HashMap<WindowId, Workspace>,
    recent: Vec<WindowId>,
    inbox: Option<instance::Inbox>,
    config_watch: Option<ConfigWatch>,
    next_update_check: Option<Instant>,
}

impl AppState {
    fn open_display(&mut self, env: GraphicalEnvironment) -> Result<(), String> {
        if self.display.is_some() {
            return Ok(());
        }
        let disp = WaylandDisplay::connect(env)?;
        // SAFETY: removed in `drop_display()` before `WaylandDisplay` closes its fd.
        unsafe {
            let bfd = BorrowedFd::borrow_raw(disp.poll_fd());
            self.poller.add(&bfd, Event::readable(KEY_WAYLAND)).map_err(|e| format!("poller add wayland: {e}"))?;
        }
        self.display = Some(disp);
        if self.renderer.is_none() {
            self.renderer = Some(Renderer::new()?);
        }
        Ok(())
    }

    fn drop_display(&mut self) {
        if let Some(disp) = self.display.take() {
            // SAFETY: removing registered fd before dropping `disp`.
            unsafe {
                let bfd = BorrowedFd::borrow_raw(disp.poll_fd());
                let _ = self.poller.delete(bfd);
            }
        }
        self.renderer = None;
        self.pulse.pause();
        self.prism.pause();
        render::prewarm();
    }

    fn open_window(
        &mut self,
        spawn: Spawn,
        prestarted: Option<terminal::Started>,
    ) -> Result<(WindowId, u64), Unopened> {
        let disp = self.display.as_mut().ok_or_else(|| Unopened::Window("no Wayland display".into()))?;
        let renderer = self.renderer.as_mut().ok_or_else(|| Unopened::Window("no Vulkan renderer".into()))?;

        let pad = self.config.window.padding;
        let bar = if self.config.tab_bar(1) { workspace::TAB_BAR } else { 0.0 };
        let metrics = self.fonts.metrics_for(&self.config, 1.0, 1.0);
        let init_w = (self.config.window.columns as f32 * metrics.cell_width + pad.x * 2.0 + 4.0).round() as u32;
        let init_h = (self.config.window.lines as f32 * metrics.cell_height + pad.y * 2.0 + bar + 4.0).round() as u32;
        let spec = WindowSpec {
            width: init_w.max(320),
            height: init_h.max(180),
            min_width: 320,
            min_height: 180,
            title: "lumen".into(),
            app_id: "lumen".into(),
            decorations: self.config.decorations(),
            maximized: self.config.window.startup_mode == StartupMode::Maximized,
            fullscreen: self.config.window.startup_mode == StartupMode::Fullscreen,
        };
        let (wid, surf_ptr, (w_log, h_log, scale)) = disp.create_window(spec).map_err(Unopened::Window)?;
        let w_px = (w_log as f32 * scale).round().max(1.0) as u32;
        let h_px = (h_log as f32 * scale).round().max(1.0) as u32;
        let server_deco = self.config.decorations() == ui_types::WindowDecorations::Server;
        let opaque = self.config.window.opacity >= 1.0 && self.config.window.decorations != config::Decorations::Lumen;

        let target = match renderer.create_window_target(disp.raw_display_ptr(), surf_ptr, w_px, h_px, opaque) {
            Ok(t) => t,
            Err(e) => {
                disp.destroy_window(wid);
                return Err(Unopened::Window(e));
            },
        };
        disp.set_surface_scale_and_viewport(wid, w_log, h_log, scale);

        let ws = match Workspace::new(
            wid,
            target,
            w_log,
            h_log,
            scale,
            server_deco,
            spawn,
            &self.config,
            &self.fonts,
            self.wake.clone(),
            prestarted,
        ) {
            Ok(ws) => ws,
            Err(e) => {
                disp.destroy_window(wid);
                return Err(Unopened::Shell(format!("can't start the shell: {e}")));
            },
        };
        let pane_id = ws.active_pane_id().unwrap_or(0);
        let pids = ws.shell_pids();
        let needed = ws.needs_pulse(&self.config);
        let prism_cwd = ws.active_cwd();
        let prism_needed = ws.needs_prism(&self.config);
        self.windows.insert(wid, ws);
        self.note_active(wid);
        self.pulse.sync_window(wid, pids, needed);
        self.pulse.arm_after_first_frame();
        self.prism.sync_window(wid, prism_cwd, prism_needed);
        self.prism.arm_after_first_frame();
        Ok((wid, pane_id))
    }

    fn close_window(&mut self, wid: WindowId) {
        if let Some(mut ws) = self.windows.remove(&wid) {
            ws.finish_all_waiters();
            if let Some(ref mut renderer) = self.renderer {
                ws.drop_all_gpu(renderer);
                renderer.destroy_window_target(ws.target);
            }
            if let Some(ref mut disp) = self.display {
                disp.destroy_window(wid);
            }
            self.recent.retain(|&id| id != wid);
            self.pulse.forget(wid);
            self.prism.forget(wid);
        }
        if self.windows.is_empty() {
            if self.daemon {
                self.drop_display();
                self.next_update_check = Some(Instant::now() + instance::UPDATE_CHECK);
            } else {
                self.quit = true;
            }
        }
    }

    fn note_active(&mut self, wid: WindowId) {
        self.recent.retain(|&id| id != wid);
        self.recent.insert(0, wid);
    }

    fn last_window(&self) -> Option<WindowId> {
        self.recent
            .iter()
            .copied()
            .find(|id| self.windows.contains_key(id))
            .or_else(|| self.windows.keys().copied().next())
    }

    fn sync_pulse_window(&mut self, wid: WindowId) {
        if let Some(ws) = self.windows.get(&wid) {
            self.pulse.sync_window(wid, ws.shell_pids(), ws.needs_pulse(&self.config));
            let cwd = ws.active_cwd();
            if let Some(ref dir) = cwd {
                self.prism.invalidate(dir);
            }
            self.prism.sync_window(wid, cwd, ws.needs_prism(&self.config));
        }
    }

    fn reload_config(&mut self) {
        self.config = self.config.reloaded();
        self.keymap = KeyMap::from_config(&self.config);
        self.pulse.configure(&self.config);
        if let Some(ref mut disp) = self.display
            && !self.config.mouse.hide_while_typing
        {
            disp.show_cursor();
        }
        let deco = self.config.decorations();
        let wids: Vec<WindowId> = self.windows.keys().copied().collect();
        for wid in wids {
            if let Some(ref disp) = self.display {
                disp.set_decorations(wid, deco);
            }
            if let Some(ws) = self.windows.get_mut(&wid) {
                ws.configure(&self.config);
            }
            self.sync_pulse_window(wid);
        }
    }

    fn handle_ipc(&mut self) {
        let Some(requests) = self.inbox.as_ref().map(instance::Inbox::drain) else { return };
        for (mut req, mut stream) in requests {
            if self.config.launch == Launch::Process && !req.window {
                let _ = instance::send(&mut stream, &instance::refused("launch = \"process\""));
                continue;
            }
            if instance::given_up(&stream) {
                continue;
            }
            if let Some(ref disp) = self.display {
                if !instance::same_display(&disp.env, &req) {
                    let _ = instance::send(&mut stream, &instance::refused("lumen runs on another display"));
                    continue;
                }
            } else {
                let env = GraphicalEnvironment {
                    wayland_display: req.wayland_display.clone().map(Into::into),
                    x11_display: req.x11_display.clone().map(Into::into),
                    xdg_runtime_dir: req.xdg_runtime_dir.clone().map(Into::into),
                    activation_token: req.activation_token.take(),
                };
                if let Err(e) = self.open_display(env) {
                    let _ = instance::send(&mut stream, &instance::refused(format!("can't reach the display: {e}")));
                    continue;
                }
            }
            if let Some(token) = req.activation_token.take()
                && let Some(ref mut disp) = self.display
            {
                disp.give_activation_token(token);
            }
            let spawn = Spawn {
                cwd: req.cwd.take(),
                command: req.command.take(),
                env: instance::launch_env(std::mem::take(&mut req.env)),
            };
            let tab_in = if !req.window && self.config.launch == Launch::Tab { self.last_window() } else { None };
            let opened: Result<(WindowId, u64), instance::Answer> = match tab_in {
                Some(wid) => {
                    let res =
                        self.windows.get_mut(&wid).ok_or_else(|| instance::refused("window closed")).and_then(|ws| {
                            ws.open_launched(spawn, &self.config, &self.fonts)
                                .map(|pid| (wid, pid))
                                .map_err(|e| instance::failed(format!("can't start the shell: {e}")))
                        });
                    if res.is_ok() {
                        if let Some(ref mut disp) = self.display {
                            disp.activate_window(wid);
                        }
                        self.sync_pulse_window(wid);
                    }
                    res
                },
                None => match self.open_window(spawn, None) {
                    Ok(pair) => Ok(pair),
                    Err(Unopened::Window(why)) => Err(instance::refused(why)),
                    Err(Unopened::Shell(why)) => Err(instance::failed(why)),
                },
            };
            match opened {
                Ok((wid, pid)) => {
                    if instance::send(&mut stream, &instance::Answer::Opened).is_ok()
                        && req.wait
                        && let Some(ws) = self.windows.get_mut(&wid)
                    {
                        ws.attach_waiter(pid, stream);
                    }
                },
                Err(ans) => {
                    let _ = instance::send(&mut stream, &ans);
                    if self.daemon && self.windows.is_empty() {
                        self.drop_display();
                    }
                },
            }
        }
    }

    fn execute_window_actions(&mut self, wid: WindowId, actions: Vec<WindowAction>) {
        for act in actions {
            match act {
                WindowAction::CloseWindow => {
                    self.close_window(wid);
                    return;
                },
                WindowAction::NewWindow(spawn) => {
                    if let Err(e) = self.open_window(spawn, None) {
                        eprintln!("lumen: {e}");
                    }
                },
                WindowAction::Minimize => {
                    if let Some(ref disp) = self.display {
                        disp.minimize(wid);
                    }
                },
                WindowAction::ToggleMaximize => {
                    if let Some(ref disp) = self.display {
                        disp.toggle_maximize(wid);
                    }
                },
                WindowAction::StartMove => {
                    if let Some(ref disp) = self.display {
                        disp.start_move(wid);
                    }
                },
                WindowAction::StartResize(edge) => {
                    if let Some(ref disp) = self.display {
                        disp.start_resize(wid, edge);
                    }
                },
                WindowAction::SetTitle(title) => {
                    if let Some(ref disp) = self.display {
                        disp.set_title(wid, &title);
                    }
                },
                WindowAction::CopyClipboard(text) => {
                    if let Some(ref mut disp) = self.display {
                        disp.write_clipboard(text);
                    }
                },
                WindowAction::CopyPrimary(text) => {
                    if let Some(ref mut disp) = self.display {
                        disp.write_primary(text);
                    }
                },
                WindowAction::PasteClipboard => {
                    let text = self.display.as_mut().and_then(WaylandDisplay::read_clipboard);
                    if let (Some(text), Some(ws)) = (text, self.windows.get_mut(&wid))
                        && let Some(pane) = ws.active_pane_mut()
                        && pane.paste_text(&text, &self.config)
                    {
                        ws.mark_dirty();
                    }
                },
                WindowAction::PastePrimary => {
                    let text = self.display.as_mut().and_then(WaylandDisplay::read_primary);
                    if let (Some(text), Some(ws)) = (text, self.windows.get_mut(&wid))
                        && let Some(pane) = ws.active_pane_mut()
                        && pane.paste_text(&text, &self.config)
                    {
                        ws.mark_dirty();
                    }
                },
                WindowAction::Osc52Load { pane, target } => {
                    let text = self
                        .display
                        .as_mut()
                        .and_then(|d| if target == b'p' { d.read_primary() } else { d.read_clipboard() })
                        .unwrap_or_default();
                    if let Some(ws) = self.windows.get_mut(&wid)
                        && let Some(v) = ws.pane_mut(pane)
                    {
                        v.terminal.reply_clipboard(target, &text);
                    }
                },
                WindowAction::Quit => {
                    if self.daemon {
                        let all: Vec<WindowId> = self.windows.keys().copied().collect();
                        for id in all {
                            self.close_window(id);
                        }
                        return;
                    }
                    self.quit = true;
                    return;
                },
            }
        }
    }

    fn handle_platform_event(&mut self, ev: PlatformEvent) {
        let display_env = self.display.as_ref().map(|d| d.env.clone()).unwrap_or_default();
        let mods = self.display.as_ref().map(WaylandDisplay::modifiers).unwrap_or_default();
        match ev {
            PlatformEvent::Configure {
                window,
                width,
                height,
                scale,
                maximized,
                fullscreen,
                activated,
                tiling,
                server_decorations,
            } => {
                if activated {
                    self.note_active(window);
                }
                if let Some(ref disp) = self.display {
                    disp.set_surface_scale_and_viewport(window, width, height, scale);
                }
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.apply_configure(
                        width,
                        height,
                        scale,
                        maximized,
                        fullscreen,
                        activated,
                        tiling,
                        server_decorations,
                        &self.config,
                    );
                }
            },
            PlatformEvent::CloseRequested(window) => self.close_window(window),
            PlatformEvent::FrameReady { window, at } => {
                lag::signal(at, true);
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.last_signal_at = Some(at);
                    if ws.animating {
                        ws.mark_dirty();
                    }
                }
            },
            PlatformEvent::KeyDown { window, stroke, text, repeat } => {
                if self.config.mouse.hide_while_typing
                    && let Some(ref mut disp) = self.display
                {
                    disp.hide_cursor();
                }
                let Some(ctx) = self.windows.get(&window).map(Workspace::key_context) else { return };
                match self.keymap.resolve(&stroke, ctx) {
                    MatchResult::Pending => {},
                    MatchResult::Matched(action) => {
                        let Some(renderer) = self.renderer.as_mut() else { return };
                        let Some(ws) = self.windows.get_mut(&window) else { return };
                        let (ps, acts) = ws.handle_action(
                            action,
                            &self.config,
                            &self.fonts,
                            renderer,
                            &self.pulse,
                            &self.prism,
                            &display_env,
                        );
                        if ps {
                            self.sync_pulse_window(window);
                        }
                        self.execute_window_actions(window, acts);
                    },
                    MatchResult::None => {
                        let Some(ws) = self.windows.get_mut(&window) else { return };
                        let acts =
                            ws.key_down(&stroke, text.as_deref(), repeat, &self.config, &self.fonts, &display_env);
                        self.execute_window_actions(window, acts);
                    },
                }
            },
            PlatformEvent::KeyUp { window, stroke } => {
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.key_up(&stroke, &self.config);
                }
            },
            PlatformEvent::ModifiersChanged { window, modifiers } => {
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.set_modifiers(modifiers);
                }
            },
            PlatformEvent::ImePreedit { window, text } => {
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.ime_preedit(text);
                }
            },
            PlatformEvent::ImeCommit { window, text } => {
                if self.config.mouse.hide_while_typing
                    && let Some(ref mut disp) = self.display
                {
                    disp.hide_cursor();
                }
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.ime_commit(&text, &self.config);
                }
            },
            PlatformEvent::PointerMove { window, x, y } => {
                if let Some(ws) = self.windows.get_mut(&window) {
                    let style = ws.pointer_move(x, y, mods, &self.config);
                    if let Some(ref mut disp) = self.display {
                        disp.set_cursor_style(style);
                    }
                }
            },
            PlatformEvent::PointerLeave(window) => {
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.pointer_leave();
                }
            },
            PlatformEvent::PointerButton { window, button, pressed, x, y, click_count } => {
                let Some(renderer) = self.renderer.as_mut() else { return };
                let Some(ws) = self.windows.get_mut(&window) else { return };
                let (ps, acts) = ws.pointer_button(
                    button,
                    pressed,
                    x,
                    y,
                    click_count,
                    mods,
                    &self.config,
                    &self.fonts,
                    renderer,
                    &self.pulse,
                    &self.prism,
                    &display_env,
                );
                if ps {
                    self.sync_pulse_window(window);
                }
                self.execute_window_actions(window, acts);
            },
            PlatformEvent::PointerScroll { window, dy, lines, .. } => {
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.pointer_scroll(dy, lines, mods, &self.config);
                }
            },
            PlatformEvent::DropFiles { window, paths } => {
                if let Some(ws) = self.windows.get_mut(&window) {
                    ws.drop_files(&paths, &self.config);
                }
            },
        }
    }

    fn process_driven_lag_keys(&mut self) {
        let (keys, done) = lag::take_driven_keys();
        if !keys.is_empty()
            && let Some(wid) = self.last_window()
            && let Some(ws) = self.windows.get_mut(&wid)
        {
            let mut dirty = false;
            if let Some(pane) = ws.active_pane_mut() {
                for k in keys {
                    let Ok(stroke) = Keystroke::parse(&k) else { continue };
                    lag::key(&stroke, false);
                    let bytes = keys::encode(&stroke, pane.terminal.mode(), Press::Down).or_else(|| {
                        let t = if stroke.key == "space" { " " } else { stroke.key.as_str() };
                        (t.chars().count() == 1).then(|| t.as_bytes().to_vec())
                    });
                    if let Some(bytes) = bytes
                        && pane.send(bytes, &self.config)
                    {
                        dirty = true;
                    }
                }
            }
            if dirty {
                ws.mark_dirty();
            }
        }
        if done {
            lag::flush();
            self.quit = true;
        }
    }

    fn draw_dirty_windows(&mut self) {
        let (Some(disp), Some(renderer)) = (self.display.as_mut(), self.renderer.as_mut()) else { return };
        let wids: Vec<WindowId> = self.windows.keys().copied().collect();
        let now = Instant::now();
        for wid in wids {
            let Some(ws) = self.windows.get_mut(&wid) else { continue };
            if !ws.dirty {
                continue;
            }
            // Pace purely animated frames (blink fade / cursor glide) on compositor `wl_surface.frame`,
            // while letting new PTY/key/resize invalidations present immediately!
            let only_anim = ws.animating && ws.invalidations == 0;
            if only_anim && disp.has_pending_frame(wid) {
                continue;
            }

            let draw_start = Instant::now();
            let dirty_at = ws.dirty_at.take();
            let invalidations = std::mem::replace(&mut ws.invalidations, 0);
            let signal_at = ws.last_signal_at.take();
            let refresh = disp.refresh_interval(wid);

            let (opaque, geom, blur) = ws.surface_props(&self.config);
            if ws.last_opaque != Some(opaque) {
                ws.last_opaque = Some(opaque);
                disp.set_opaque(wid, opaque, ws.width_log, ws.height_log);
            }
            if ws.last_geom != Some(geom) {
                ws.last_geom = Some(geom);
                disp.set_window_geometry(wid, geom.0, geom.1, geom.2, geom.3);
            }
            if ws.last_blur != Some(blur) {
                ws.last_blur = Some(blur);
                disp.set_blur(wid, blur.0, blur.1);
            }

            let scene = match ws.build_scene(now, &self.config, &mut self.fonts, renderer, &self.pulse, &self.prism) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("lumen: scene build failed: {e}");
                    ws.dirty = false;
                    continue;
                },
            };
            let prepaint_end = Instant::now();

            // Arm a Wayland frame callback ONLY if the cursor is actively gliding or fading!
            if ws.animating {
                disp.request_frame(wid);
            }

            // Update IME cursor rectangle when available.
            if let Some(cur) = ws.active_pane().and_then(|p| p.geometry.and_then(|g| g.cursor)) {
                disp.set_ime_cursor_rect(
                    cur.origin.x.0.round() as i32,
                    cur.origin.y.0.round() as i32,
                    cur.size.width.0.round() as i32,
                    cur.size.height.0.round() as i32,
                );
            }

            match renderer.render_frame(&mut ws.target, &mut self.fonts, &scene) {
                Ok((draw_end, present_end)) => {
                    ws.dirty = false;
                    lag::frame(&lag::FrameRecord {
                        window: wid,
                        dirty_at,
                        invalidations,
                        signal_at,
                        draw_start,
                        draw_end,
                        prepaint: prepaint_end.saturating_duration_since(draw_start),
                        paint: draw_end.saturating_duration_since(prepaint_end),
                        refresh,
                        present_start: draw_end,
                        present_end,
                    });
                },
                Err(e) => {
                    eprintln!("lumen: render failed: {e}");
                    ws.dirty = false;
                },
            }

            if renderer.screenshot_wants_exit() {
                self.quit = true;
            }
        }
        disp.flush();
    }

    fn nearest_deadline(&self) -> Option<Instant> {
        let mut best = self.pulse.next_deadline();
        if let Some(d) = self.prism.next_deadline() {
            best = Some(best.map_or(d, |b| b.min(d)));
        }
        if let Some(ref disp) = self.display
            && let Some(d) = disp.next_deadline()
        {
            best = Some(best.map_or(d, |b| b.min(d)));
        }
        if let Some(d) = self.next_update_check {
            best = Some(best.map_or(d, |b| b.min(d)));
        }
        for ws in self.windows.values() {
            if let Some(d) = ws.next_deadline(&self.config) {
                best = Some(best.map_or(d, |b| b.min(d)));
            }
        }
        if let Some(d) = self.renderer.as_ref().and_then(Renderer::screenshot_deadline) {
            best = Some(best.map_or(d, |b| b.min(d)));
        }
        best
    }

    fn run(&mut self) {
        let mut poll_events = Events::new();
        let mut wl_events = Vec::new();
        while !self.quit {
            // 1) Drain initial dirty state / render right away before sleeping.
            self.draw_dirty_windows();
            if self.quit {
                break;
            }
            if let Some(ref disp) = self.display {
                disp.flush();
            }

            // Re-arm one-shot epoll interests (`polling` v3 requires modify after readiness).
            let timeout = self.nearest_deadline().map(|d| d.saturating_duration_since(Instant::now()));
            poll_events.clear();
            if let Err(e) = self.poller.wait(&mut poll_events, timeout) {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }

            let t0 = Instant::now();
            self.wake.drain();

            // Re-arm descriptors that fired.
            let mut saw_inotify = false;
            for ev in poll_events.iter() {
                match ev.key {
                    KEY_WAKE => {
                        let bfd = unsafe { BorrowedFd::borrow_raw(self.wake.raw_fd()) };
                        let _ = self.poller.modify(bfd, Event::readable(KEY_WAKE));
                    },
                    KEY_WAYLAND => {
                        if let Some(ref disp) = self.display {
                            let bfd = unsafe { BorrowedFd::borrow_raw(disp.poll_fd()) };
                            let _ = self.poller.modify(bfd, Event::readable(KEY_WAYLAND));
                        }
                    },
                    KEY_INOTIFY => {
                        saw_inotify = true;
                        if let Some(ref cw) = self.config_watch {
                            let _ = self.poller.modify(&cw.fd, Event::readable(KEY_INOTIFY));
                        }
                    },
                    _ => {},
                }
            }

            if saw_inotify && self.config_watch.as_mut().is_some_and(ConfigWatch::check_changed) {
                self.reload_config();
            }

            // Wayland input, configure, and frame callbacks.
            if let Some(ref mut disp) = self.display {
                wl_events.clear();
                if let Err(e) = disp.dispatch(&mut wl_events) {
                    eprintln!("lumen: {e}");
                    if self.daemon {
                        let all: Vec<WindowId> = self.windows.keys().copied().collect();
                        for id in all {
                            self.close_window(id);
                        }
                    } else {
                        break;
                    }
                } else {
                    for ev in wl_events.drain(..) {
                        self.handle_platform_event(ev);
                        if self.quit {
                            break;
                        }
                    }
                }
            }
            lag::poll_span(t0, Instant::now(), "src/main.rs:wayland_dispatch");

            // Scripted lag driver keys (`--features lag` + `LUMEN_LAG_DRIVE=1`).
            self.process_driven_lag_keys();
            if self.quit {
                break;
            }

            // Single-instance IPC launches.
            self.handle_ipc();

            if self.renderer.as_ref().and_then(Renderer::screenshot_deadline).is_some_and(|d| Instant::now() >= d) {
                for ws in self.windows.values_mut() {
                    ws.mark_dirty();
                }
            }

            // Drain PTY output across all open windows.
            let t_pty = Instant::now();
            let display_env = self.display.as_ref().map(|d| d.env.clone()).unwrap_or_default();
            let wids: Vec<WindowId> = self.windows.keys().copied().collect();
            for wid in wids {
                let Some(renderer) = self.renderer.as_mut() else { break };
                let Some(ws) = self.windows.get_mut(&wid) else { continue };
                let (ps, acts) = ws.drain_pty(&self.config, &self.fonts, renderer, &display_env);
                if ps {
                    self.sync_pulse_window(wid);
                }
                self.execute_window_actions(wid, acts);
                if self.quit {
                    break;
                }
            }
            lag::poll_span(t_pty, Instant::now(), "src/main.rs:drain_pty");

            // Timers: blink toggles, search debounce, notices, prewarm, in-process `/proc` pulse, daemon update check.
            let now = Instant::now();
            let t_pulse = Instant::now();
            if self.pulse.tick(now) {
                for ws in self.windows.values_mut() {
                    ws.sample_command_memory(&self.pulse);
                    if self.config.tab_bar(1) || ws.needs_pulse(&self.config) {
                        ws.mark_dirty();
                    }
                }
            }
            lag::poll_span(t_pulse, Instant::now(), "src/pulse.rs:sample");

            if self.prism.tick(now) {
                for ws in self.windows.values_mut() {
                    if ws.needs_prism(&self.config) {
                        ws.mark_dirty();
                    }
                }
            }

            for ws in self.windows.values_mut() {
                ws.tick(now, &self.config, &self.fonts);
            }

            if self.daemon && self.windows.is_empty() && self.next_update_check.is_some_and(|at| now >= at) {
                if instance::replaced() {
                    break;
                }
                self.next_update_check = Some(now + instance::UPDATE_CHECK);
            }
        }

        // Clean teardown of all open windows and Vulkan swapchains.
        let all: Vec<WindowId> = self.windows.keys().copied().collect();
        for wid in all {
            if let Some(mut ws) = self.windows.remove(&wid) {
                ws.finish_all_waiters();
                if let Some(ref mut renderer) = self.renderer {
                    ws.drop_all_gpu(renderer);
                    renderer.destroy_window_target(ws.target);
                }
                if let Some(ref mut disp) = self.display {
                    disp.destroy_window(wid);
                }
            }
        }
        if let Some(ref disp) = self.display {
            unsafe {
                let bfd = BorrowedFd::borrow_raw(disp.poll_fd());
                let _ = self.poller.delete(bfd);
            }
        }
        lag::flush();
    }
}

enum Unopened {
    Window(String),
    Shell(String),
}

impl std::fmt::Display for Unopened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unopened::Window(w) | Unopened::Shell(w) => f.write_str(w),
        }
    }
}

fn current_graphical_env() -> GraphicalEnvironment {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    GraphicalEnvironment {
        wayland_display: var("WAYLAND_DISPLAY"),
        x11_display: var("DISPLAY"),
        xdg_runtime_dir: var("XDG_RUNTIME_DIR"),
        activation_token: std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|s| !s.is_empty()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(status) = phone::run(&args)
        .or_else(|| integration::run(&args))
        .or_else(|| update::run(&args))
        .or_else(|| settings::run(&args))
    {
        std::process::exit(status);
    }
    let StartedCli { spawn, mut how } = match parse_args(args.into_iter()) {
        Ok(started) => started,
        Err(status) => std::process::exit(status),
    };
    let measuring = cfg!(feature = "lag") && std::env::var_os("LUMEN_LAG").is_some_and(|p| !p.is_empty());
    if measuring {
        how = How::Process;
    }
    if matches!(how, How::Join | How::Window)
        && let Some(status) = instance::hand_over(&spawn, how == How::Window)
    {
        std::process::exit(status);
    }

    let daemon = how == How::Daemon;
    // Start Vulkan instance/device/shader initialization on a worker thread while loading config & fonts.
    render::prewarm();

    let (config, problem) = Config::load();
    if let Some(problem) = problem {
        eprintln!("lumen: {}: {problem}\nlumen: using the defaults", Config::path().display());
    }
    let fonts = match FontSystem::new(&config, 1.0, 1.0) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("lumen: {e}");
            render::finish_prewarm();
            std::process::exit(1);
        },
    };
    let wake = match WakeSignal::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("lumen: can't create eventfd: {e}");
            render::finish_prewarm();
            std::process::exit(1);
        },
    };
    let poller = match Poller::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("lumen: can't create poller: {e}");
            render::finish_prewarm();
            std::process::exit(1);
        },
    };
    unsafe {
        let bfd = BorrowedFd::borrow_raw(wake.raw_fd());
        let _ = poller.add(&bfd, Event::readable(KEY_WAKE));
    }
    let config_watch = ConfigWatch::new();
    if let Some(ref cw) = config_watch {
        unsafe {
            let _ = poller.add(&cw.fd, Event::readable(KEY_INOTIFY));
        }
    }

    lag::start();
    let inbox = if !measuring { instance::serve(wake.clone()) } else { None };
    let keymap = KeyMap::from_config(&config);
    let pulse = pulse::Monitor::new(&config);
    let prism = prism::Monitor::new();

    let mut app = AppState {
        daemon,
        quit: false,
        config,
        keymap,
        wake: wake.clone(),
        poller,
        display: None,
        renderer: None,
        fonts,
        pulse,
        prism,
        windows: HashMap::new(),
        recent: Vec::new(),
        inbox,
        config_watch,
        next_update_check: daemon.then(|| Instant::now() + instance::UPDATE_CHECK),
    };

    if !daemon {
        // Spawn the initial shell immediately so it starts concurrently with Vulkan prewarm + Wayland connect.
        let metrics = app.fonts.metrics_for(&app.config, 1.0, 1.0);
        let init_size = terminal::TermSize {
            cols: app.config.window.columns.max(2),
            rows: app.config.window.lines.max(1),
            cell_width: metrics.cell_width,
            cell_height: metrics.cell_height,
        };
        let meta_spawn = Spawn { cwd: spawn.cwd.clone(), command: None, env: spawn.env.clone() };
        let prestarted = match terminal::Terminal::start(spawn, &app.config, init_size, wake.clone()) {
            Ok(started) => started,
            Err(e) => {
                eprintln!("lumen: can't start the shell: {e}");
                render::finish_prewarm();
                std::process::exit(1);
            },
        };
        if let Err(e) = app.open_display(current_graphical_env()) {
            drop(prestarted);
            eprintln!("lumen: {e}");
            render::finish_prewarm();
            std::process::exit(1);
        }
        if let Err(e) = app.open_window(meta_spawn, Some(prestarted)) {
            eprintln!("lumen: {e}");
            render::finish_prewarm();
            std::process::exit(1);
        }
        lag::start_driver(wake);
    }

    app.run();
    render::finish_prewarm();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn help_has_the_banner_install_sh_knows() {
        let help = help_text(false);
        assert!(help.starts_with(&format!("\n  ✦ lumen v{}  a terminal emulator\n", env!("CARGO_PKG_VERSION"))));
        assert!(help.contains("\n    -V, --version "));
        assert!(help.contains("\n  PHONES\n"));
        assert!(!help.contains('\x1b'));
        assert!(help_text(true).contains("\x1b[38;5;111;1mOPTIONS\x1b[0m"));
    }

    #[test]
    fn unknown_flags_and_commands_are_usage_errors() {
        assert!(matches!(parse_args(args(&["--bogus"])), Err(2)));
        assert!(matches!(parse_args(args(&["bogus"])), Err(2)));
        assert!(matches!(parse_args(args(&["-d"])), Err(2)));
        assert!(matches!(parse_args(args(&["--daemon", "-e", "htop"])), Err(2)));
    }

    #[test]
    fn a_launch_joins_the_running_lumen_unless_told_otherwise() {
        let how = |list: &[&str]| parse_args(args(list)).ok().map(|started| started.how);
        assert_eq!(how(&[]), Some(How::Join));
        assert_eq!(how(&["-e", "--new-window"]), Some(How::Join));
        assert_eq!(how(&["--new-window", "-d", "/tmp"]), Some(How::Window));
        assert_eq!(how(&["--new-process"]), Some(How::Process));
        assert_eq!(how(&["--daemon"]), Some(How::Daemon));
    }

    #[test]
    fn a_folder_is_made_whole_for_the_running_lumen() {
        let started = parse_args(args(&["-d", "notes"])).ok().unwrap();
        let cwd = started.spawn.cwd.unwrap();
        assert!(cwd.is_absolute());
        assert!(cwd.ends_with("notes"));
    }
}
