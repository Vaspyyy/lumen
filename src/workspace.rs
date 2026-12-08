//! One native window: tabs, recursive H/V pane splits, client-side decorations,
//! tab bar, draggable dividers, search bar overlay, notices, tooltips, background
//! image/gradient, async `prewarm` spare shell, and desktop notifications.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;

use crate::actions::{Action, KeyContext};
use crate::commands::Note;
use crate::config::{Config, Decorations, ImageFit, TabFolder, TabPosition};
use crate::editor;
use crate::element::push_atlas_quad;
use crate::fonts::FontSystem;
use crate::graphics::RenderImage;
use crate::instance;
use crate::links;
use crate::platform::WindowId;
use crate::prism;
use crate::pty::WakeSignal;
use crate::pulse::{self, Use};
use crate::render::{FrameScene, GpuQuad, ImageDraw, Renderer, WindowTarget, quad_flag, quad_kind};
use crate::slash::Slash;
use crate::terminal::{CommandEvent, Env, Spawn, Started, TermSize, Terminal};
use crate::ui_types::{
    Axis, Bounds, CursorStyle, GraphicalEnvironment, Hsla, Keystroke, Modifiers, MouseButton, Pixels, Point,
    ResizeEdge, Tiling, black, point, px, rgba, size,
};
use crate::view::{TerminalView, ViewEvent};
use crate::vt::TermMode;

/// Logical height of the tab bar.
pub const TAB_BAR: f32 = 40.0;
/// Outer shadow / resize-handle margin for floating client-side decorations.
pub const SHADOW: f32 = 12.0;
const NOTE_GAP: Duration = Duration::from_secs(3);
const NOTE_MOST: u32 = 5;
const NOTICE_TTL: Duration = Duration::from_secs(3);

/// Request sent upward from a window to the top-level event loop.
pub enum WindowAction {
    CloseWindow,
    NewWindow(Spawn),
    Minimize,
    ToggleMaximize,
    StartMove,
    StartResize(ResizeEdge),
    SetTitle(String),
    CopyClipboard(String),
    CopyPrimary(String),
    PasteClipboard,
    PastePrimary,
    Osc52Load { pane: u64, target: u8 },
    Quit,
}

type FracRect = (f32, f32, f32, f32);

enum Node {
    Leaf(u64),
    Split { id: usize, axis: Axis, children: Vec<Node>, shares: Vec<f32> },
}

impl Node {
    fn panes(&self, out: &mut Vec<u64>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { children, .. } => children.iter().for_each(|c| c.panes(out)),
        }
    }

    fn contains(&self, target: u64) -> bool {
        match self {
            Node::Leaf(id) => *id == target,
            Node::Split { children, .. } => children.iter().any(|c| c.contains(target)),
        }
    }

    fn split(&mut self, target: u64, new: u64, axis: Axis, next_id: &mut usize) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                let old = Node::Leaf(*id);
                *next_id += 1;
                *self =
                    Node::Split { id: *next_id, axis, children: vec![old, Node::Leaf(new)], shares: vec![0.5, 0.5] };
                true
            },
            Node::Leaf(_) => false,
            Node::Split { axis: own_axis, children, shares, .. } => {
                let direct = children.iter().position(|c| matches!(c, Node::Leaf(p) if *p == target));
                if let (Some(i), true) = (direct, *own_axis == axis) {
                    let half = shares[i] * 0.5;
                    shares[i] = half;
                    shares.insert(i + 1, half);
                    children.insert(i + 1, Node::Leaf(new));
                    return true;
                }
                children.iter_mut().any(|c| c.split(target, new, axis, next_id))
            },
        }
    }

    fn remove(&mut self, target: u64) -> bool {
        let Node::Split { children, shares, .. } = self else { return false };
        if let Some(i) = children.iter().position(|c| matches!(c, Node::Leaf(p) if *p == target)) {
            children.remove(i);
            let freed = shares.remove(i);
            let rest: f32 = shares.iter().sum();
            for s in shares.iter_mut() {
                *s += freed * if rest > 0.0 { *s / rest } else { 0.0 };
            }
        } else if !children.iter_mut().any(|c| c.remove(target)) {
            return false;
        }
        if children.len() == 1 {
            *self = children.remove(0);
        }
        true
    }

    fn rects(&self, rect: FracRect, out: &mut Vec<(u64, FracRect)>) {
        match self {
            Node::Leaf(id) => out.push((*id, rect)),
            Node::Split { axis, children, shares, .. } => {
                let (x, y, w, h) = rect;
                let mut at = 0.0;
                for (child, &share) in children.iter().zip(shares) {
                    let part = match axis {
                        Axis::Horizontal => (x + w * at, y, w * share, h),
                        Axis::Vertical => (x, y + h * at, w, h * share),
                    };
                    child.rects(part, out);
                    at += share;
                }
            },
        }
    }

    fn layout_bounds(
        &self,
        area: Bounds<Pixels>,
        divider_w: f32,
        panes: &mut Vec<(u64, Bounds<Pixels>)>,
        dividers: &mut Vec<DividerHit>,
    ) {
        match self {
            Node::Leaf(id) => panes.push((*id, area)),
            Node::Split { id, axis, children, shares } => {
                let n = children.len();
                let total_div = divider_w * n.saturating_sub(1) as f32;
                let (avail, mut cursor) = match axis {
                    Axis::Horizontal => ((area.size.width.0 - total_div).max(1.0), area.origin.x.0),
                    Axis::Vertical => ((area.size.height.0 - total_div).max(1.0), area.origin.y.0),
                };
                for (i, (child, &share)) in children.iter().zip(shares).enumerate() {
                    if i > 0 {
                        let d_bounds = match axis {
                            Axis::Horizontal => {
                                Bounds::new(point(px(cursor), area.origin.y), size(px(divider_w), area.size.height))
                            },
                            Axis::Vertical => {
                                Bounds::new(point(area.origin.x, px(cursor)), size(area.size.width, px(divider_w)))
                            },
                        };
                        let grab = match axis {
                            Axis::Horizontal => Bounds::new(
                                point(px(cursor - 3.0), area.origin.y),
                                size(px(divider_w + 6.0), area.size.height),
                            ),
                            Axis::Vertical => Bounds::new(
                                point(area.origin.x, px(cursor - 3.0)),
                                size(area.size.width, px(divider_w + 6.0)),
                            ),
                        };
                        dividers.push(DividerHit {
                            split: *id,
                            index: i - 1,
                            axis: *axis,
                            split_area: area,
                            line: d_bounds,
                            grab,
                        });
                        cursor += divider_w;
                    }
                    let span = avail * share;
                    let sub = match axis {
                        Axis::Horizontal => {
                            Bounds::new(point(px(cursor), area.origin.y), size(px(span), area.size.height))
                        },
                        Axis::Vertical => {
                            Bounds::new(point(area.origin.x, px(cursor)), size(area.size.width, px(span)))
                        },
                    };
                    child.layout_bounds(sub, divider_w, panes, dividers);
                    cursor += span;
                }
            },
        }
    }

    fn shares_mut(&mut self, split: usize) -> Option<&mut Vec<f32>> {
        match self {
            Node::Leaf(_) => None,
            Node::Split { id, shares, children, .. } => {
                if *id == split {
                    return Some(shares);
                }
                children.iter_mut().find_map(|c| c.shares_mut(split))
            },
        }
    }
}

#[derive(Clone, Copy)]
struct DividerHit {
    split: usize,
    index: usize,
    axis: Axis,
    split_area: Bounds<Pixels>,
    line: Bounds<Pixels>,
    grab: Bounds<Pixels>,
}

#[derive(Clone, Copy)]
struct DividerDrag {
    split: usize,
    index: usize,
    axis: Axis,
    area: Bounds<Pixels>,
}

#[derive(Clone)]
enum HitKind {
    Resize(ResizeEdge),
    Tab(usize),
    TabClose(usize),
    NewTab,
    Machine,
    Prism,
    Minimize,
    Maximize,
    Close,
    TabBarMove,
    SearchClose,
}

