//! One terminal pane: keyboard, mouse, selection, clipboard, links, command marks,
//! cursor blink timer, smooth glide, zoom, and scrollback search.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

use crate::actions::Action;
use crate::commands;
use crate::config::Config;
use crate::element::{DrawParams, Geometry, Motion, PaneBuildOut, PaneCache, build_pane};
use crate::fonts::FontSystem;
use crate::keys::{self, Press};
use crate::links::{self, Target};
use crate::mouse;
use crate::pulse;
use crate::render::{GpuQuad, Renderer};
use crate::slash::{self, Slash};
use crate::terminal::{CommandEvent, Started, Terminal, TerminalEvent};
use crate::ui_types::{Bounds, CursorStyle, Keystroke, Modifiers, MouseButton, Pixels, Point};
use crate::vt::{Flags, Line, Match, Scroll, SelectionType, Side, Term, TermMode};

static NEXT_PANE_ID: AtomicU64 = AtomicU64::new(1);

const MAX_MATCHES: usize = 5000;
const AWAKE: Duration = Duration::from_millis(300);

/// Actions requested from the enclosing [`crate::workspace::Workspace`] / event loop.
pub enum ViewEvent {
    Closed,
    Title,
    Output,
    Bell,
    Command(CommandEvent),
    Notice(String),
    Edit {
        path: PathBuf,
        line: u32,
        column: Option<u32>,
    },
    /// Open a Prism `path:Symbol` reference at its resolved definition line in the editor.
    EditSymbol {
        path: PathBuf,
        symbol: String,
        raw_ref: String,
    },
    Notify(commands::Note),
    Slash(Slash),
    CopyClipboard(String),
    CopyPrimary(String),
    RequestPasteClipboard,
    RequestPastePrimary,
    /// Copy file URI (`glint-copy:`) to system clipboard.
    CopyFile(PathBuf),
    /// Insert command text into prompt (`lumen-prompt:`).
    PromptInsert(String),
    Osc52Load(u8),
}

/// Active scrollback search state.
pub struct Search {
    pub query: String,
    pub matches: Vec<Match>,
    pub current: Option<usize>,
    pub generation: u64,
    dirty_at: Option<Instant>,
}

/// Link currently hovered by the mouse pointer.
#[derive(Clone, PartialEq)]
pub struct Hover {
    pub target: Target,
    pub segments: Vec<(usize, usize, usize)>,
}

struct Found {
    name: String,
    folder: Option<PathBuf>,
    path: Option<PathBuf>,
    at: Instant,
}

pub struct TerminalView {
    pub id: u64,
    pub terminal: Terminal,
    pub cache: PaneCache,
    pub geometry: Option<Geometry>,
    pub zoom: f32,
    selecting: bool,
    reported_cell: Option<(usize, usize)>,
    scroll_rest: f32,
    last_input: Instant,
    blink_on: bool,
    blink_at: Instant,
    next_blink: Option<Instant>,
    motion: Motion,
    pub composing: Option<String>,
    slash_at: Option<Instant>,
    mouse: Option<Point<Pixels>>,
    hover_checked: Instant,
    modifiers: Modifiers,
    pub hover: Option<Hover>,
    awake: Instant,
    armed: bool,
    found: Option<Found>,
    pub hovered_mark: Option<u32>,
    keys_down: Vec<String>,
    pub search: Option<Search>,
    search_gen_seq: u64,
    term_events_scratch: Vec<TerminalEvent>,
}

impl TerminalView {
    pub fn new(started: Started, config: &Config) -> Self {
        let now = Instant::now();
        let next_blink = config.cursor.blink.then(|| now + Duration::from_millis(config.cursor.blink_interval));
        Self {
            id: NEXT_PANE_ID.fetch_add(1, Ordering::Relaxed),
            terminal: started.into_terminal(),
            cache: PaneCache::default(),
            geometry: None,
            zoom: 1.0,
            selecting: false,
            reported_cell: None,
            scroll_rest: 0.0,
            last_input: now,
            blink_on: true,
            blink_at: now,
            next_blink,
            motion: Motion::default(),
            composing: None,
            slash_at: None,
            mouse: None,
            hover_checked: now,
            modifiers: Modifiers::default(),
            hover: None,
            awake: now,
            armed: false,
            found: None,
            hovered_mark: None,
            keys_down: Vec::new(),
            search: None,
            search_gen_seq: 1,
            term_events_scratch: Vec::new(),
        }
    }

    pub fn focused(&mut self, config: &Config) {
        let now = Instant::now();
        self.awake = now;
        self.blink_on = true;
        self.blink_at = now;
        self.arm_blink(config, true, now);
        if self.terminal.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.terminal.write(&b"\x1b[I"[..]);
        }
    }

    pub fn blurred(&mut self) {
        self.next_blink = None;
        self.selecting = false;
        self.armed = false;
        if self.terminal.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.terminal.write(&b"\x1b[O"[..]);
        }
    }

    pub fn configure(&mut self, config: &Config, is_focused: bool) {
        self.terminal.configure(config);
        self.arm_blink(config, is_focused, Instant::now());
    }

    fn arm_blink(&mut self, config: &Config, is_focused: bool, now: Instant) {
        let wants = is_focused && config.cursor.blink && self.terminal.mode().contains(TermMode::CURSOR_BLINKING);
        self.next_blink = wants.then(|| now + Duration::from_millis(config.cursor.blink_interval));
    }

    /// Nearest timer deadline for cursor blink toggle or deferred search refresh.
    pub fn next_deadline(&self, is_focused: bool, config: &Config) -> Option<Instant> {
        let blink = if is_focused && config.cursor.blink && self.terminal.mode().contains(TermMode::CURSOR_BLINKING) {
            self.next_blink
        } else {
            None
        };
        let search = self.search.as_ref().and_then(|s| s.dirty_at);
        match (blink, search) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Advances blink toggle and debounced search refresh. Returns `true` if a redraw is needed.
    pub fn tick(&mut self, now: Instant, is_focused: bool, config: &Config) -> bool {
        let mut dirty = false;
        if is_focused && config.cursor.blink && self.terminal.mode().contains(TermMode::CURSOR_BLINKING) {
            if let Some(at) = self.next_blink
                && now >= at
            {
                let interval = Duration::from_millis(config.cursor.blink_interval);
                if now.saturating_duration_since(self.last_input) >= interval {
                    self.blink_on = !self.blink_on;
                    self.blink_at = now;
                    dirty = true;
                } else {
                    self.blink_on = true;
                }
                self.next_blink = Some(now + interval);
            }
        } else {
            self.next_blink = None;
        }
        if let Some(ref mut s) = self.search
            && let Some(at) = s.dirty_at
            && now >= at
        {
            s.dirty_at = None;
            self.refresh_search();
            dirty = true;
        }
        dirty
    }

    /// Drains PTY events and converts them into [`ViewEvent`]s. Returns `true` if redraw is needed.
    pub fn drain_pty(&mut self, config: &Config, is_focused: bool, out: &mut Vec<ViewEvent>) -> bool {
        self.term_events_scratch.clear();
        self.terminal.drain_events(&mut self.term_events_scratch);
        if self.term_events_scratch.is_empty() {
            return false;
        }
        let mut redraw = false;
        let mut events = std::mem::take(&mut self.term_events_scratch);
        for ev in events.drain(..) {
            match ev {
                TerminalEvent::Wakeup => {
                    redraw = true;
                    out.push(ViewEvent::Output);
                    if let Some(ref mut s) = self.search
                        && !s.query.is_empty()
                        && s.dirty_at.is_none()
                    {
                        s.dirty_at = Some(Instant::now() + Duration::from_millis(200));
                    }
                    // Throttled link hover re-check when pointer sits on this pane.
                    let now = Instant::now();
                    if self.mouse.is_some() && now.duration_since(self.hover_checked) >= Duration::from_millis(120) {
                        self.hover_checked = now;
                        self.update_hover();
                    }
                    self.arm_blink_if_needed(config, is_focused, now);
                },
                TerminalEvent::Title => {
                    redraw = true;
                    out.push(ViewEvent::Title);
                },
                TerminalEvent::Bell => out.push(ViewEvent::Bell),
                TerminalEvent::Command(c) => {
                    redraw = true;
                    out.push(ViewEvent::Command(c));
                },
                TerminalEvent::Notify(note) => out.push(ViewEvent::Notify(note)),
                TerminalEvent::ClipboardStore(target, text) => {
                    if target == b'p' {
                        out.push(ViewEvent::CopyPrimary(text));
                    } else {
                        out.push(ViewEvent::CopyClipboard(text));
                    }
                },
                TerminalEvent::ClipboardLoad(target) => out.push(ViewEvent::Osc52Load(target)),
                TerminalEvent::Exited => out.push(ViewEvent::Closed),
            }
        }
        self.term_events_scratch = events;
        redraw
    }

    fn arm_blink_if_needed(&mut self, config: &Config, is_focused: bool, now: Instant) {
        let wants = is_focused && config.cursor.blink && self.terminal.mode().contains(TermMode::CURSOR_BLINKING);
        if wants && self.next_blink.is_none() {
            self.next_blink = Some(now + Duration::from_millis(config.cursor.blink_interval));
        } else if !wants {
            self.next_blink = None;
        }
    }

    /// Writes typed bytes straight to the PTY without triggering a premature pre-echo redraw.
    /// Returns `true` only if an active selection cleared or scrollback snapped to bottom.
    pub fn send(&mut self, bytes: Vec<u8>, config: &Config) -> bool {
        let now = Instant::now();
        self.last_input = now;
        let was_dim = !self.blink_on;
        self.blink_on = true;
        self.blink_at = now;
        if config.cursor.blink {
            self.next_blink = Some(now + Duration::from_millis(config.cursor.blink_interval));
        }
        let changed = self.terminal.prepare_input();
        self.terminal.write(bytes);
        changed || was_dim
    }

    pub fn paste_text(&mut self, text: &str, config: &Config) -> bool {
        if text.is_empty() {
            return false;
        }
        let cleaned = text.replace("\r\n", "\r").replace('\n', "\r");
        let bytes = if self.terminal.mode().contains(TermMode::BRACKETED_PASTE) {
            let safe = cleaned.replace("\x1b[201~", "");
            format!("\x1b[200~{safe}\x1b[201~").into_bytes()
        } else {
            cleaned.into_bytes()
        };
        self.send(bytes, config)
    }

    pub fn drop_files(&mut self, paths: &[PathBuf], config: &Config) -> bool {
        let mut quoted = String::new();
        for p in paths {
            if !quoted.is_empty() {
                quoted.push(' ');
            }
            quoted.push_str(&links::shell_quote(p));
        }
        if !quoted.is_empty() {
            quoted.push(' ');
        }
        self.paste_text(&quoted, config)
    }

    pub fn handle_action(&mut self, action: &Action, config: &Config, out: &mut Vec<ViewEvent>) -> bool {
        match action {
            Action::Copy => {
                if let Some(text) = self.terminal.selection_text() {
                    out.push(ViewEvent::CopyClipboard(text));
                }
                false
            },
            Action::Paste => {
                out.push(ViewEvent::RequestPasteClipboard);
                false
            },
            Action::ScrollPageUp => {
                self.terminal.scroll(Scroll::PageUp);
                true
            },
            Action::ScrollPageDown => {
                self.terminal.scroll(Scroll::PageDown);
                true
            },
            Action::ScrollLineUp => {
                self.terminal.scroll(Scroll::Delta(1));
                true
            },
            Action::ScrollLineDown => {
                self.terminal.scroll(Scroll::Delta(-1));
                true
            },
            Action::ScrollTop => {
                self.terminal.scroll(Scroll::Top);
                true
            },
            Action::ScrollBottom => {
                self.terminal.scroll(Scroll::Bottom);
                true
            },
            Action::ZoomIn => {
                self.zoom = (self.zoom * 1.1).min(4.0);
                true
            },
            Action::ZoomOut => {
                self.zoom = (self.zoom / 1.1).max(0.4);
                true
            },
            Action::ZoomReset => {
                self.zoom = 1.0;
                true
            },
            Action::ToggleSearch => {
                if self.search.is_some() {
                    self.search = None;
                } else {
                    self.search_gen_seq += 1;
                    self.search = Some(Search {
                        query: String::new(),
                        matches: Vec::new(),
                        current: None,
                        generation: self.search_gen_seq,
                        dirty_at: None,
                    });
                }
                true
            },
            Action::PreviousCommand => self.jump_command(true),
            Action::NextCommand => self.jump_command(false),
            Action::CopyOutput => {
                self.copy_last_output(out);
                false
            },
            Action::SendText(text) => self.send(text.as_bytes().to_vec(), config),
            _ => false,
        }
    }

    /// Handles a key press; routes to the search input when search is open.
    pub fn key_down(
        &mut self,
        stroke: &Keystroke,
        text: Option<&str>,
        repeat: bool,
        config: &Config,
        out: &mut Vec<ViewEvent>,
    ) -> bool {
        if self.search.is_some() {
            return self.search_key_down(stroke, text);
        }
        crate::lag::key(stroke, repeat);

        // Check lumen slash word (`/settings`) on plain Enter at an open prompt.
        if stroke.key == "enter"
            && !stroke.modifiers.control
            && !stroke.modifiers.alt
            && !stroke.modifiers.shift
            && !stroke.modifiers.platform
            && self.terminal.has_commands()
            && !self.terminal.mode().contains(TermMode::ALT_SCREEN)
            && self.slash_at.is_none_or(|t| t.elapsed() > Duration::from_millis(400))
            && let Some(typed) = self.terminal.typing()
            && let Some(cmd) = slash::parse(&typed)
        {
            self.slash_at = Some(Instant::now());
            // Clear the prompt line in the shell so `/settings` isn't executed as a binary.
            let changed = self.send(vec![0x15], config);
            out.push(ViewEvent::Slash(cmd));
            return changed;
        }
        if stroke.key != "enter" {
            self.slash_at = None;
        }

        let mode = self.terminal.mode();
        let press = if repeat { Press::Repeat } else { Press::Down };
        let encoded = keys::encode(stroke, mode, press).or_else(|| {
            if stroke.modifiers.control || stroke.modifiers.alt || stroke.modifiers.platform {
                return None;
            }
            text.filter(|t| !t.is_empty()).map(|t| t.as_bytes().to_vec())
        });
        if let Some(bytes) = encoded {
            if mode.contains(TermMode::REPORT_EVENT_TYPES) && !self.keys_down.contains(&stroke.key) {
                self.keys_down.push(stroke.key.clone());
            }
            return self.send(bytes, config);
        }
        false
    }

    pub fn key_up(&mut self, stroke: &Keystroke, config: &Config) -> bool {
        if self.search.is_some() {
            return false;
        }
        let mode = self.terminal.mode();
        if let Some(pos) = self.keys_down.iter().position(|k| k == &stroke.key) {
            self.keys_down.remove(pos);
            if let Some(bytes) = keys::encode(stroke, mode, Press::Up) {
                return self.send(bytes, config);
            }
        }
        false
    }

    pub fn ime_commit(&mut self, text: &str, config: &Config) -> bool {
        self.composing = None;
        if let Some(ref mut s) = self.search {
            s.query.push_str(text);
            self.refresh_search();
            return true;
        }
        self.send(text.as_bytes().to_vec(), config)
    }

    pub fn set_modifiers(&mut self, modifiers: Modifiers) -> bool {
        if self.modifiers == modifiers {
            return false;
        }
        self.modifiers = modifiers;
        if self.mouse.is_some() {
            return self.update_hover();
        }
        false
    }

    pub fn mouse_down(
        &mut self,
        button: MouseButton,
        pos: Point<Pixels>,
        click_count: u8,
        modifiers: Modifiers,
        config: &Config,
        out: &mut Vec<ViewEvent>,
    ) -> bool {
        self.mouse = Some(pos);
        self.modifiers = modifiers;

        // Gutter OSC 133 command mark click: left-click copies output; Shift+click puts
        // a Prism block's `next:` command (or original command) at the shell prompt.
        if button == MouseButton::Left
            && let Some(spot) = self.cache.mark_spots.iter().find(|s| s.bounds.contains(pos)).copied()
        {
            if modifiers.shift {
                self.prompt_command_action(spot.id, out);
            } else {
                self.copy_command_output(spot.id, out);
            }
            return false;
        }

        let Some(geom) = self.geometry else { return false };
        let (col, row, right) = geom.cell_at(pos);
        let side = if right { Side::Right } else { Side::Left };
        let mode = self.terminal.mode();

        // Forward to terminal application when mouse reporting is active (unless Shift bypasses it).
        if mode.intersects(TermMode::MOUSE_MODE) && !modifiers.shift {
            if let Some(code) = mouse::button_code(button) {
                self.reported_cell = Some((col, row));
                self.terminal.write(mouse::report(code, true, col, row, modifiers, mode));
            }
            return false;
        }

        if button == MouseButton::Middle {
            out.push(ViewEvent::RequestPastePrimary);
            return false;
        }
        if button != MouseButton::Left {
            return false;
        }

        // Arm hovered link click (`Ctrl+click`, or direct click on `lumen-prompt:`/`glint-copy:` when awake).
        let direct_link = self.hover.as_ref().is_some_and(|h| matches!(h.target, Target::Prompt(_) | Target::Copy(_)));
        if (modifiers.control || direct_link) && self.hover.is_some() && self.awake.elapsed() >= AWAKE {
            self.armed = true;
            return false;
        }

        let ty = if click_count >= 3 {
            SelectionType::Lines
        } else if click_count == 2 {
            SelectionType::Semantic
        } else if modifiers.control {
            SelectionType::Block
        } else {
            SelectionType::Simple
        };
        let pt = self.terminal.grid_point(col, row);
        self.terminal.start_selection(ty, pt, side);
        self.selecting = true;
        let _ = config;
        true
    }

    pub fn mouse_move(&mut self, pos: Point<Pixels>, inside: bool, modifiers: Modifiers) -> bool {
        self.modifiers = modifiers;
        if inside {
            self.mouse = Some(pos);
        } else {
            self.mouse = None;
        }
        let Some(geom) = self.geometry else { return false };
        let (col, row, right) = geom.cell_at(pos);
        let mode = self.terminal.mode();

        if inside && mode.intersects(TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG) && !modifiers.shift {
            let want = mode.contains(TermMode::MOUSE_MOTION) || self.selecting;
            if want && self.reported_cell != Some((col, row)) {
                self.reported_cell = Some((col, row));
                let btn = if self.selecting { 0 } else { mouse::NO_BUTTON };
                self.terminal.write(mouse::report(btn + mouse::MOTION, true, col, row, modifiers, mode));
            }
            return false;
        }

        if self.selecting {
            let pt = self.terminal.grid_point(col, row);
            self.terminal.update_selection(pt, if right { Side::Right } else { Side::Left });
            return true;
        }

        let prev_mark = self.hovered_mark;
        self.hovered_mark =
            if inside { self.cache.mark_spots.iter().find(|s| s.bounds.contains(pos)).map(|s| s.id) } else { None };
        let mark_changed = self.hovered_mark != prev_mark;
        let hover_changed = self.update_hover();
        mark_changed || hover_changed
    }

    pub fn mouse_up(
        &mut self,
        button: MouseButton,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        config: &Config,
        out: &mut Vec<ViewEvent>,
    ) -> bool {
        let mode = self.terminal.mode();
        if mode.intersects(TermMode::MOUSE_MODE) && !modifiers.shift {
            if let (Some(geom), Some(code)) = (self.geometry, mouse::button_code(button)) {
                let (col, row, _) = geom.cell_at(pos);
                self.terminal.write(mouse::report(code, false, col, row, modifiers, mode));
            }
            self.selecting = false;
            return false;
        }
        if button == MouseButton::Left && self.armed {
            self.armed = false;
            if let Some(hover) = self.hover.clone() {
                self.open_target(hover.target, modifiers, out);
                return false;
            }
        }
        if button == MouseButton::Left && self.selecting {
            self.selecting = false;
            if let Some(text) = self.terminal.selection_text() {
                out.push(ViewEvent::CopyPrimary(text.clone()));
                if config.copy_on_select {
                    out.push(ViewEvent::CopyClipboard(text));
                }
            }
        }
        false
    }

    pub fn mouse_leave(&mut self) -> bool {
        self.mouse = None;
        self.hovered_mark.take().is_some() || self.hover.take().is_some()
    }

    pub fn scroll_wheel(
        &mut self,
        dy: f32,
        lines: bool,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        config: &Config,
    ) -> bool {
        let Some(geom) = self.geometry else { return false };
        let step_lines = if lines { dy } else { dy / geom.cell.height.0.max(1.0) };
        self.scroll_rest += step_lines * config.mouse.scroll_multiplier;
        let whole = self.scroll_rest.trunc() as i32;
        if whole == 0 {
            return false;
        }
        self.scroll_rest -= whole as f32;

        let mode = self.terminal.mode();
        let (col, row, _) = geom.cell_at(pos);
        if mode.intersects(TermMode::MOUSE_MODE) && !modifiers.shift {
            let btn = if whole < 0 { mouse::WHEEL_UP } else { mouse::WHEEL_DOWN };
            for _ in 0..whole.unsigned_abs() {
                self.terminal.write(mouse::report(btn, true, col, row, modifiers, mode));
            }
            return false;
        }
        if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            let key = if whole < 0 {
                if mode.contains(TermMode::APP_CURSOR) { "\x1bOA" } else { "\x1b[A" }
            } else if mode.contains(TermMode::APP_CURSOR) {
                "\x1bOB"
            } else {
                "\x1b[B"
            };
            let mut bytes = Vec::new();
            for _ in 0..whole.unsigned_abs() {
                bytes.extend_from_slice(key.as_bytes());
            }
            self.terminal.write(bytes);
            return false;
        }
        // Negative Wayland vertical axis = scroll up into history (+display_offset).
        self.terminal.scroll(Scroll::Delta(-whole));
        true
    }

    pub fn pointer_style(&self) -> CursorStyle {
        let link_active = self
            .hover
            .as_ref()
            .is_some_and(|h| self.modifiers.control || matches!(h.target, Target::Prompt(_) | Target::Copy(_)));
        if self.hovered_mark.is_some() || link_active {
            CursorStyle::PointingHand
        } else if self.terminal.mode().intersects(TermMode::MOUSE_MODE) && !self.modifiers.shift {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        }
    }

    /// Tooltip lines for a hovered OSC 133 command gutter mark or link.
    pub fn tooltip(&self, pulse_monitor: &pulse::Monitor) -> Option<Vec<String>> {
        if let Some(id) = self.hovered_mark {
            let (desc, peak, running, cmd_text) = {
                let log = self.terminal.commands.lock().unwrap();
                let cmd = log.get(id)?;
                (cmd.describe(), cmd.peak(), matches!(cmd.status(), commands::Status::Running), cmd.text.clone())
            };
            let mut lines = Vec::new();
            let mut shift_hint: Option<String> = None;
            if let Some(tool) = cmd_text.as_deref().and_then(crate::prism::classify_command) {
                let (output_text, img_count) = self.command_block_output_and_images(id);
                let summary = crate::prism::summarize_block(tool, &output_text, img_count);
                if let Some(headline) = summary.headline {
                    lines.push(format!("[{}] {headline}", tool.label()));
                } else {
                    lines.push(format!("[{}]", tool.label()));
                }
                lines.extend(summary.details);
                if let Some(next) = summary.next_cmd {
                    shift_hint = Some(format!("shift+click puts `{next}` at prompt"));
                } else if let Some(ref raw) = cmd_text {
                    let first_line = raw.lines().next().unwrap_or(raw).trim();
                    if !first_line.is_empty() {
                        shift_hint = Some("shift+click puts command at prompt".into());
                    }
                }
            }
            if let Some(desc) = desc {
                lines.push(desc);
            }
            if let Some(peak) = peak {
                lines.push(format!("peak memory {}", pulse::bytes(peak)));
            }
            if running && let Some(u) = pulse_monitor.of(self.terminal.shell_pid()) {
                lines.push(u.describe());
            }
            lines.push("click copies output".into());
            if let Some(hint) = shift_hint {
                lines.push(hint);
            }
            return Some(lines);
        }
        if let Some(ref hover) = self.hover {
            match &hover.target {
                Target::Prompt(cmd) => return Some(vec![cmd.clone(), "click puts at prompt".into()]),
                Target::Copy(p) => return Some(vec![p.display().to_string(), "click copies file".into()]),
                Target::Url(u) if self.modifiers.control => return Some(vec![u.clone()]),
                Target::Place { path, line, column: Some(c) } if self.modifiers.control => {
                    return Some(vec![format!("{}:{line}:{c}", path.display())]);
                },
                Target::Place { path, line, column: None } if self.modifiers.control => {
                    return Some(vec![format!("{}:{line}", path.display())]);
                },
                Target::Symbol { raw_ref, .. } if self.modifiers.control => {
                    return Some(vec![raw_ref.clone(), "click opens in editor · shift+click runs seek".into()]);
                },
                Target::File(path) if self.modifiers.control => return Some(vec![path.display().to_string()]),
                _ => {},
            }
        }
        None
    }

    /// Ensures the terminal grid matches `bounds_logical`, then packs dirty rows and builds draw commands.
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        &mut self,
        bounds_logical: Bounds<Pixels>,
        scale: f32,
        focused: bool,
        inactive_dim: f32,
        win_clip: bool,
        now: Instant,
        config: &Config,
        fonts: &mut FontSystem,
        renderer: &mut Renderer,
        quads: &mut Vec<GpuQuad>,
    ) -> Result<PaneBuildOut, String> {
        let metrics = fonts.metrics_for(config, self.zoom, scale);
        let desired = metrics.grid_for_area(bounds_logical.size.width.0, bounds_logical.size.height.0, config);
        if desired != self.terminal.size {
            self.terminal.resize(desired);
        }
        let link_segs: &[(usize, usize, usize)] = match self.hover.as_ref() {
            Some(h) if self.modifiers.control || matches!(h.target, Target::Prompt(_) | Target::Copy(_)) => &h.segments,
            _ => &[],
        };
        let (s_matches, s_cur, s_gen) = match self.search.as_ref() {
            Some(s) => (s.matches.as_slice(), s.current, s.generation),
            None => (&[][..], None, 0),
        };
        let params = DrawParams {
            pane_id: self.id,
            bounds_logical,
            scale,
            zoom: self.zoom,
            focused,
            cursor_on: self.blink_on,
            blink_at: self.blink_at,
            inactive_dim,
            hovered_link: link_segs,
            hovered_mark: self.hovered_mark,
            composing: self.composing.as_deref(),
            search_matches: s_matches,
            search_current: s_cur,
            search_gen: s_gen,
            now,
            win_clip,
        };
        let out =
            build_pane(&self.terminal, &mut self.cache, &mut self.motion, config, fonts, renderer, &params, quads)?;
        self.geometry = Some(out.geometry);
        Ok(out)
    }

    fn search_key_down(&mut self, stroke: &Keystroke, text: Option<&str>) -> bool {
        match stroke.key.as_str() {
            "escape" => {
                self.search = None;
                return true;
            },
            "enter" => {
                self.step_search(!stroke.modifiers.shift);
                return true;
            },
            "backspace" => {
                if let Some(ref mut s) = self.search {
                    s.query.pop();
                }
                self.refresh_search();
                return true;
            },
            "u" if stroke.modifiers.control => {
                if let Some(ref mut s) = self.search {
                    s.query.clear();
                }
                self.refresh_search();
                return true;
            },
            "f" if stroke.modifiers.control && stroke.modifiers.shift => {
                self.search = None;
                return true;
            },
            _ => {
                if !stroke.modifiers.control && !stroke.modifiers.alt && !stroke.modifiers.platform {
                    let add = if stroke.key == "space" { Some(" ") } else { text };
                    if let Some(t) = add
                        && !t.is_empty()
                    {
                        if let Some(ref mut s) = self.search {
                            s.query.push_str(t);
                        }
                        self.refresh_search();
                        return true;
                    }
                }
            },
        }
        false
    }

    fn refresh_search(&mut self) {
        let Some(query) = self.search.as_ref().map(|s| s.query.clone()) else { return };
        let matches = {
            let term = self.terminal.term.lock();
            find(&term, &query)
        };
        self.search_gen_seq += 1;
        let current = (!matches.is_empty()).then_some(matches.len() - 1);
        if let Some(ref mut s) = self.search {
            s.matches = matches;
            s.current = current;
            s.generation = self.search_gen_seq;
        }
        self.scroll_to_current_match();
    }

    pub fn step_search(&mut self, forward: bool) {
        let Some(ref mut s) = self.search else { return };
        if s.matches.is_empty() {
            s.current = None;
            return;
        }
        let n = s.matches.len();
        s.current = Some(match s.current {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None => n - 1,
        });
        self.search_gen_seq += 1;
        s.generation = self.search_gen_seq;
        self.scroll_to_current_match();
    }

    fn scroll_to_current_match(&self) {
        let Some(m) = self.search.as_ref().and_then(|s| s.matches.get(s.current?).cloned()) else { return };
        let mut term = self.terminal.term.lock();
        let line = m.start().line.0;
        let offset = term.grid().display_offset() as i32;
        let rows = term.screen_lines() as i32;
        let top = -offset;
        if line < top || line >= top + rows {
            let target = (-(line - rows / 2)).max(0) as usize;
            term.grid_mut().set_display_offset(target);
            self.terminal.bump_generation();
        }
    }

    fn jump_command(&self, up: bool) -> bool {
        let mut term = self.terminal.term.lock();
        let offset = term.grid().display_offset() as i32;
        let anchor = Line(-offset);
        let place =
            if up { commands::above(&term, anchor, |_| true) } else { commands::below(&term, anchor, |_| true) };
        let Some(place) = place else { return false };
        let target = (-place.first.0).max(0) as usize;
        term.grid_mut().set_display_offset(target);
        self.terminal.bump_generation();
        true
    }

    fn copy_last_output(&self, out: &mut Vec<ViewEvent>) {
        let text = {
            let term = self.terminal.term.lock();
            let cur = term.cursor.point.line;
            commands::above(&term, cur + 1, |id| {
                self.terminal.commands.lock().unwrap().get(id).is_some_and(|c| c.status() != commands::Status::Typed)
            })
            .and_then(|p| commands::output(&term, p).map(|lines| commands::text(&term, lines)))
        };
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            out.push(ViewEvent::CopyClipboard(text));
            out.push(ViewEvent::Notice("Copied command output".into()));
        }
    }

    fn command_block_output_and_images(&self, id: u32) -> (String, usize) {
        let term = self.terminal.term.lock();
        let top = term.topmost_line();
        let mut found = None;
        let mut l = term.bottommost_line();
        while l >= top {
            if commands::owner(&term, l) == Some(id) {
                found = commands::place_at(&term, l);
                break;
            }
            l -= 1;
        }
        let Some(lines) = found.and_then(|p| commands::output(&term, p)) else {
            return (String::new(), 0);
        };
        let text = commands::text(&term, lines);
        let mut placements = std::collections::HashSet::new();
        let mut line = lines.0;
        while line <= lines.1 {
            if let Some(row) = term.grid().get_row(line)
                && let Some(extra) = row.extra.as_ref()
            {
                for &(_, ic) in &extra.images {
                    placements.insert(ic.placement);
                }
            }
            line += 1;
        }
        (text, placements.len())
    }

    fn prompt_command_action(&self, id: u32, out: &mut Vec<ViewEvent>) {
        let cmd_text = {
            let log = self.terminal.commands.lock().unwrap();
            log.get(id).and_then(|c| c.text.clone())
        };
        let prompt_cmd = if let Some(tool) = cmd_text.as_deref().and_then(crate::prism::classify_command) {
            let (output_text, img_count) = self.command_block_output_and_images(id);
            crate::prism::summarize_block(tool, &output_text, img_count).next_cmd.or(cmd_text)
        } else {
            cmd_text
        };
        if let Some(cmd) =
            prompt_cmd.map(|s| s.lines().next().unwrap_or(&s).trim().to_string()).filter(|s| !s.is_empty())
        {
            out.push(ViewEvent::PromptInsert(cmd));
        }
    }

    fn copy_command_output(&self, id: u32, out: &mut Vec<ViewEvent>) {
        let (text, _) = self.command_block_output_and_images(id);
        if !text.is_empty() {
            out.push(ViewEvent::CopyClipboard(text));
            out.push(ViewEvent::Notice("Copied command output".into()));
        }
    }

    fn update_hover(&mut self) -> bool {
        if !self.modifiers.control {
            return self.hover.take().is_some();
        }
        let Some(pos) = self.mouse else { return self.hover.take().is_some() };
        let Some(geom) = self.geometry else { return self.hover.take().is_some() };
        if !geom.bounds.contains(pos) {
            return self.hover.take().is_some();
        }
        let (col, row, _) = geom.cell_at(pos);
        let next = self.detect_hover(col, row);
        if next != self.hover {
            self.hover = next;
            true
        } else {
            false
        }
    }

    fn detect_hover(&mut self, col: usize, row: usize) -> Option<Hover> {
        let (osc8, cells, at, folder) = {
            let term = self.terminal.term.lock();
            let offset = term.grid().display_offset() as i32;
            let line = Line(row as i32 - offset);
            let grid_row = term.grid().get_row(line)?;
            if let Some(hid) = grid_row.hyperlink_id(col)
                && let Some(link) = term.hyperlink(hid)
            {
                let mut c0 = col;
                while c0 > 0 && grid_row.hyperlink_id(c0 - 1) == Some(hid) {
                    c0 -= 1;
                }
                let mut c1 = col + 1;
                while c1 < grid_row.len() && grid_row.hyperlink_id(c1) == Some(hid) {
                    c1 += 1;
                }
                (Some((link.uri.clone(), c0, c1 - c0)), Vec::new(), 0, None)
            } else {
                let cells: Vec<(usize, char, bool)> = grid_row
                    .cells
                    .iter()
                    .enumerate()
                    .filter(|(_, cell)| {
                        !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    })
                    .map(|(c, cell)| (c, cell.ch(), cell.flags.contains(Flags::WIDE_CHAR)))
                    .collect();
                let at = cells.iter().rposition(|&(cc, ..)| cc <= col)?;
                if cells[at].1.is_whitespace() {
                    return None;
                }
                let log = self.terminal.commands.lock().unwrap();
                let folder = if log.is_empty() {
                    None
                } else {
                    commands::printed(&term, line).and_then(|p| log.get(p.id)?.cwd.clone())
                };
                (None, cells, at, folder)
            }
        };

        if let Some((uri, c0, len)) = osc8 {
            let target = links::target(&uri)?;
            return Some(Hover { target, segments: vec![(row, c0, len)] });
        }

        let chars: Vec<char> = cells.iter().map(|&(_, c, _)| c).collect();
        let cwd = folder.or_else(|| self.terminal.cwd());
        let (target, range) = links::in_text(&chars, at, |name| self.resolve_path(name, cwd.as_deref()))?;
        let start_col = cells[range.start].0;
        let end_cell = cells[range.end.saturating_sub(1)];
        let end_col = end_cell.0 + if end_cell.2 { 2 } else { 1 };
        Some(Hover { target, segments: vec![(row, start_col, end_col - start_col)] })
    }

    fn resolve_path(&mut self, name: &str, folder: Option<&Path>) -> Option<PathBuf> {
        let now = Instant::now();
        if let Some(ref cached) = self.found
            && cached.name == name
            && cached.folder.as_deref() == folder
            && now.duration_since(cached.at) < Duration::from_secs(2)
        {
            return cached.path.clone();
        }
        let resolved = links::find_file(name, folder);
        self.found = Some(Found {
            name: name.to_string(),
            folder: folder.map(Path::to_path_buf),
            path: resolved.clone(),
            at: now,
        });
        resolved
    }

    fn open_target(&self, target: Target, modifiers: Modifiers, out: &mut Vec<ViewEvent>) {
        match target {
            Target::Url(url) => {
                let _ = std::process::Command::new("xdg-open")
                    .arg(url)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            },
            Target::Place { path, line, column } => {
                out.push(ViewEvent::Edit { path, line, column });
            },
            Target::Symbol { path, symbol, raw_ref } => {
                if modifiers.shift {
                    let quoted = links::shell_quote(std::path::Path::new(&raw_ref));
                    out.push(ViewEvent::PromptInsert(format!("seek {quoted}")));
                } else {
                    out.push(ViewEvent::EditSymbol { path, symbol, raw_ref });
                }
            },
            Target::File(path) => {
                let _ = std::process::Command::new("xdg-open")
                    .arg(path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            },
            Target::Copy(path) => out.push(ViewEvent::CopyFile(path)),
            Target::Prompt(cmd) => out.push(ViewEvent::PromptInsert(cmd)),
        }
    }
}