#[derive(Clone)]
struct HitBox {
    bounds: Bounds<Pixels>,
    kind: HitKind,
    cursor: CursorStyle,
    tooltip: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum News {
    Bell,
    Done,
    Failed,
}

struct Tab {
    id: usize,
    root: Node,
    active: u64,
    zoomed: bool,
    news: Option<News>,
}

#[derive(Clone, Copy)]
struct Noted {
    last: Instant,
    count: u32,
}

impl Noted {
    fn allows(&self, now: Instant) -> bool {
        self.count < NOTE_MOST && now.duration_since(self.last) >= NOTE_GAP
    }
}

fn as_body(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Computes background-color alpha under a background picture of `strength` so the combined
/// composited opacity stays equal to `opacity`.
pub fn under_picture(opacity: f32, strength: f32) -> f32 {
    if strength >= 1.0 {
        return 0.0;
    }
    let picture = strength * opacity;
    if picture >= 1.0 {
        return 0.0;
    }
    (opacity - picture) / (1.0 - picture)
}

#[derive(Clone, Copy)]
struct Frame {
    client: bool,
    moves: bool,
    tiling: Tiling,
}

impl Frame {
    fn compute(config: &Config, server_deco: bool, maximized: bool, fullscreen: bool, tiling: Tiling) -> Self {
        let none = config.window.decorations == Decorations::None;
        let base = if !server_deco {
            let t = if maximized || fullscreen { Tiling::tiled() } else { tiling };
            Frame { client: true, moves: true, tiling: t }
        } else if crate::preview() {
            Frame { client: true, moves: true, tiling: Tiling::default() }
        } else {
            Frame { client: false, moves: false, tiling: Tiling::tiled() }
        };
        if none { Frame { client: false, tiling: Tiling::tiled(), ..base } } else { base }
    }

    fn floating(self) -> bool {
        self.client && !self.tiling.is_tiled()
    }

    fn margins(self) -> (f32, f32, f32, f32) {
        if !self.client {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let m = |tiled: bool| if tiled { 0.0 } else { SHADOW };
        (m(self.tiling.left), m(self.tiling.top), m(self.tiling.right), m(self.tiling.bottom))
    }
}

/// Async prewarmed spare shell waiting for the next `Ctrl+Shift+T` / split.
struct SpareSlot {
    cwd: Option<PathBuf>,
    size: TermSize,
    ready: Arc<Mutex<Option<Started>>>,
    cancelled: Arc<AtomicBool>,
}

struct CachedBgImage {
    path: PathBuf,
    modified: Option<SystemTime>,
    image: Arc<RenderImage>,
}

/// Complete state of one open native window.
pub struct Workspace {
    #[allow(dead_code)]
    pub id: WindowId,
    pub target: WindowTarget,
    pub width_log: u32,
    pub height_log: u32,
    pub scale: f32,
    pub maximized: bool,
    pub fullscreen: bool,
    pub activated: bool,
    pub tiling: Tiling,
    pub server_decorations: bool,
    pub dirty: bool,
    pub dirty_at: Option<Instant>,
    pub invalidations: u32,
    pub animating: bool,
    pub last_signal_at: Option<Instant>,
    pub last_opaque: Option<bool>,
    pub last_title: String,
    pub last_geom: Option<(i32, i32, i32, i32)>,
    pub last_blur: Option<(bool, (i32, i32, i32, i32))>,
    tabs: Vec<Tab>,
    active: usize,
    panes: HashMap<u64, TerminalView>,
    waiters: HashMap<u64, UnixStream>,
    next_tab_id: usize,
    next_split_id: usize,
    initial_cwd: Option<PathBuf>,
    env: Option<Env>,
    noted: HashMap<u64, Noted>,
    notice: Option<(String, Instant)>,
    mouse: Option<Point<Pixels>>,
    divider_drag: Option<DividerDrag>,
    tab_drag: Option<(usize, f32, bool)>,
    pane_bounds: Vec<(u64, Bounds<Pixels>)>,
    dividers: Vec<DividerHit>,
    hits: Vec<HitBox>,
    spare: Option<SpareSlot>,
    spare_at: Option<Instant>,
    bg_image: Option<CachedBgImage>,
    wake: WakeSignal,
}

impl Workspace {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: WindowId,
        target: WindowTarget,
        width_log: u32,
        height_log: u32,
        scale: f32,
        server_decorations: bool,
        spawn: Spawn,
        config: &Config,
        fonts: &FontSystem,
        wake: WakeSignal,
        prestarted: Option<Started>,
    ) -> std::io::Result<Self> {
        let initial_cwd = spawn.cwd.clone();
        let env = spawn.env.clone();
        let bar = if config.tab_bar(1) { TAB_BAR } else { 0.0 };
        let metrics = fonts.metrics_for(config, 1.0, scale);
        let term_size = metrics.grid_for_area(width_log as f32, (height_log as f32 - bar).max(40.0), config);
        let started = match prestarted {
            Some(s) => s,
            None => Terminal::start(spawn, config, term_size, wake.clone())?,
        };
        let mut view = TerminalView::new(started, config);
        view.terminal.resize(term_size);
        let pane_id = view.id;
        view.focused(config);
        let mut panes = HashMap::new();
        panes.insert(pane_id, view);
        let tab = Tab { id: 1, root: Node::Leaf(pane_id), active: pane_id, zoomed: false, news: None };
        let mut ws = Self {
            id,
            target,
            width_log,
            height_log,
            scale,
            maximized: false,
            fullscreen: false,
            activated: true,
            tiling: Tiling::default(),
            server_decorations,
            dirty: true,
            dirty_at: Some(Instant::now()),
            invalidations: 1,
            animating: false,
            last_signal_at: None,
            last_opaque: None,
            last_title: String::new(),
            last_geom: None,
            last_blur: None,
            tabs: vec![tab],
            active: 0,
            panes,
            waiters: HashMap::new(),
            next_tab_id: 2,
            next_split_id: 1,
            initial_cwd,
            env,
            noted: HashMap::new(),
            notice: None,
            mouse: None,
            divider_drag: None,
            tab_drag: None,
            pane_bounds: Vec::new(),
            dividers: Vec::new(),
            hits: Vec::new(),
            spare: None,
            spare_at: None,
            bg_image: None,
            wake,
        };
        ws.schedule_prewarm(config, Duration::from_millis(500));
        Ok(ws)
    }

    pub fn mark_dirty(&mut self) {
        if !self.dirty {
            self.dirty = true;
            self.dirty_at = Some(Instant::now());
        }
        self.invalidations = self.invalidations.saturating_add(1);
    }

    pub fn active_pane_id(&self) -> Option<u64> {
        self.tabs.get(self.active).map(|t| t.active)
    }

    pub fn active_pane_mut(&mut self) -> Option<&mut TerminalView> {
        let id = self.active_pane_id()?;
        self.panes.get_mut(&id)
    }

    pub fn active_pane(&self) -> Option<&TerminalView> {
        let id = self.active_pane_id()?;
        self.panes.get(&id)
    }

    pub fn pane_mut(&mut self, id: u64) -> Option<&mut TerminalView> {
        self.panes.get_mut(&id)
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn key_context(&self) -> KeyContext {
        let Some(p) = self.active_pane() else {
            return KeyContext::default();
        };
        if p.search.is_some() {
            return KeyContext { terminal: false, marks: false, alt_screen: false };
        }
        KeyContext {
            terminal: true,
            marks: p.terminal.has_commands(),
            alt_screen: p.terminal.mode().contains(TermMode::ALT_SCREEN),
        }
    }

    pub fn shell_pids(&self) -> Vec<u32> {
        self.panes.values().map(|p| p.terminal.shell_pid()).collect()
    }

    pub fn needs_pulse(&self, config: &Config) -> bool {
        if !config.pulse.enabled {
            return false;
        }
        if config.tab_bar(self.tabs.len()) {
            return true;
        }
        self.panes.values().any(|p| p.terminal.commands.lock().unwrap().running().is_some())
    }

    pub fn active_cwd(&self) -> Option<PathBuf> {
        self.active_pane().and_then(|p| p.terminal.cwd())
    }

    pub fn needs_prism(&self, config: &Config) -> bool {
        config.tab_bar(self.tabs.len())
    }

    pub fn sample_command_memory(&self, monitor: &pulse::Monitor) {
        for p in self.panes.values() {
            if let Some(u) = monitor.of(p.terminal.shell_pid()) {
                p.terminal.commands.lock().unwrap().sample(u.memory);
            }
        }
    }

    pub fn attach_waiter(&mut self, pane_id: u64, stream: UnixStream) {
        self.waiters.insert(pane_id, stream);
    }

    pub fn finish_all_waiters(&mut self) {
        for (_, mut stream) in self.waiters.drain() {
            let _ = instance::send(&mut stream, &instance::Answer::Ended);
        }
    }

    pub fn drop_all_gpu(&mut self, renderer: &mut Renderer) {
        for (&pid, view) in &self.panes {
            if let Ok(mut store) = view.terminal.images.lock() {
                let dropped = store.take_dropped(true);
                renderer.drop_images(&dropped);
            }
            renderer.remove_pane(pid);
        }
        if let Some(bg) = self.bg_image.take() {
            renderer.drop_images(&[bg.image]);
        }
    }

    pub fn spawn_for_new_window(&self) -> Spawn {
        Spawn { cwd: self.initial_cwd.clone(), command: None, env: self.env.clone() }
    }

    pub fn open_launched(&mut self, spawn: Spawn, config: &Config, fonts: &FontSystem) -> std::io::Result<u64> {
        let size = self.default_term_size(config, fonts);
        let started = self.take_spare_or_start(spawn, config, size)?;
        let pane_id = self.push_tab(started, config);
        self.mark_dirty();
        Ok(pane_id)
    }

    pub fn configure(&mut self, config: &Config) {
        let active_id = self.active_pane_id();
        let win_active = self.activated || crate::preview();
        for (&id, view) in &mut self.panes {
            view.configure(config, win_active && Some(id) == active_id);
        }
        if !config.prewarm {
            self.cancel_spare();
        } else {
            self.schedule_prewarm(config, Duration::from_millis(500));
        }
        self.mark_dirty();
    }

    pub fn set_notice(&mut self, msg: String) {
        self.notice = Some((msg, Instant::now() + NOTICE_TTL));
        self.mark_dirty();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_configure(
        &mut self,
        width: u32,
        height: u32,
        scale: f32,
        maximized: bool,
        fullscreen: bool,
        activated: bool,
        tiling: Tiling,
        server_decorations: bool,
        config: &Config,
    ) {
        let was_active = self.activated;
        self.width_log = width.max(1);
        self.height_log = height.max(1);
        self.scale = scale.max(0.5);
        self.maximized = maximized;
        self.fullscreen = fullscreen;
        self.activated = activated;
        self.tiling = tiling;
        self.server_decorations = server_decorations;
        if activated != was_active {
            if let Some(pane) = self.active_pane_mut() {
                if activated {
                    pane.focused(config);
                } else {
                    pane.blurred();
                }
            }
            if activated {
                self.looked_at(self.active);
            }
        }
        self.mark_dirty();
    }

    pub fn next_deadline(&self, config: &Config) -> Option<Instant> {
        let mut best = self.notice.as_ref().map(|(_, until)| *until);
        if let Some(at) = self.spare_at {
            best = Some(best.map_or(at, |b| b.min(at)));
        }
        let win_active = self.activated || crate::preview();
        let active_id = self.active_pane_id();
        for (&id, view) in &self.panes {
            if let Some(d) = view.next_deadline(win_active && Some(id) == active_id, config) {
                best = Some(best.map_or(d, |b| b.min(d)));
            }
        }
        best
    }

    pub fn tick(&mut self, now: Instant, config: &Config, fonts: &FontSystem) -> bool {
        let mut redraw = false;
        if self.notice.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.notice = None;
            redraw = true;
        }
        if self.spare_at.is_some_and(|at| now >= at) {
            self.spare_at = None;
            self.start_spare_async(config, fonts);
        }
        let win_active = self.activated || crate::preview();
        let active_id = self.active_pane_id();
        for (&id, view) in &mut self.panes {
            if view.tick(now, win_active && Some(id) == active_id, config) {
                redraw = true;
            }
        }
        if redraw {
            self.mark_dirty();
        }
        redraw
    }

    /// Drains all panes' PTY event queues and returns `(pulse_sync_needed, window_actions)`.
    pub fn drain_pty(
        &mut self,
        config: &Config,
        fonts: &FontSystem,
        renderer: &mut Renderer,
        display_env: &GraphicalEnvironment,
    ) -> (bool, Vec<WindowAction>) {
        let ids: Vec<u64> = self.panes.keys().copied().collect();
        let active_id = self.active_pane_id();
        let win_active = self.activated || crate::preview();
        let mut actions = Vec::new();
        let mut closed = Vec::new();
        let mut pulse_sync = false;
        let mut any_dirty = false;
        let mut ev_buf = Vec::new();

        for pid in ids {
            ev_buf.clear();
            let Some(view) = self.panes.get_mut(&pid) else { continue };
            if view.drain_pty(config, win_active && Some(pid) == active_id, &mut ev_buf) {
                any_dirty = true;
            }
            for ev in ev_buf.drain(..) {
                match ev {
                    ViewEvent::Closed => closed.push(pid),
                    ViewEvent::Title => {
                        any_dirty = true;
                        if Some(pid) == active_id {
                            self.refresh_window_title(&mut actions);
                        }
                    },
                    ViewEvent::Output => any_dirty = true,
                    ViewEvent::Bell => self.mark_news(pid, News::Bell),
                    ViewEvent::Command(c) => {
                        pulse_sync = true;
                        match c {
                            CommandEvent::Started => {},
                            CommandEvent::Ended { failed } => {
                                self.mark_news(pid, if failed { News::Failed } else { News::Done });
                                if config.prewarm && config.new_tab_folder == TabFolder::Current {
                                    self.schedule_prewarm(config, Duration::from_millis(500));
                                }
                            },
                        }
                    },
                    ViewEvent::Notice(msg) => self.set_notice(msg),
                    ViewEvent::Edit { path, line, column } => {
                        self.open_in_editor(&path, line, column, config, fonts);
                    },
                    ViewEvent::EditSymbol { path, symbol, raw_ref } => {
                        let cwd = self.panes.get(&pid).and_then(|p| p.terminal.cwd());
                        let line = prism::resolve_symbol_line(&path, &symbol, &raw_ref, cwd.as_deref());
                        self.open_in_editor(&path, line, None, config, fonts);
                    },
                    ViewEvent::Notify(note) => self.post_notification(pid, &note, config),
                    ViewEvent::Slash(Slash::Settings) => self.open_settings_tab(config, fonts),
                    ViewEvent::CopyClipboard(t) => actions.push(WindowAction::CopyClipboard(t)),
                    ViewEvent::CopyPrimary(t) => actions.push(WindowAction::CopyPrimary(t)),
                    ViewEvent::RequestPasteClipboard => actions.push(WindowAction::PasteClipboard),
                    ViewEvent::RequestPastePrimary => actions.push(WindowAction::PastePrimary),
                    ViewEvent::CopyFile(path) => {
                        match links::copy_files(std::slice::from_ref(&path), Some(display_env.clone())) {
                            Ok(()) => {
                                let name =
                                    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                self.set_notice(format!("Copied {name}"));
                            },
                            Err(e) => self.set_notice(e),
                        }
                    },
                    ViewEvent::PromptInsert(cmd) => {
                        if let Some(v) = self.panes.get_mut(&pid)
                            && v.send(cmd.into_bytes(), config)
                        {
                            any_dirty = true;
                        }
                    },
                    ViewEvent::Osc52Load(target) => actions.push(WindowAction::Osc52Load { pane: pid, target }),
                }
            }
        }

        for pid in closed {
            self.remove_pane(pid, config, renderer);
            pulse_sync = true;
            any_dirty = true;
        }
        if self.tabs.is_empty() {
            actions.push(WindowAction::CloseWindow);
        } else {
            self.refresh_window_title(&mut actions);
        }
        if any_dirty {
            self.mark_dirty();
        }
        (pulse_sync, actions)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_action(
        &mut self,
        action: Action,
        config: &Config,
        fonts: &FontSystem,
        renderer: &mut Renderer,
        pulse_monitor: &pulse::Monitor,
        prism_monitor: &prism::Monitor,
        display_env: &GraphicalEnvironment,
    ) -> (bool, Vec<WindowAction>) {
        let mut actions = Vec::new();
        let mut pulse_sync = false;
        match action {
            Action::NewTab => {
                let spawn = self.tab_spawn(config);
                let size = self.default_term_size(config, fonts);
                match self.take_spare_or_start(spawn, config, size) {
                    Ok(started) => {
                        self.push_tab(started, config);
                        pulse_sync = true;
                        self.schedule_prewarm(config, Duration::from_millis(500));
                    },
                    Err(e) => self.set_notice(format!("can't start the shell: {e}")),
                }
                self.mark_dirty();
            },
            Action::CloseTab => {
                self.close_tab_at(self.active, config, renderer);
                pulse_sync = true;
                if self.tabs.is_empty() {
                    actions.push(WindowAction::CloseWindow);
                }
                self.mark_dirty();
            },
            Action::NextTab => {
                if self.tabs.len() > 1 {
                    let next = (self.active + 1) % self.tabs.len();
                    self.activate_tab(next, config);
                    pulse_sync = true;
                }
            },
            Action::PreviousTab => {
                if self.tabs.len() > 1 {
                    let prev = (self.active + self.tabs.len() - 1) % self.tabs.len();
                    self.activate_tab(prev, config);
                    pulse_sync = true;
                }
            },
            Action::MoveTabLeft => {
                if self.active > 0 {
                    self.tabs.swap(self.active, self.active - 1);
                    self.active -= 1;
                    self.mark_dirty();
                }
            },
            Action::MoveTabRight => {
                if self.active + 1 < self.tabs.len() {
                    self.tabs.swap(self.active, self.active + 1);
                    self.active += 1;
                    self.mark_dirty();
                }
            },
            Action::GoToTab(n) => {
                if !self.tabs.is_empty() {
                    let idx = if n >= 9 { self.tabs.len() - 1 } else { n.saturating_sub(1).min(self.tabs.len() - 1) };
                    self.activate_tab(idx, config);
                    pulse_sync = true;
                }
            },
            Action::SplitRight => {
                self.split_active(Axis::Horizontal, config, fonts);
                pulse_sync = true;
            },
            Action::SplitDown => {
                self.split_active(Axis::Vertical, config, fonts);
                pulse_sync = true;
            },
            Action::ClosePane => {
                if let Some(pid) = self.active_pane_id() {
                    self.remove_pane(pid, config, renderer);
                    pulse_sync = true;
                    if self.tabs.is_empty() {
                        actions.push(WindowAction::CloseWindow);
                    }
                    self.mark_dirty();
                }
            },
            Action::FocusLeft => self.focus_dir(-1, 0, config),
            Action::FocusRight => self.focus_dir(1, 0, config),
            Action::FocusUp => self.focus_dir(0, -1, config),
            Action::FocusDown => self.focus_dir(0, 1, config),
            Action::ToggleZoomPane => {
                if let Some(tab) = self.tabs.get_mut(self.active) {
                    tab.zoomed = !tab.zoomed;
                    self.mark_dirty();
                }
            },
            Action::NewWindow => actions.push(WindowAction::NewWindow(self.spawn_for_new_window())),
            Action::OpenPulse => {
                if let Some(prog) = pulse_monitor.resolve_program() {
                    let spawn = Spawn {
                        cwd: self.active_pane().and_then(|p| p.terminal.cwd()),
                        command: Some(vec![prog.to_string_lossy().into_owned(), "tui".into()]),
                        env: self.env.clone(),
                    };
                    let size = self.default_term_size(config, fonts);
                    if let Ok(started) = Terminal::start(spawn, config, size, self.wake.clone()) {
                        self.push_tab(started, config);
                        pulse_sync = true;
                        self.mark_dirty();
                    }
                } else {
                    self.set_notice("pulse is not installed".into());
                }
            },
            Action::OpenPrism => {
                if prism_monitor.program().is_some() {
                    if let Some(pid) = self.active_pane_id()
                        && let Some(pane) = self.panes.get_mut(&pid)
                        && pane.send(b"prism\n".to_vec(), config)
                    {
                        self.mark_dirty();
                    }
                } else {
                    self.set_notice("prism is not installed".into());
                }
            },
            Action::Quit => actions.push(WindowAction::Quit),
            other => {
                if let Some(pid) = self.active_pane_id()
                    && let Some(pane) = self.panes.get_mut(&pid)
                {
                    let mut evs = Vec::new();
                    if pane.handle_action(&other, config, &mut evs) {
                        self.mark_dirty();
                    }
                    self.process_view_events(pid, evs, config, fonts, display_env, &mut actions);
                }
            },
        }
        self.refresh_window_title(&mut actions);
        (pulse_sync, actions)
    }

    pub fn key_down(
        &mut self,
        stroke: &Keystroke,
        text: Option<&str>,
        repeat: bool,
        config: &Config,
        fonts: &FontSystem,
        display_env: &GraphicalEnvironment,
    ) -> Vec<WindowAction> {
        let mut actions = Vec::new();
        if let Some(pid) = self.active_pane_id()
            && let Some(pane) = self.panes.get_mut(&pid)
        {
            let mut evs = Vec::new();
            if pane.key_down(stroke, text, repeat, config, &mut evs) {
                self.mark_dirty();
            }
            self.process_view_events(pid, evs, config, fonts, display_env, &mut actions);
        }
        actions
    }

    pub fn key_up(&mut self, stroke: &Keystroke, config: &Config) {
        if let Some(pane) = self.active_pane_mut()
            && pane.key_up(stroke, config)
        {
            self.mark_dirty();
        }
    }

    pub fn ime_preedit(&mut self, text: Option<String>) {
        if let Some(pane) = self.active_pane_mut()
            && pane.composing != text
        {
            pane.composing = text;
            self.mark_dirty();
        }
    }

    pub fn ime_commit(&mut self, text: &str, config: &Config) {
        if let Some(pane) = self.active_pane_mut()
            && pane.ime_commit(text, config)
        {
            self.mark_dirty();
        }
    }

    pub fn set_modifiers(&mut self, modifiers: Modifiers) {
        let mut dirty = false;
        for view in self.panes.values_mut() {
            if view.set_modifiers(modifiers) {
                dirty = true;
            }
        }
        if dirty {
            self.mark_dirty();
        }
    }

    pub fn pointer_move(&mut self, x: f32, y: f32, modifiers: Modifiers, config: &Config) -> CursorStyle {
        let pos = point(px(x), px(y));
        self.mouse = Some(pos);

        if let Some(drag) = self.divider_drag {
            self.update_divider_drag(drag, pos, config);
            return match drag.axis {
                Axis::Horizontal => CursorStyle::ResizeColumn,
                Axis::Vertical => CursorStyle::ResizeRow,
            };
        }

        if let Some((tab_id, start_x, ref mut moving)) = self.tab_drag {
            if (x - start_x).abs() > 6.0 {
                *moving = true;
            }
            if *moving {
                // Reorder if dragged across another tab pill.
                let over_tab = self.hits.iter().find_map(|h| match h.kind {
                    HitKind::Tab(other_id) if other_id != tab_id && h.bounds.contains(pos) => Some(other_id),
                    _ => None,
                });
                if let Some(target_id) = over_tab {
                    self.reorder_tab(tab_id, target_id);
                }
                return CursorStyle::ClosedHand;
            }
        }

        let prev_hover_chrome = self.hits.iter().any(|h| h.bounds.contains(pos));
        if prev_hover_chrome {
            self.mark_dirty();
        }
        for hit in &self.hits {
            if hit.bounds.contains(pos) {
                return hit.cursor;
            }
        }
        for div in &self.dividers {
            if div.grab.contains(pos) {
                return match div.axis {
                    Axis::Horizontal => CursorStyle::ResizeColumn,
                    Axis::Vertical => CursorStyle::ResizeRow,
                };
            }
        }

        let mut cursor = CursorStyle::IBeam;
        let mut dirty = false;
        let bounds_list = self.pane_bounds.clone();
        for (pid, b) in bounds_list {
            let inside = b.contains(pos);
            if let Some(view) = self.panes.get_mut(&pid) {
                if view.mouse_move(pos, inside, modifiers) {
                    dirty = true;
                }
                if inside {
                    cursor = view.pointer_style();
                }
            }
        }
        if dirty {
            self.mark_dirty();
        }
        cursor
    }

    pub fn pointer_leave(&mut self) {
        self.mouse = None;
        let mut dirty = false;
        for view in self.panes.values_mut() {
            if view.mouse_leave() {
                dirty = true;
            }
        }
        if dirty || !self.hits.is_empty() {
            self.mark_dirty();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pointer_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        x: f32,
        y: f32,
        click_count: u8,
        modifiers: Modifiers,
        config: &Config,
        fonts: &FontSystem,
        renderer: &mut Renderer,
        pulse_monitor: &pulse::Monitor,
        prism_monitor: &prism::Monitor,
        display_env: &GraphicalEnvironment,
    ) -> (bool, Vec<WindowAction>) {
        let pos = point(px(x), px(y));
        self.mouse = Some(pos);
        let mut actions = Vec::new();
        let mut pulse_sync = false;

        if !pressed {
            if button == MouseButton::Left {
                self.divider_drag = None;
                self.tab_drag = None;
            }
            if let Some(pid) = self.active_pane_id()
                && let Some(view) = self.panes.get_mut(&pid)
            {
                let mut evs = Vec::new();
                if view.mouse_up(button, pos, modifiers, config, &mut evs) {
                    self.mark_dirty();
                }
                self.process_view_events(pid, evs, config, fonts, display_env, &mut actions);
            }
            return (pulse_sync, actions);
        }

        // Check chrome hitboxes first (highest priority first).
        let hits = self.hits.clone();
        for hit in hits {
            if !hit.bounds.contains(pos) {
                continue;
            }
            match hit.kind {
                HitKind::Resize(edge) if button == MouseButton::Left => {
                    actions.push(WindowAction::StartResize(edge));
                    return (false, actions);
                },
                HitKind::TabClose(tab_id) if button == MouseButton::Left => {
                    if let Some(i) = self.tabs.iter().position(|t| t.id == tab_id) {
                        self.close_tab_at(i, config, renderer);
                        pulse_sync = true;
                        if self.tabs.is_empty() {
                            actions.push(WindowAction::CloseWindow);
                        }
                        self.mark_dirty();
                    }
                    return (pulse_sync, actions);
                },
                HitKind::Tab(tab_id) => {
                    if let Some(i) = self.tabs.iter().position(|t| t.id == tab_id) {
                        if button == MouseButton::Left {
                            self.activate_tab(i, config);
                            self.tab_drag = Some((tab_id, x, false));
                            pulse_sync = true;
                        } else if button == MouseButton::Middle {
                            self.close_tab_at(i, config, renderer);
                            pulse_sync = true;
                            if self.tabs.is_empty() {
                                actions.push(WindowAction::CloseWindow);
                            }
                            self.mark_dirty();
                        }
                    }
                    self.refresh_window_title(&mut actions);
                    return (pulse_sync, actions);
                },
                HitKind::NewTab if button == MouseButton::Left => {
                    return self.handle_action(
                        Action::NewTab,
                        config,
                        fonts,
                        renderer,
                        pulse_monitor,
                        prism_monitor,
                        display_env,
                    );
                },
                HitKind::Machine if button == MouseButton::Left => {
                    return self.handle_action(
                        Action::OpenPulse,
                        config,
                        fonts,
                        renderer,
                        pulse_monitor,
                        prism_monitor,
                        display_env,
                    );
                },
                HitKind::Prism if button == MouseButton::Left => {
                    if modifiers.shift
                        && let Some(cmd) = self
                            .active_cwd()
                            .as_deref()
                            .and_then(|cwd| prism_monitor.of(Some(cwd)))
                            .and_then(|snap| snap.primary_next_cmd())
                            .map(str::to_string)
                    {
                        if let Some(pid) = self.active_pane_id()
                            && let Some(pane) = self.panes.get_mut(&pid)
                            && pane.send(cmd.into_bytes(), config)
                        {
                            self.mark_dirty();
                        }
                        return (false, actions);
                    }
                    return self.handle_action(
                        Action::OpenPrism,
                        config,
                        fonts,
                        renderer,
                        pulse_monitor,
                        prism_monitor,
                        display_env,
                    );
                },
                HitKind::Minimize if button == MouseButton::Left => {
                    actions.push(WindowAction::Minimize);
                    return (false, actions);
                },
                HitKind::Maximize if button == MouseButton::Left => {
                    actions.push(WindowAction::ToggleMaximize);
                    return (false, actions);
                },
                HitKind::Close if button == MouseButton::Left => {
                    actions.push(WindowAction::CloseWindow);
                    return (false, actions);
                },
                HitKind::TabBarMove if button == MouseButton::Left => {
                    if click_count == 2 {
                        actions.push(WindowAction::ToggleMaximize);
                    } else {
                        actions.push(WindowAction::StartMove);
                    }
                    return (false, actions);
                },
                HitKind::SearchClose if button == MouseButton::Left => {
                    if let Some(view) = self.active_pane_mut() {
                        view.search = None;
                        self.mark_dirty();
                    }
                    return (false, actions);
                },
                _ => {},
            }
        }

        // Split divider grab.
        if button == MouseButton::Left {
            for div in &self.dividers {
                if div.grab.contains(pos) {
                    self.divider_drag =
                        Some(DividerDrag { split: div.split, index: div.index, axis: div.axis, area: div.split_area });
                    return (false, actions);
                }
            }
        }

        // Terminal pane click.
        let target_pane = self.pane_bounds.iter().find(|(_, b)| b.contains(pos)).map(|&(id, _)| id);
        if let Some(pid) = target_pane {
            self.focus_pane(pid, config);
            let mut evs = Vec::new();
            if let Some(view) = self.panes.get_mut(&pid)
                && view.mouse_down(button, pos, click_count, modifiers, config, &mut evs)
            {
                self.mark_dirty();
            }
            self.process_view_events(pid, evs, config, fonts, display_env, &mut actions);
            self.refresh_window_title(&mut actions);
        }
        (pulse_sync, actions)
    }

    pub fn pointer_scroll(&mut self, dy: f32, lines: bool, modifiers: Modifiers, config: &Config) {
        let Some(pos) = self.mouse else { return };
        let target_pane =
            self.pane_bounds.iter().find(|(_, b)| b.contains(pos)).map(|&(id, _)| id).or_else(|| self.active_pane_id());
        if let Some(pid) = target_pane
            && let Some(view) = self.panes.get_mut(&pid)
            && view.scroll_wheel(dy, lines, pos, modifiers, config)
        {
            self.mark_dirty();
        }
    }

    pub fn drop_files(&mut self, paths: &[PathBuf], config: &Config) {
        if let Some(pane) = self.active_pane_mut()
            && pane.drop_files(paths, config)
        {
            self.mark_dirty();
        }
    }

    /// Computes window geometry inset, opaque flag, and KDE blur rect for Wayland surface sync.
    #[allow(clippy::type_complexity)]
    pub fn surface_props(&self, config: &Config) -> (bool, (i32, i32, i32, i32), (bool, (i32, i32, i32, i32))) {
        let frame = Frame::compute(config, self.server_decorations, self.maximized, self.fullscreen, self.tiling);
        let (ml, mt, mr, mb) = frame.margins();
        let inner_w = (self.width_log as f32 - ml - mr).max(1.0).round() as i32;
        let inner_h = (self.height_log as f32 - mt - mb).max(1.0).round() as i32;
        let geom = (ml.round() as i32, mt.round() as i32, inner_w, inner_h);
        let opaque = config.window.opacity >= 1.0 && !frame.floating();
        let blur = config.window.opacity < 1.0 && config.window.blur;
        (opaque, geom, (blur, geom))
    }

    /// Builds the complete GPU [`FrameScene`] for this window (zero SSBO writes on pure blink/glide!).
    pub fn build_scene(
        &mut self,
        now: Instant,
        config: &Config,
        fonts: &mut FontSystem,
        renderer: &mut Renderer,
        pulse_monitor: &pulse::Monitor,
        prism_monitor: &prism::Monitor,
    ) -> Result<FrameScene, String> {
        let scale = self.scale.max(0.5);
        let w_log = self.width_log as f32;
        let h_log = self.height_log as f32;
        let w_px = (w_log * scale).round().max(1.0) as u32;
        let h_px = (h_log * scale).round().max(1.0) as u32;
        let full_clip = [0.0, 0.0, w_px as f32, h_px as f32];

        let frame = Frame::compute(config, self.server_decorations, self.maximized, self.fullscreen, self.tiling);
        let (ml, mt, mr, mb) = frame.margins();
        let inner_x = ml;
        let inner_y = mt;
        let inner_w = (w_log - ml - mr).max(1.0);
        let inner_h = (h_log - mt - mb).max(1.0);
        let win_rect_px = [
            (inner_x * scale).round(),
            (inner_y * scale).round(),
            ((inner_x + inner_w) * scale).round(),
            ((inner_y + inner_h) * scale).round(),
        ];
        let win_box_px =
            [win_rect_px[0], win_rect_px[1], win_rect_px[2] - win_rect_px[0], win_rect_px[3] - win_rect_px[1]];
        let corner_r_px = if frame.floating() { (config.window.corner_radius * scale).round() } else { 0.0 };
        let opaque = config.window.opacity >= 1.0 && !frame.floating();
        let wflag = if corner_r_px > 0.0 { quad_flag::WIN_CLIP } else { 0 };

        let mut quads = Vec::with_capacity(256);
        self.hits.clear();
        self.pane_bounds.clear();
        self.dividers.clear();

        // Populate CSD resize edge hitboxes first (highest hit priority).
        if frame.client {
            let t = frame.tiling;
            let thin = SHADOW;
            let corner = SHADOW * 2.0;
            let mut push_edge = |x: f32, y: f32, w: f32, h: f32, edge: ResizeEdge, cursor: CursorStyle| {
                self.hits.push(HitBox {
                    bounds: Bounds::new(point(px(x), px(y)), size(px(w.max(0.0)), px(h.max(0.0)))),
                    kind: HitKind::Resize(edge),
                    cursor,
                    tooltip: None,
                });
            };
            if !t.top && !t.left {
                push_edge(0.0, 0.0, corner, corner, ResizeEdge::TopLeft, CursorStyle::ResizeUpLeftDownRight);
            }
            if !t.top && !t.right {
                push_edge(
                    w_log - corner,
                    0.0,
                    corner,
                    corner,
                    ResizeEdge::TopRight,
                    CursorStyle::ResizeUpRightDownLeft,
                );
            }
            if !t.bottom && !t.left {
                push_edge(
                    0.0,
                    h_log - corner,
                    corner,
                    corner,
                    ResizeEdge::BottomLeft,
                    CursorStyle::ResizeUpRightDownLeft,
                );
            }
            if !t.bottom && !t.right {
                push_edge(
                    w_log - corner,
                    h_log - corner,
                    corner,
                    corner,
                    ResizeEdge::BottomRight,
                    CursorStyle::ResizeUpLeftDownRight,
                );
            }
            if !t.top {
                push_edge(corner, 0.0, w_log - corner * 2.0, thin, ResizeEdge::Top, CursorStyle::ResizeUp);
            }
            if !t.bottom {
                push_edge(
                    corner,
                    h_log - thin,
                    w_log - corner * 2.0,
                    thin,
                    ResizeEdge::Bottom,
                    CursorStyle::ResizeDown,
                );
            }
            if !t.left {
                push_edge(0.0, corner, thin, h_log - corner * 2.0, ResizeEdge::Left, CursorStyle::ResizeLeft);
            }
            if !t.right {
                push_edge(
                    w_log - thin,
                    corner,
                    thin,
                    h_log - corner * 2.0,
                    ResizeEdge::Right,
                    CursorStyle::ResizeRight,
                );
            }
        }

        // Optional window background image.
        let bg_image = self.resolve_bg_image(config, win_box_px, corner_r_px > 0.0);

        // 1) Window background quads: CSD shadow (with cutout so transparent windows never darken!) + fill/gradient.
        let bg_start = quads.len() as u32;
        let ui = config.ui();
        if frame.floating() && config.window.shadow {
            quads.push(GpuQuad {
                rect: [win_box_px[0], win_box_px[1] + (2.0 * scale).round(), win_box_px[2], win_box_px[3]],
                clip: full_clip,
                color: ui.shadow.pack_u32(),
                kind: quad_kind::SHADOW,
                flags: quad_flag::SHADOW_CUTOUT,
                p0: (SHADOW * 1.15 * scale),
                p1: corner_r_px,
                ..GpuQuad::default()
            });
        }
        let base_alpha = if bg_image.is_some() {
            under_picture(config.window.opacity, config.window.background_image_opacity)
        } else {
            config.window.opacity
        };
        let bg_c1 = config.colors.primary.background.hsla().opacity(base_alpha).pack_u32();
        if let Some(grad_rgb) = config.window.gradient {
            let bg_c2 = grad_rgb.hsla().opacity(base_alpha).pack_u32();
            let rad = (config.window.gradient_angle - 90.0).to_radians();
            quads.push(GpuQuad {
                rect: win_box_px,
                clip: full_clip,
                color: bg_c1,
                color2: bg_c2,
                kind: quad_kind::RECT,
                flags: quad_flag::GRADIENT,
                p0: corner_r_px,
                p2: rad.cos(),
                p3: rad.sin(),
                ..GpuQuad::default()
            });
        } else {
            quads.push(GpuQuad {
                rect: win_box_px,
                clip: full_clip,
                color: bg_c1,
                kind: quad_kind::RECT,
                p0: corner_r_px,
                ..GpuQuad::default()
            });
        }
        let bg_quads = bg_start..quads.len() as u32;

        // Compute tab bar + pane content areas.
        let show_bar = config.tab_bar(self.tabs.len());
        let bar_h = if show_bar { TAB_BAR } else { 0.0 };
        let bar_below = config.tabs.position == TabPosition::Bottom;
        let (bar_area, content_area) = if show_bar {
            if bar_below {
                (
                    Bounds::new(point(px(inner_x), px(inner_y + inner_h - bar_h)), size(px(inner_w), px(bar_h))),
                    Bounds::new(point(px(inner_x), px(inner_y)), size(px(inner_w), px((inner_h - bar_h).max(1.0)))),
                )
            } else {
                (
                    Bounds::new(point(px(inner_x), px(inner_y)), size(px(inner_w), px(bar_h))),
                    Bounds::new(
                        point(px(inner_x), px(inner_y + bar_h)),
                        size(px(inner_w), px((inner_h - bar_h).max(1.0))),
                    ),
                )
            }
        } else {
            (Bounds::default(), Bounds::new(point(px(inner_x), px(inner_y)), size(px(inner_w), px(inner_h))))
        };

        // 2) Active tab's panes.
        let mut pane_draws = Vec::new();
        let mut animating = false;
        let win_active = self.activated || crate::preview();
        if let Some(tab) = self.tabs.get(self.active) {
            let active_pid = tab.active;
            if tab.zoomed {
                self.pane_bounds.push((active_pid, content_area));
            } else {
                tab.root.layout_bounds(
                    content_area,
                    config.panes.divider_width,
                    &mut self.pane_bounds,
                    &mut self.dividers,
                );
            }
            let multiple = self.pane_bounds.len() > 1;
            let layout_copy = self.pane_bounds.clone();
            for (pid, pbounds) in layout_copy {
                let is_focused = win_active && pid == active_pid;
                let dim = if multiple && pid != active_pid { config.panes.dim_inactive } else { 0.0 };
                if let Some(view) = self.panes.get_mut(&pid) {
                    let out = view.build(
                        pbounds,
                        scale,
                        is_focused,
                        dim,
                        corner_r_px > 0.0,
                        now,
                        config,
                        fonts,
                        renderer,
                        &mut quads,
                    )?;
                    animating |= out.animating;
                    pane_draws.push(out.draw);
                }
            }
        }
        self.animating = animating;

        // 3) Overlays: split dividers, tab bar, active search bar, notices, tooltips, CSD hairline border.
        let ov_start = quads.len() as u32;
        if config.panes.divider_width > 0.0 {
            let div_c = ui.divider.pack_u32();
            for d in &self.dividers {
                quads.push(GpuQuad {
                    rect: [
                        (d.line.origin.x.0 * scale).round(),
                        (d.line.origin.y.0 * scale).round(),
                        (d.line.size.width.0 * scale).round().max(1.0),
                        (d.line.size.height.0 * scale).round().max(1.0),
                    ],
                    clip: win_rect_px,
                    color: div_c,
                    kind: quad_kind::RECT,
                    flags: wflag,
                    ..GpuQuad::default()
                });
            }
        }

        if show_bar {
            self.paint_tab_bar(
                bar_area,
                bar_below,
                frame,
                scale,
                wflag,
                win_rect_px,
                config,
                fonts,
                pulse_monitor,
                prism_monitor,
                &mut quads,
            );
        }

        // Active pane floating search bar.
        if let Some(active_pid) = self.active_pane_id()
            && let Some(pbounds) = self.pane_bounds.iter().find(|&&(id, _)| id == active_pid).map(|&(_, b)| b)
            && let Some(search_info) = self
                .panes
                .get(&active_pid)
                .and_then(|v| v.search.as_ref().map(|s| (s.query.clone(), s.current, s.matches.len())))
        {
            self.paint_search_bar(
                pbounds,
                &search_info.0,
                search_info.1,
                search_info.2,
                scale,
                wflag,
                win_rect_px,
                config,
                fonts,
                &mut quads,
            );
        }

        // Notice or config error pill (bottom-right of inner window).
        let toast = config
            .problem
            .as_ref()
            .map(|p| (p.as_str(), config.colors.normal.red.hsla()))
            .or_else(|| self.notice.as_ref().map(|(m, _)| (m.as_str(), config.accent())));
        if let Some((text, border_c)) = toast {
            paint_pill_bottom_right(
                text,
                border_c,
                inner_x + inner_w - 14.0,
                inner_y + inner_h - 14.0 - if show_bar && bar_below { bar_h } else { 0.0 },
                scale,
                wflag,
                win_rect_px,
                config,
                fonts,
                &mut quads,
            );
        }

        // Floating tooltip (tab/machine hitboxes or hovered command mark / Ctrl-link).
        if let Some(mpos) = self.mouse {
            let tip = self
                .hits
                .iter()
                .find(|h| h.bounds.contains(mpos) && h.tooltip.is_some())
                .and_then(|h| h.tooltip.clone())
                .or_else(|| {
                    let pid = self.pane_bounds.iter().find(|(_, b)| b.contains(mpos)).map(|&(id, _)| id)?;
                    self.panes.get(&pid)?.tooltip(pulse_monitor)
                });
            if let Some(lines) = tip
                && !lines.is_empty()
            {
                paint_tooltip(&lines, mpos, w_log, h_log, scale, full_clip, config, fonts, &mut quads);
            }
        }

        // Hairline CSD outer border.
        if frame.floating() && config.window.border {
            quads.push(GpuQuad {
                rect: win_box_px,
                clip: full_clip,
                color: ui.border.pack_u32(),
                kind: quad_kind::HOLLOW,
                p0: corner_r_px,
                p1: (1.0 * scale).round().max(1.0),
                ..GpuQuad::default()
            });
        }
        let overlay_quads = ov_start..quads.len() as u32;

        Ok(FrameScene {
            width_px: w_px,
            height_px: h_px,
            opaque,
            win_rect_px,
            corner_r_px,
            bg_quads,
            bg_image,
            panes: pane_draws,
            overlay_quads,
            quads,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_tab_bar(
        &mut self,
        area: Bounds<Pixels>,
        bar_below: bool,
        frame: Frame,
        scale: f32,
        wflag: u32,
        win_clip: [f32; 4],
        config: &Config,
        fonts: &mut FontSystem,
        pulse_monitor: &pulse::Monitor,
        prism_monitor: &prism::Monitor,
        quads: &mut Vec<GpuQuad>,
    ) {
        let ui = config.ui();
        let accent = config.accent();
        let ui_size = config.font.ui_size;
        let mouse = self.mouse;

        if let Some(bar_bg) = ui.tab_bar {
            quads.push(GpuQuad {
                rect: [
                    (area.origin.x.0 * scale).round(),
                    (area.origin.y.0 * scale).round(),
                    (area.size.width.0 * scale).round(),
                    (area.size.height.0 * scale).round(),
                ],
                clip: win_clip,
                color: bar_bg.pack_u32(),
                kind: quad_kind::RECT,
                flags: wflag,
                ..GpuQuad::default()
            });
        }

        // Right-side controls first so tabs know how much width remains.
        let btn_sz = 28.0f32;
        let gap = 4.0f32;
        let cy = area.origin.y.0 + (area.size.height.0 - btn_sz) * 0.5;
        let mut right_x = area.right().0 - 8.0;
        let icon_c = ui.text.opacity(0.60).pack_u32();
        let soft_hover = ui.text.opacity(0.08).pack_u32();

        if frame.client {
            let btns: [(HitKind, u32, u32); 3] = [
                (HitKind::Close, quad_kind::ICON_CLOSE, rgba(0xe5484dcc).pack_u32()),
                (
                    HitKind::Maximize,
                    if self.maximized { quad_kind::ICON_RESTORE } else { quad_kind::ICON_MAXIMIZE },
                    soft_hover,
                ),
                (HitKind::Minimize, quad_kind::ICON_MINIMIZE, soft_hover),
            ];
            for (kind, icon_kind, hover_c) in btns {
                right_x -= btn_sz;
                let b = Bounds::new(point(px(right_x), px(cy)), size(px(btn_sz), px(btn_sz)));
                let hovered = mouse.is_some_and(|m| b.contains(m));
                if hovered {
                    quads.push(GpuQuad {
                        rect: scale_rect(b, scale),
                        clip: win_clip,
                        color: hover_c,
                        kind: quad_kind::RECT,
                        flags: wflag,
                        p0: (8.0 * scale).round(),
                        ..GpuQuad::default()
                    });
                }
                let isz = 12.0 * scale;
                let ix = ((b.origin.x.0 + (btn_sz - 12.0) * 0.5) * scale).round();
                let iy = ((b.origin.y.0 + (btn_sz - 12.0) * 0.5) * scale).round();
                quads.push(GpuQuad {
                    rect: [ix, iy, isz, isz],
                    clip: win_clip,
                    color: icon_c,
                    kind: icon_kind,
                    flags: wflag,
                    ..GpuQuad::default()
                });
                self.hits.push(HitBox { bounds: b, kind, cursor: CursorStyle::Arrow, tooltip: None });
                right_x -= gap;
            }
        }

        // Machine load dot (when in-process pulse has taken a reading).
        if let Some(reading) = pulse_monitor.reading() {
            right_x -= btn_sz;
            let b = Bounds::new(point(px(right_x), px(cy)), size(px(btn_sz), px(btn_sz)));
            if mouse.is_some_and(|m| b.contains(m)) {
                quads.push(GpuQuad {
                    rect: scale_rect(b, scale),
                    clip: win_clip,
                    color: soft_hover,
                    kind: quad_kind::RECT,
                    flags: wflag,
                    p0: (8.0 * scale).round(),
                    ..GpuQuad::default()
                });
            }
            let d = (7.0 * scale).round();
            let dx = ((b.origin.x.0 + btn_sz * 0.5) * scale - d * 0.5).round();
            let dy = ((b.origin.y.0 + btn_sz * 0.5) * scale - d * 0.5).round();
            if reading.busy {
                quads.push(GpuQuad {
                    rect: [dx, dy, d, d],
                    clip: win_clip,
                    color: accent.opacity(0.55).pack_u32(),
                    kind: quad_kind::SHADOW,
                    flags: wflag,
                    p0: 7.0 * scale,
                    p1: d * 0.5,
                    ..GpuQuad::default()
                });
            }
            quads.push(GpuQuad {
                rect: [dx, dy, d, d],
                clip: win_clip,
                color: if reading.busy { accent.pack_u32() } else { ui.text.opacity(0.22).pack_u32() },
                kind: quad_kind::RECT,
                flags: wflag,
                p0: d * 0.5,
                ..GpuQuad::default()
            });
            self.hits.push(HitBox {
                bounds: b,
                kind: HitKind::Machine,
                cursor: CursorStyle::PointingHand,
                tooltip: Some(vec![reading.line.clone(), reading.machine(), "click opens pulse".into()]),
            });
            right_x -= gap;
        }

        // Persistent Prism repo status pill (branch, changed symbol count, last crux verdict).
        let active_cwd = self.active_cwd();
        if let Some(snap) = prism_monitor.of(active_cwd.as_deref()) {
            let label = snap.pill_label();
            if !label.is_empty() {
                let pill_font = (ui_size - 1.0).max(8.5);
                let (glyphs, adv_px, asc_px, lh_px) = fonts.layout_ui_text(&label, pill_font, scale);
                let pill_w = (10.0 + 6.0 + 6.0 + adv_px / scale + 10.0).min(190.0);
                // Only draw when there is comfortable room left for tabs.
                if right_x - pill_w > area.origin.x.0 + 140.0 {
                    right_x -= pill_w;
                    let b = Bounds::new(point(px(right_x), px(cy)), size(px(pill_w), px(btn_sz)));
                    let hovered = mouse.is_some_and(|m| b.contains(m));
                    let pill_bg = if hovered { ui.text.opacity(0.11) } else { ui.text.opacity(0.05) };
                    quads.push(GpuQuad {
                        rect: scale_rect(b, scale),
                        clip: win_clip,
                        color: pill_bg.pack_u32(),
                        kind: quad_kind::RECT,
                        flags: wflag,
                        p0: (8.0 * scale).round(),
                        ..GpuQuad::default()
                    });
                    let dot_c = if snap.last_run_failed() {
                        config.colors.normal.red.hsla()
                    } else if snap.last_run_ok() {
                        config.colors.normal.green.hsla()
                    } else if !snap.changed_symbols.is_empty() || snap.uncommitted_count > 0 {
                        accent
                    } else {
                        ui.text.opacity(0.35)
                    };
                    let d = (6.0 * scale).round();
                    let dx = ((b.origin.x.0 + 9.0) * scale).round();
                    let dy = ((b.origin.y.0 + btn_sz * 0.5) * scale - d * 0.5).round();
                    quads.push(GpuQuad {
                        rect: [dx, dy, d, d],
                        clip: win_clip,
                        color: dot_c.pack_u32(),
                        kind: quad_kind::RECT,
                        flags: wflag,
                        p0: d * 0.5,
                        ..GpuQuad::default()
                    });
                    let text_c = ui.text.opacity(if hovered { 0.92 } else { 0.72 }).pack_u32();
                    let gx0 = ((b.origin.x.0 + 21.0) * scale).round();
                    let base_y = ((cy + btn_sz * 0.5) * scale - lh_px * 0.5 + asc_px).round();
                    let pclip = [
                        gx0.max(win_clip[0]),
                        win_clip[1],
                        ((b.right().0 - 8.0) * scale).round().min(win_clip[2]),
                        win_clip[3],
                    ];
                    for sg in glyphs {
                        push_atlas_quad(quads, (gx0 + sg.x_px).round(), base_y, sg.glyph, text_c, pclip, wflag);
                    }
                    let machine_line = pulse_monitor.reading().map(|r| r.machine());
                    self.hits.push(HitBox {
                        bounds: b,
                        kind: HitKind::Prism,
                        cursor: CursorStyle::PointingHand,
                        tooltip: Some(snap.tooltip_lines(machine_line.as_deref())),
                    });
                    right_x -= gap;
                }
            }
        }

        // Tabs from left to right.
        let left_start = area.origin.x.0 + 8.0;
        let avail_for_tabs = (right_x - left_start - btn_sz - gap * 2.0).max(60.0);
        let tab_count = self.tabs.len().max(1);
        let raw_w = (avail_for_tabs - gap * tab_count.saturating_sub(1) as f32) / tab_count as f32;
        let tab_w = raw_w.clamp(68.0f32.min(avail_for_tabs / tab_count as f32), 180.0);

        let mut tx = left_start;
        #[allow(clippy::type_complexity)]
        let tab_meta: Vec<(usize, bool, String, Option<Hsla>, Option<Use>)> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let active = i == self.active;
                let title =
                    self.panes.get_mut(&tab.active).map(|p| p.terminal.title()).unwrap_or_else(|| "lumen".into());
                let mut pids = Vec::new();
                tab.root.panes(&mut pids);
                let dot = match tab.news {
                    Some(News::Failed) => Some(config.colors.normal.red.hsla()),
                    Some(News::Done) => Some(config.colors.normal.green.hsla()),
                    Some(News::Bell) => Some(accent),
                    None if !active
                        && pids.iter().any(|pid| {
                            self.panes.get(pid).is_some_and(|p| p.terminal.commands.lock().unwrap().running().is_some())
                        }) =>
                    {
                        Some(ui.text.opacity(0.32))
                    },
                    None => None,
                };
                let mut usage: Option<Use> = None;
                for pid in pids {
                    if let Some(p) = self.panes.get(&pid)
                        && let Some(u) = pulse_monitor.of(p.terminal.shell_pid())
                    {
                        usage = Some(usage.unwrap_or_default().with(u));
                    }
                }
                (tab.id, active, title, dot, usage)
            })
            .collect();

        for (tab_id, active, title, dot, usage) in tab_meta {
            let tb = Bounds::new(point(px(tx), px(cy)), size(px(tab_w), px(btn_sz)));
            let hovered = mouse.is_some_and(|m| tb.contains(m));
            let text_c = ui.text.opacity(if active { 0.92 } else { 0.50 });
            if active {
                quads.push(GpuQuad {
                    rect: scale_rect(tb, scale),
                    clip: win_clip,
                    color: ui.active_tab.pack_u32(),
                    kind: quad_kind::RECT,
                    flags: wflag,
                    p0: (8.0 * scale).round(),
                    ..GpuQuad::default()
                });
            } else if hovered {
                quads.push(GpuQuad {
                    rect: scale_rect(tb, scale),
                    clip: win_clip,
                    color: ui.text.opacity(0.045).pack_u32(),
                    kind: quad_kind::RECT,
                    flags: wflag,
                    p0: (8.0 * scale).round(),
                    ..GpuQuad::default()
                });
            }

            // Close button inside the right side of the tab pill.
            let close_b = Bounds::new(point(px(tx + tab_w - 6.0 - 18.0), px(cy + 5.0)), size(px(18.0), px(18.0)));
            let show_close = active || hovered;
            if show_close {
                if mouse.is_some_and(|m| close_b.contains(m)) {
                    quads.push(GpuQuad {
                        rect: scale_rect(close_b, scale),
                        clip: win_clip,
                        color: ui.text.opacity(0.12).pack_u32(),
                        kind: quad_kind::RECT,
                        flags: wflag,
                        p0: (5.0 * scale).round(),
                        ..GpuQuad::default()
                    });
                }
                let isz = 10.0 * scale;
                quads.push(GpuQuad {
                    rect: [
                        ((close_b.origin.x.0 + 4.0) * scale).round(),
                        ((close_b.origin.y.0 + 4.0) * scale).round(),
                        isz,
                        isz,
                    ],
                    clip: win_clip,
                    color: text_c.pack_u32(),
                    kind: quad_kind::ICON_CLOSE,
                    flags: wflag,
                    ..GpuQuad::default()
                });
                self.hits.push(HitBox {
                    bounds: close_b,
                    kind: HitKind::TabClose(tab_id),
                    cursor: CursorStyle::Arrow,
                    tooltip: None,
                });
            }

            let mut content_r = tx + tab_w - 28.0;
            // Notable pulse readout (`[pulse] 2.4 1.2G`).
            if let Some(ref u) = usage
                && u.notable()
            {
                let mut label = String::new();
                if u.cores >= 0.2 {
                    label.push_str(&format!("{:.1}", u.cores));
                }
                let mem_gb = u.memory as f64 / (1u64 << 30) as f64;
                if mem_gb >= 1.0 {
                    if !label.is_empty() {
                        label.push(' ');
                    }
                    label.push_str(&format!("{mem_gb:.1}G"));
                }
                let (glyphs, adv_px, asc_px, lh_px) = fonts.layout_ui_text(&label, (ui_size - 1.5).max(8.0), scale);
                let meter_w = 11.0 + 4.0 + adv_px / scale;
                if content_r - meter_w > tx + 36.0 {
                    let mx = content_r - meter_w;
                    let soft = ui.text.opacity(if active { 0.5 } else { 0.38 });
                    let work = if u.cores >= 2.0 { accent.opacity(0.95) } else { soft };
                    let isz = 11.0 * scale;
                    quads.push(GpuQuad {
                        rect: [(mx * scale).round(), ((cy + (btn_sz - 11.0) * 0.5) * scale).round(), isz, isz],
                        clip: win_clip,
                        color: work.pack_u32(),
                        kind: quad_kind::ICON_PULSE,
                        flags: wflag,
                        ..GpuQuad::default()
                    });
                    let base_y = ((cy + btn_sz * 0.5) * scale - lh_px * 0.5 + asc_px).round();
                    let gx0 = ((mx + 15.0) * scale).round();
                    for sg in glyphs {
                        push_atlas_quad(
                            quads,
                            (gx0 + sg.x_px).round(),
                            base_y,
                            sg.glyph,
                            work.pack_u32(),
                            win_clip,
                            wflag,
                        );
                    }
                    content_r = mx - 6.0;
                }
            }

            // Unread / command status dot.
            let mut text_x = tx + 12.0;
            if let Some(dot_c) = dot {
                let d = (6.0 * scale).round();
                quads.push(GpuQuad {
                    rect: [(text_x * scale).round(), ((cy + btn_sz * 0.5) * scale - d * 0.5).round(), d, d],
                    clip: win_clip,
                    color: dot_c.pack_u32(),
                    kind: quad_kind::RECT,
                    flags: wflag,
                    p0: d * 0.5,
                    ..GpuQuad::default()
                });
                text_x += 12.0;
            }

            // Tab title clipped cleanly to `[text_x .. content_r]`.
            let tclip = [
                (text_x * scale).round().max(win_clip[0]),
                win_clip[1],
                (content_r * scale).round().min(win_clip[2]),
                win_clip[3],
            ];
            if tclip[2] > tclip[0] {
                let (glyphs, _, asc_px, lh_px) = fonts.layout_ui_text(&title, ui_size, scale);
                let base_y = ((cy + btn_sz * 0.5) * scale - lh_px * 0.5 + asc_px).round();
                let gx0 = (text_x * scale).round();
                let tc = text_c.pack_u32();
                for sg in glyphs {
                    push_atlas_quad(quads, (gx0 + sg.x_px).round(), base_y, sg.glyph, tc, tclip, wflag);
                }
            }

            // Active tab glowing accent line toward the grid.
            if active {
                let ly = if bar_below { cy - 6.0 } else { cy + btn_sz + 4.0 };
                let lw = (tab_w - 28.0).max(8.0);
                quads.push(GpuQuad {
                    rect: [
                        ((tx + 14.0) * scale).round(),
                        (ly * scale).round(),
                        (lw * scale).round(),
                        (2.0 * scale).round().max(1.0),
                    ],
                    clip: win_clip,
                    color: accent.pack_u32(),
                    kind: quad_kind::RECT,
                    flags: wflag,
                    p0: (1.0 * scale).round(),
                    ..GpuQuad::default()
                });
            }

            let tip = usage.filter(|u| u.notable() || u.job.is_some()).map(|u| {
                let mut lines = vec![u.describe()];
                if u.processes > 1 {
                    lines.push(format!("{} processes", u.processes));
                }
                lines
            });
            self.hits.push(HitBox { bounds: tb, kind: HitKind::Tab(tab_id), cursor: CursorStyle::Arrow, tooltip: tip });
            tx += tab_w + gap;
        }

        // `+` new tab button.
        let plus_b = Bounds::new(point(px(tx), px(cy)), size(px(btn_sz), px(btn_sz)));
        if mouse.is_some_and(|m| plus_b.contains(m)) {
            quads.push(GpuQuad {
                rect: scale_rect(plus_b, scale),
                clip: win_clip,
                color: soft_hover,
                kind: quad_kind::RECT,
                flags: wflag,
                p0: (8.0 * scale).round(),
                ..GpuQuad::default()
            });
        }
        let isz = 12.0 * scale;
        quads.push(GpuQuad {
            rect: [((tx + 8.0) * scale).round(), ((cy + 8.0) * scale).round(), isz, isz],
            clip: win_clip,
            color: icon_c,
            kind: quad_kind::ICON_PLUS,
            flags: wflag,
            ..GpuQuad::default()
        });
        self.hits.push(HitBox { bounds: plus_b, kind: HitKind::NewTab, cursor: CursorStyle::Arrow, tooltip: None });

        // Drag strip across remaining empty tab bar area.
        if frame.moves {
            self.hits.push(HitBox {
                bounds: area,
                kind: HitKind::TabBarMove,
                cursor: CursorStyle::Arrow,
                tooltip: None,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_search_bar(
        &mut self,
        pane: Bounds<Pixels>,
        query: &str,
        current: Option<usize>,
        total: usize,
        scale: f32,
        wflag: u32,
        win_clip: [f32; 4],
        config: &Config,
        fonts: &mut FontSystem,
        quads: &mut Vec<GpuQuad>,
    ) {
        let bw = 290.0f32.min((pane.size.width.0 - 24.0).max(120.0));
        let bh = 34.0f32;
        let bx = pane.right().0 - bw - 12.0;
        let by = pane.origin.y.0 + 10.0;
        let rect_b = Bounds::new(point(px(bx), px(by)), size(px(bw), px(bh)));
        let rect_px = scale_rect(rect_b, scale);
        let ui = config.ui();
        let accent = config.accent();

        quads.push(GpuQuad {
            rect: [rect_px[0], rect_px[1] + 2.0 * scale, rect_px[2], rect_px[3]],
            clip: win_clip,
            color: black().opacity(0.35).pack_u32(),
            kind: quad_kind::SHADOW,
            flags: wflag,
            p0: 10.0 * scale,
            p1: 9.0 * scale,
            ..GpuQuad::default()
        });
        quads.push(GpuQuad {
            rect: rect_px,
            clip: win_clip,
            color: config.colors.primary.background.hsla().opacity(0.95).pack_u32(),
            color2: accent.opacity(0.50).pack_u32(),
            kind: quad_kind::RECT,
            flags: wflag,
            p0: (9.0 * scale).round(),
            p1: (1.0 * scale).round().max(1.0),
            ..GpuQuad::default()
        });
        let isz = 13.0 * scale;
        quads.push(GpuQuad {
            rect: [((bx + 10.0) * scale).round(), ((by + (bh - 13.0) * 0.5) * scale).round(), isz, isz],
            clip: win_clip,
            color: ui.text.opacity(0.55).pack_u32(),
            kind: quad_kind::ICON_SEARCH,
            flags: wflag,
            ..GpuQuad::default()
        });

        let close_b = Bounds::new(point(px(bx + bw - 26.0), px(by + 7.0)), size(px(20.0), px(20.0)));
        quads.push(GpuQuad {
            rect: [
                ((close_b.origin.x.0 + 5.0) * scale).round(),
                ((close_b.origin.y.0 + 5.0) * scale).round(),
                10.0 * scale,
                10.0 * scale,
            ],
            clip: win_clip,
            color: ui.text.opacity(0.6).pack_u32(),
            kind: quad_kind::ICON_CLOSE,
            flags: wflag,
            ..GpuQuad::default()
        });
        self.hits.insert(
            0,
            HitBox { bounds: close_b, kind: HitKind::SearchClose, cursor: CursorStyle::Arrow, tooltip: None },
        );

        let count_str = if query.is_empty() {
            String::new()
        } else if total == 0 {
            "0".into()
        } else {
            format!("{}/{total}", current.unwrap_or(0) + 1)
        };
        let mut text_right = close_b.origin.x.0 - 6.0;
        if !count_str.is_empty() {
            let (cg, adv, asc, lh) = fonts.layout_ui_text(&count_str, (config.font.ui_size - 1.0).max(9.0), scale);
            let cw_log = adv / scale;
            let cx0 = ((text_right - cw_log) * scale).round();
            let base_y = ((by + bh * 0.5) * scale - lh * 0.5 + asc).round();
            let col = if total == 0 { config.colors.normal.red.hsla() } else { ui.text.opacity(0.5) }.pack_u32();
            for sg in cg {
                push_atlas_quad(quads, (cx0 + sg.x_px).round(), base_y, sg.glyph, col, win_clip, wflag);
            }
            text_right -= cw_log + 8.0;
        }

        let tx0 = ((bx + 29.0) * scale).round();
        let tclip = [tx0, win_clip[1], (text_right * scale).round().max(tx0), win_clip[3]];
        let shown = if query.is_empty() { "Search…" } else { query };
        let col = ui.text.opacity(if query.is_empty() { 0.38 } else { 0.94 }).pack_u32();
        let (qg, adv, asc, lh) = fonts.layout_ui_text(shown, config.font.ui_size, scale);
        let shift = if !query.is_empty() && adv > (tclip[2] - tclip[0] - 4.0) {
            adv - (tclip[2] - tclip[0] - 4.0)
        } else {
            0.0
        };
        let base_y = ((by + bh * 0.5) * scale - lh * 0.5 + asc).round();
        for sg in qg {
            push_atlas_quad(quads, (tx0 + sg.x_px - shift).round(), base_y, sg.glyph, col, tclip, wflag);
        }
        // Caret inside search input.
        let caret_x = if query.is_empty() { tx0 } else { (tx0 + adv - shift + 1.0).min(tclip[2] - 2.0) };
        quads.push(GpuQuad {
            rect: [caret_x, ((by + 8.0) * scale).round(), (1.5 * scale).max(1.0), ((bh - 16.0) * scale).round()],
            clip: win_clip,
            color: accent.pack_u32(),
            kind: quad_kind::RECT,
            flags: wflag,
            ..GpuQuad::default()
        });
    }

    fn resolve_bg_image(&mut self, config: &Config, win_box_px: [f32; 4], win_clip: bool) -> Option<ImageDraw> {
        let path = config.existing_background_image()?;
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let valid = self.bg_image.as_ref().is_some_and(|c| c.path == *path && c.modified == modified);
        if !valid {
            let decoded = image::open(path).ok()?.into_rgba8();
            let (w, h) = decoded.dimensions();
            let render = Arc::new(RenderImage::new(w, h, decoded.into_raw()));
            self.bg_image = Some(CachedBgImage { path: path.clone(), modified, image: render });
        }
        let img = &self.bg_image.as_ref()?.image;
        let (iw, ih) = (img.width.max(1) as f32, img.height.max(1) as f32);
        let (ww, wh) = (win_box_px[2].max(1.0), win_box_px[3].max(1.0));
        let (rect, uv) = match config.window.background_image_fit {
            ImageFit::Fill => (win_box_px, [0.0, 0.0, 1.0, 1.0]),
            ImageFit::Cover => {
                let s = (ww / iw).max(wh / ih);
                let dw = iw * s;
                let dh = ih * s;
                ([win_box_px[0] + (ww - dw) * 0.5, win_box_px[1] + (wh - dh) * 0.5, dw, dh], [0.0, 0.0, 1.0, 1.0])
            },
            ImageFit::Contain => {
                let s = (ww / iw).min(wh / ih);
                let dw = iw * s;
                let dh = ih * s;
                ([win_box_px[0] + (ww - dw) * 0.5, win_box_px[1] + (wh - dh) * 0.5, dw, dh], [0.0, 0.0, 1.0, 1.0])
            },
        };
        let clip = [win_box_px[0], win_box_px[1], win_box_px[0] + ww, win_box_px[1] + wh];
        Some(ImageDraw {
            image: img.clone(),
            rect,
            clip,
            uv,
            opacity: config.window.opacity * config.window.background_image_opacity,
            apply_win_clip: win_clip,
        })
    }

    fn process_view_events(
        &mut self,
        pid: u64,
        evs: Vec<ViewEvent>,
        config: &Config,
        fonts: &FontSystem,
        display_env: &GraphicalEnvironment,
        actions: &mut Vec<WindowAction>,
    ) {
        for ev in evs {
            match ev {
                ViewEvent::Notice(msg) => self.set_notice(msg),
                ViewEvent::Edit { path, line, column } => self.open_in_editor(&path, line, column, config, fonts),
                ViewEvent::EditSymbol { path, symbol, raw_ref } => {
                    let cwd = self.panes.get(&pid).and_then(|p| p.terminal.cwd());
                    let line = prism::resolve_symbol_line(&path, &symbol, &raw_ref, cwd.as_deref());
                    self.open_in_editor(&path, line, None, config, fonts);
                },
                ViewEvent::Slash(Slash::Settings) => self.open_settings_tab(config, fonts),
                ViewEvent::CopyClipboard(t) => actions.push(WindowAction::CopyClipboard(t)),
                ViewEvent::CopyPrimary(t) => actions.push(WindowAction::CopyPrimary(t)),
                ViewEvent::RequestPasteClipboard => actions.push(WindowAction::PasteClipboard),
                ViewEvent::RequestPastePrimary => actions.push(WindowAction::PastePrimary),
                ViewEvent::CopyFile(path) => {
                    match links::copy_files(std::slice::from_ref(&path), Some(display_env.clone())) {
                        Ok(()) => {
                            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            self.set_notice(format!("Copied {name}"));
                        },
                        Err(e) => self.set_notice(e),
                    }
                },
                ViewEvent::PromptInsert(cmd) => {
                    if let Some(v) = self.panes.get_mut(&pid)
                        && v.send(cmd.into_bytes(), config)
                    {
                        self.mark_dirty();
                    }
                },
                ViewEvent::Osc52Load(target) => actions.push(WindowAction::Osc52Load { pane: pid, target }),
                _ => {},
            }
        }
    }

    fn default_term_size(&self, config: &Config, fonts: &FontSystem) -> TermSize {
        let bar = if config.tab_bar(self.tabs.len().max(1)) { TAB_BAR } else { 0.0 };
        let metrics = fonts.metrics_for(config, 1.0, self.scale);
        metrics.grid_for_area(self.width_log as f32, (self.height_log as f32 - bar).max(40.0), config)
    }

    fn tab_spawn(&self, config: &Config) -> Spawn {
        let cwd = config
            .new_tab_folder
            .folder()
            .or_else(|| self.active_pane().and_then(|p| p.terminal.cwd()))
            .or_else(|| self.initial_cwd.clone());
        Spawn { cwd, command: None, env: self.env.clone() }
    }

    fn push_tab(&mut self, started: Started, config: &Config) -> u64 {
        if let Some(prev) = self.active_pane_mut() {
            prev.blurred();
        }
        let mut view = TerminalView::new(started, config);
        let pid = view.id;
        if self.activated || crate::preview() {
            view.focused(config);
        }
        self.panes.insert(pid, view);
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let insert_at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(insert_at, Tab { id, root: Node::Leaf(pid), active: pid, zoomed: false, news: None });
        self.active = insert_at;
        pid
    }

    fn activate_tab(&mut self, index: usize, config: &Config) {
        if index >= self.tabs.len() || index == self.active {
            return;
        }
        if let Some(prev) = self.active_pane_mut() {
            prev.blurred();
        }
        self.active = index;
        self.tabs[index].news = None;
        self.looked_at(index);
        if (self.activated || crate::preview())
            && let Some(cur) = self.active_pane_mut()
        {
            cur.focused(config);
        }
        if config.prewarm && config.new_tab_folder == TabFolder::Current {
            self.schedule_prewarm(config, Duration::from_millis(500));
        }
        self.mark_dirty();
    }

    fn focus_pane(&mut self, pid: u64, config: &Config) {
        let Some(prev_id) = self.active_pane_id() else { return };
        if prev_id == pid {
            return;
        }
        if let Some(prev) = self.panes.get_mut(&prev_id) {
            prev.blurred();
        }
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.active = pid;
        }
        if (self.activated || crate::preview())
            && let Some(cur) = self.panes.get_mut(&pid)
        {
            cur.focused(config);
        }
        self.mark_dirty();
    }

    fn split_active(&mut self, axis: Axis, config: &Config, fonts: &FontSystem) {
        let Some(target_id) = self.active_pane_id() else { return };
        let spawn = Spawn {
            cwd: self.panes.get(&target_id).and_then(|p| p.terminal.cwd()).or_else(|| self.initial_cwd.clone()),
            command: None,
            env: self.env.clone(),
        };
        let size = self.default_term_size(config, fonts);
        let started = match self.take_spare_or_start(spawn, config, size) {
            Ok(s) => s,
            Err(e) => {
                self.set_notice(format!("can't start the shell: {e}"));
                return;
            },
        };
        if let Some(prev) = self.panes.get_mut(&target_id) {
            prev.blurred();
        }
        let mut view = TerminalView::new(started, config);
        let new_id = view.id;
        if self.activated || crate::preview() {
            view.focused(config);
        }
        self.panes.insert(new_id, view);
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.zoomed = false;
            tab.root.split(target_id, new_id, axis, &mut self.next_split_id);
            tab.active = new_id;
        }
        self.schedule_prewarm(config, Duration::from_millis(500));
        self.mark_dirty();
    }

    fn remove_pane(&mut self, pid: u64, config: &Config, renderer: &mut Renderer) {
        if let Some(mut stream) = self.waiters.remove(&pid) {
            let _ = instance::send(&mut stream, &instance::Answer::Ended);
        }
        self.noted.remove(&pid);
        if let Some(view) = self.panes.remove(&pid) {
            if let Ok(mut store) = view.terminal.images.lock() {
                let dropped = store.take_dropped(true);
                renderer.drop_images(&dropped);
            }
            renderer.remove_pane(pid);
        }
        let Some(t_idx) = self.tabs.iter().position(|t| t.root.contains(pid)) else { return };
        if !self.tabs[t_idx].root.remove(pid) {
            self.tabs.remove(t_idx);
            if !self.tabs.is_empty() {
                self.active = self.active.min(self.tabs.len() - 1);
            }
        } else if self.tabs[t_idx].active == pid {
            let mut rest = Vec::new();
            self.tabs[t_idx].root.panes(&mut rest);
            if let Some(&first) = rest.first() {
                self.tabs[t_idx].active = first;
            }
            self.tabs[t_idx].zoomed = false;
        }
        if (self.activated || crate::preview())
            && let Some(cur) = self.active_pane_mut()
        {
            cur.focused(config);
        }
    }

    fn close_tab_at(&mut self, index: usize, config: &Config, renderer: &mut Renderer) {
        if index >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(index);
        let mut pids = Vec::new();
        tab.root.panes(&mut pids);
        for pid in pids {
            if let Some(mut stream) = self.waiters.remove(&pid) {
                let _ = instance::send(&mut stream, &instance::Answer::Ended);
            }
            self.noted.remove(&pid);
            if let Some(view) = self.panes.remove(&pid) {
                if let Ok(mut store) = view.terminal.images.lock() {
                    let dropped = store.take_dropped(true);
                    renderer.drop_images(&dropped);
                }
                renderer.remove_pane(pid);
            }
        }
        if !self.tabs.is_empty() {
            if index < self.active {
                self.active -= 1;
            }
            self.active = self.active.min(self.tabs.len() - 1);
            if (self.activated || crate::preview())
                && let Some(cur) = self.active_pane_mut()
            {
                cur.focused(config);
            }
        }
    }

    fn reorder_tab(&mut self, dragged_id: usize, target_id: usize) {
        let (Some(from), Some(to)) =
            (self.tabs.iter().position(|t| t.id == dragged_id), self.tabs.iter().position(|t| t.id == target_id))
        else {
            return;
        };
        if from == to {
            return;
        }
        let active_id = self.tabs[self.active].id;
        let moved = self.tabs.remove(from);
        self.tabs.insert(to, moved);
        if let Some(new_active) = self.tabs.iter().position(|t| t.id == active_id) {
            self.active = new_active;
        }
        self.mark_dirty();
    }

    fn focus_dir(&mut self, dx: i32, dy: i32, config: &Config) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        if tab.zoomed {
            return;
        }
        let mut rects = Vec::new();
        tab.root.rects((0.0, 0.0, 1.0, 1.0), &mut rects);
        let Some(&(_, (cx, cy, cw, ch))) = rects.iter().find(|&&(id, _)| id == tab.active) else { return };
        let (mx, my) = (cx + cw * 0.5, cy + ch * 0.5);
        let best = rects
            .iter()
            .filter(|&&(id, _)| id != tab.active)
            .filter_map(|&(id, (x, y, w, h))| {
                let (nx, ny) = (x + w * 0.5, y + h * 0.5);
                let ok = if dx < 0 {
                    nx < mx - 1e-4
                } else if dx > 0 {
                    nx > mx + 1e-4
                } else if dy < 0 {
                    ny < my - 1e-4
                } else {
                    ny > my + 1e-4
                };
                ok.then_some((id, (nx - mx).hypot(ny - my)))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id);
        if let Some(next) = best {
            self.focus_pane(next, config);
        }
    }

    fn update_divider_drag(&mut self, drag: DividerDrag, pos: Point<Pixels>, config: &Config) {
        let (at, extent) = match drag.axis {
            Axis::Horizontal => (pos.x.0 - drag.area.origin.x.0, drag.area.size.width.0),
            Axis::Vertical => (pos.y.0 - drag.area.origin.y.0, drag.area.size.height.0),
        };
        let width = config.panes.divider_width;
        let Some(shares) = self.tabs.get_mut(self.active).and_then(|t| t.root.shares_mut(drag.split)) else {
            return;
        };
        let space = extent - width * (shares.len() - 1) as f32;
        if space <= 0.0 || drag.index + 1 >= shares.len() {
            return;
        }
        let frac = (at - width * (drag.index as f32 + 0.5)) / space;
        let before: f32 = shares[..drag.index].iter().sum();
        let pair = shares[drag.index] + shares[drag.index + 1];
        let min = 0.05f32.min(pair * 0.5);
        let first = (frac - before).clamp(min, pair - min);
        shares[drag.index] = first;
        shares[drag.index + 1] = pair - first;
        self.mark_dirty();
    }

    fn mark_news(&mut self, pid: u64, news: News) {
        let looked = self.activated || crate::preview();
        let active = self.active;
        if let Some((idx, tab)) = self.tabs.iter_mut().enumerate().find(|(_, t)| t.root.contains(pid))
            && !(looked && idx == active)
        {
            tab.news = tab.news.max(Some(news));
            self.mark_dirty();
        }
    }

    fn looked_at(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get(index) {
            let mut pids = Vec::new();
            tab.root.panes(&mut pids);
            for pid in pids {
                self.noted.remove(&pid);
            }
        }
    }

    fn post_notification(&mut self, pid: u64, note: &Note, config: &Config) {
        let looked = self.activated || crate::preview();
        let Some(idx) = self.tabs.iter().position(|t| t.root.contains(pid)) else { return };
        if looked && idx == self.active {
            return;
        }
        self.tabs[idx].news = self.tabs[idx].news.max(Some(News::Bell));
        self.mark_dirty();
        if !config.notifications {
            return;
        }
        let now = Instant::now();
        let had = self.noted.get(&pid).copied();
        if had.is_some_and(|h| !h.allows(now)) {
            return;
        }
        self.noted.insert(pid, Noted { last: now, count: had.map_or(0, |h| h.count) + 1 });
        let title = if note.title.is_empty() {
            let raw = self.panes.get_mut(&pid).map(|p| p.terminal.title()).unwrap_or_else(|| "lumen".into());
            crate::commands::shown(&raw, crate::commands::TITLE_MOST)
        } else {
            note.title.clone()
        };
        let body = as_body(&note.body);
        let _ = std::process::Command::new("notify-send")
            .args(["--app-name=lumen", "--", &title, &body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    fn open_in_editor(&mut self, path: &Path, line: u32, column: Option<u32>, config: &Config, fonts: &FontSystem) {
        let env_lookup = |name: &str| {
            self.env
                .as_ref()
                .and_then(|e| e.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
                .or_else(|| std::env::var(name).ok())
        };
        let Some(launch) =
            editor::launch(config.editor.command.as_deref(), config.editor.terminal, env_lookup, path, line, column)
        else {
            self.set_notice("set [editor] command or $EDITOR to open files at a line".into());
            return;
        };
        if launch.terminal {
            let spawn =
                Spawn { cwd: path.parent().map(Path::to_path_buf), command: Some(launch.argv), env: self.env.clone() };
            let size = self.default_term_size(config, fonts);
            match Terminal::start(spawn, config, size, self.wake.clone()) {
                Ok(started) => {
                    self.push_tab(started, config);
                    self.mark_dirty();
                },
                Err(e) => self.set_notice(format!("can't open editor: {e}")),
            }
        } else if let Some((prog, args)) = launch.argv.split_first() {
            let _ = std::process::Command::new(prog)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }

    fn open_settings_tab(&mut self, config: &Config, fonts: &FontSystem) {
        let Ok(exe) = std::env::current_exe() else { return };
        let spawn = Spawn {
            cwd: None,
            command: Some(vec![exe.to_string_lossy().into_owned(), "settings".into()]),
            env: self.env.clone(),
        };
        let size = self.default_term_size(config, fonts);
        if let Ok(started) = Terminal::start(spawn, config, size, self.wake.clone()) {
            self.push_tab(started, config);
            self.mark_dirty();
        }
    }

    fn refresh_window_title(&mut self, actions: &mut Vec<WindowAction>) {
        let title = self.active_pane_mut().map(|p| p.terminal.title()).unwrap_or_else(|| "lumen".into());
        if title != self.last_title {
            self.last_title = title.clone();
            actions.push(WindowAction::SetTitle(title));
        }
    }

    fn schedule_prewarm(&mut self, config: &Config, delay: Duration) {
        if !config.prewarm {
            self.spare_at = None;
            return;
        }
        self.spare_at = Some(Instant::now() + delay);
    }

    fn cancel_spare(&mut self) {
        self.spare_at = None;
        if let Some(s) = self.spare.take() {
            s.cancelled.store(true, Ordering::Release);
            let _ = s.ready.lock().take();
        }
    }

    fn start_spare_async(&mut self, config: &Config, fonts: &FontSystem) {
        if !config.prewarm {
            return;
        }
        // Short-circuit `TabFolder::Home` / `Folder` without querying `/proc/<pid>/cwd`.
        let cwd = match &config.new_tab_folder {
            TabFolder::Current => {
                self.active_pane().and_then(|p| p.terminal.cwd()).or_else(|| self.initial_cwd.clone())
            },
            other => other.folder().or_else(|| self.initial_cwd.clone()),
        };
        let size = self.default_term_size(config, fonts);
        if let Some(ref existing) = self.spare
            && existing.cwd == cwd
            && existing.size == size
        {
            return;
        }
        self.cancel_spare();
        let ready = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let slot_ready = ready.clone();
        let slot_cancel = cancelled.clone();
        let cfg = config.clone();
        let spawn = Spawn { cwd: cwd.clone(), command: None, env: self.env.clone() };
        let wake = self.wake.clone();
        let _ = std::thread::Builder::new().name("prewarm".into()).spawn(move || {
            if slot_cancel.load(Ordering::Acquire) {
                return;
            }
            if let Ok(started) = Terminal::start(spawn, &cfg, size, wake)
                && !slot_cancel.load(Ordering::Acquire)
            {
                *slot_ready.lock() = Some(started);
            }
        });
        self.spare = Some(SpareSlot { cwd, size, ready, cancelled });
    }

    fn take_spare_or_start(&mut self, spawn: Spawn, config: &Config, size: TermSize) -> std::io::Result<Started> {
        if spawn.command.is_none() && spawn.env == self.env {
            let taken = self.spare.as_ref().filter(|s| s.cwd == spawn.cwd).and_then(|s| s.ready.lock().take());
            if let Some(started) = taken {
                self.spare = None;
                return Ok(started);
            }
        }
        Terminal::start(spawn, config, size, self.wake.clone())
    }
}

#[inline]
fn scale_rect(b: Bounds<Pixels>, scale: f32) -> [f32; 4] {
    [
        (b.origin.x.0 * scale).round(),
        (b.origin.y.0 * scale).round(),
        (b.size.width.0 * scale).round(),
        (b.size.height.0 * scale).round(),
    ]
}

#[allow(clippy::too_many_arguments)]
fn paint_pill_bottom_right(
    text: &str,
    border: Hsla,
    right_log: f32,
    bottom_log: f32,
    scale: f32,
    wflag: u32,
    clip: [f32; 4],
    config: &Config,
    fonts: &mut FontSystem,
    quads: &mut Vec<GpuQuad>,
) {
    let (glyphs, adv_px, asc_px, lh_px) = fonts.layout_ui_text(text, config.font.ui_size, scale);
    let pw = (adv_px / scale + 24.0).min(560.0);
    let ph = lh_px / scale + 12.0;
    let x = (right_log - pw).max(12.0);
    let y = (bottom_log - ph).max(12.0);
    let rpx = [(x * scale).round(), (y * scale).round(), (pw * scale).round(), (ph * scale).round()];
    quads.push(GpuQuad {
        rect: [rpx[0], rpx[1] + 2.0 * scale, rpx[2], rpx[3]],
        clip,
        color: black().opacity(0.35).pack_u32(),
        kind: quad_kind::SHADOW,
        flags: wflag,
        p0: 10.0 * scale,
        p1: 9.0 * scale,
        ..GpuQuad::default()
    });
    quads.push(GpuQuad {
        rect: rpx,
        clip,
        color: config.colors.primary.background.hsla().opacity(0.95).pack_u32(),
        color2: border.opacity(0.55).pack_u32(),
        kind: quad_kind::RECT,
        flags: wflag,
        p0: (9.0 * scale).round(),
        p1: (1.0 * scale).round().max(1.0),
        ..GpuQuad::default()
    });
    let base_y = (rpx[1] + (rpx[3] - lh_px) * 0.5 + asc_px).round();
    let gx0 = ((x + 12.0) * scale).round();
    let tclip = [gx0, rpx[1], rpx[0] + rpx[2] - 12.0 * scale, rpx[1] + rpx[3]];
    let tc = config.ui().text.opacity(0.92).pack_u32();
    for sg in glyphs {
        push_atlas_quad(quads, (gx0 + sg.x_px).round(), base_y, sg.glyph, tc, tclip, wflag);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_tooltip(
    lines: &[String],
    mouse: Point<Pixels>,
    win_w: f32,
    win_h: f32,
    scale: f32,
    clip: [f32; 4],
    config: &Config,
    fonts: &mut FontSystem,
    quads: &mut Vec<GpuQuad>,
) {
    let mut laid = Vec::with_capacity(lines.len());
    let mut max_w_px = 0.0f32;
    let mut total_h_px = 0.0f32;
    let line_gap = (3.0 * scale).round();
    for (i, line) in lines.iter().enumerate() {
        let (glyphs, adv, asc, lh) = fonts.layout_ui_text(line, config.font.ui_size, scale);
        max_w_px = max_w_px.max(adv);
        if i > 0 {
            total_h_px += line_gap;
        }
        total_h_px += lh;
        laid.push((glyphs, asc, lh));
    }
    let pad_x = (12.0 * scale).round();
    let pad_y = (6.0 * scale).round();
    let bw = (max_w_px + pad_x * 2.0).min(560.0 * scale);
    let bh = total_h_px + pad_y * 2.0;
    let mut x = (mouse.x.0 * scale + 8.0 * scale).round();
    let mut y = (mouse.y.0 * scale + 18.0 * scale).round();
    if x + bw > win_w * scale - 6.0 {
        x = (win_w * scale - bw - 6.0).max(4.0);
    }
    if y + bh > win_h * scale - 6.0 {
        y = (mouse.y.0 * scale - bh - 10.0 * scale).max(4.0);
    }
    quads.push(GpuQuad {
        rect: [x, y + 2.0 * scale, bw, bh],
        clip,
        color: black().opacity(0.35).pack_u32(),
        kind: quad_kind::SHADOW,
        p0: 10.0 * scale,
        p1: 9.0 * scale,
        ..GpuQuad::default()
    });
    quads.push(GpuQuad {
        rect: [x, y, bw, bh],
        clip,
        color: config.colors.primary.background.hsla().opacity(0.95).pack_u32(),
        color2: config.accent().opacity(0.45).pack_u32(),
        kind: quad_kind::RECT,
        p0: (9.0 * scale).round(),
        p1: (1.0 * scale).round().max(1.0),
        ..GpuQuad::default()
    });
    let ui = config.ui();
    let tclip = [x + pad_x, y + pad_y, x + bw - pad_x, y + bh - pad_y];
    let mut cy = y + pad_y;
    for (i, (glyphs, asc, lh)) in laid.into_iter().enumerate() {
        let tc = ui.text.opacity(if i == 0 { 0.92 } else { 0.55 }).pack_u32();
        let by = (cy + asc).round();
        for sg in glyphs {
            push_atlas_quad(quads, (x + pad_x + sg.x_px).round(), by, sg.glyph, tc, tclip, 0);
        }
        cy += lh + line_gap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_leaves_the_window_as_see_through_as_it_was() {
        for opacity in [0., 0.3, 0.6, 0.95, 1.] {
            for strength in [0., 0.3, 0.5, 1.] {
                let (picture, under) = (strength * opacity, under_picture(opacity, strength));
                assert!((0. ..=1.).contains(&under), "{opacity} {strength}: {under}");
                let together = picture + under * (1. - picture);
                assert!((together - opacity).abs() < 1e-6, "{opacity} {strength}: {together}");
            }
        }
        assert_eq!(under_picture(0.6, 0.), 0.6);
        assert_eq!(under_picture(0.6, 1.), 0.);
    }

    #[test]
    fn a_pane_is_heard_so_often_and_no_more() {
        let start = Instant::now();
        let noted = Noted { last: start, count: 1 };
        assert!(!noted.allows(start + Duration::from_secs(1)));
        assert!(noted.allows(start + NOTE_GAP));
        let noted = Noted { last: start, count: NOTE_MOST };
        assert!(!noted.allows(start + Duration::from_secs(3600)));
        assert!(Noted { last: start, count: NOTE_MOST - 1 }.allows(start + NOTE_GAP));
    }

    #[test]
    fn a_notification_shows_its_text_as_it_stands() {
        assert_eq!(as_body("done in 12 s"), "done in 12 s");
        assert_eq!(as_body("a < b && b > c"), "a &lt; b &amp;&amp; b &gt; c");
        assert_eq!(
            as_body("<a href=\"https://example.com\">here</a>"),
            "&lt;a href=\"https://example.com\"&gt;here&lt;/a&gt;"
        );
        assert_eq!(as_body("&lt;"), "&amp;lt;");
    }
}