/// Plain-text smart-case search across scrollback and visible lines (capped at [`MAX_MATCHES`]).
pub fn find(term: &Term, query: &str) -> Vec<Match> {
    term.search_plain(query, MAX_MATCHES)
}

/// Splits a command string across rows of `width` terminal columns without breaking wide characters.
#[allow(dead_code)]
pub fn in_lines(command: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for ch in command.chars() {
        let w = ch.width().unwrap_or(0);
        if w > 0 && used + w > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(ch);
        used += w;
    }
    lines.push(current);
    lines
}

/// Whether `shown` text looks like the filename of `path` (including ellipsized `ls` names).
#[allow(dead_code)]
fn names(shown: &str, path: &Path) -> bool {
    let Some(file) = path.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty()) else {
        return false;
    };
    let shown = shown.trim();
    if shown.is_empty() {
        return false;
    }
    let tail = shown.rsplit('/').next().unwrap_or(shown);
    if tail == file {
        return true;
    }
    if let Some(prefix) = tail.strip_suffix('…') {
        return prefix.chars().count() >= 3 && file.starts_with(prefix);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt::{Callbacks, Parser, TermConfig};

    struct Noop;
    impl Callbacks for Noop {}

    #[test]
    fn a_command_in_lines_as_a_terminal_cuts_them() {
        assert_eq!(in_lines("cargo test", 80), ["cargo test"]);
        assert_eq!(in_lines("cargo test --workspace", 8), ["cargo te", "st --wor", "kspace"]);
        assert_eq!(in_lines("echo 日本語のテキスト", 9), ["echo 日本", "語のテキ", "スト"]);
        let long = "x".repeat(300);
        assert_eq!(in_lines(&long, 77).concat(), long);
        assert_eq!(in_lines(&long, 77).len(), 4);
        assert_eq!(in_lines("", 8), [""]);
    }

    fn printed(text: &str) -> Term {
        let mut term = Term::new(TermConfig::default(), 6, 40);
        let mut parser = Parser::new();
        parser.advance(&mut term, text.as_bytes(), &mut Noop);
        term
    }

    fn found(term: &Term, query: &str) -> Vec<(i32, usize)> {
        find(term, query).iter().map(|m| (m.start().line.0, m.start().column.0)).collect()
    }

    #[test]
    fn the_query_is_plain_text() {
        let term = printed("a -> b <tag> a.b axb\r\n(x) [y] 1+1 50% ~/x #1 a|b x&y\r\n");
        assert_eq!(found(&term, "->"), [(0, 2)]);
        assert_eq!(found(&term, "<tag>"), [(0, 7)]);
        assert_eq!(found(&term, "<"), [(0, 7)]);
        assert_eq!(found(&term, "a.b"), [(0, 13)]);
        assert_eq!(found(&term, "(x)"), [(1, 0)]);
        assert_eq!(found(&term, "[y]"), [(1, 4)]);
        assert_eq!(found(&term, "1+1"), [(1, 8)]);
        assert_eq!(found(&term, "50%"), [(1, 12)]);
        assert_eq!(found(&term, "~/x"), [(1, 16)]);
        assert_eq!(found(&term, "#1"), [(1, 20)]);
        assert_eq!(found(&term, "a|b"), [(1, 23)]);
        assert_eq!(found(&term, "x&y"), [(1, 27)]);
        assert_eq!(found(&term, "nothing"), []);
    }

    #[test]
    fn case_counts_only_when_the_query_has_a_capital() {
        let term = printed("Error error ERROR\r\n");
        assert_eq!(found(&term, "error").len(), 3);
        assert_eq!(found(&term, "Error"), [(0, 0)]);
    }

    #[test]
    fn matches_do_not_overlap() {
        let term = printed("======\r\naaa\r\n");
        assert_eq!(found(&term, "=="), [(0, 0), (0, 2), (0, 4)]);
        assert_eq!(found(&term, "aa").len(), 1);
    }

    #[test]
    fn older_lines_are_found_too() {
        let lines: String = (0..20).map(|i| format!("line {i}\r\n")).collect();
        let term = printed(&lines);
        assert_eq!(found(&term, "line").len(), 20);
        assert_eq!(found(&term, "line 3"), [(-12, 0)]);
    }

    #[test]
    fn a_link_is_copied_only_under_its_own_name() {
        let path = Path::new("/home/u/project/report-final.pdf");
        assert!(names("report-final.pdf", path));
        assert!(names(" report-final.pdf ", path));
        assert!(names("project/report-final.pdf", path));
        assert!(names("report-fi…", path));
        assert!(!names("r…", path));
        assert!(!names("click here", path));
        assert!(!names("notes.txt", path));
        assert!(!names("", path));
        assert!(!names("anything", Path::new("/")));
    }
}
